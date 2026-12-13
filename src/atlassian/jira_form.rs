//! Jira Forms (formerly ProForma): the forms on an issue, their answers, and
//! saving, submitting and reopening them (rust-works/jiraiya#478).
//!
//! The Forms REST API is not served at the site's own URL. With an API token
//! it is at `https://api.atlassian.com/jira/forms/cloud/{cloudId}/...`, and
//! with an OAuth login at `/ex/jira/{cloudId}/forms/...` of the gateway, which
//! `Gateway::route` maps a `/forms/...` path on the site to.
//!
//! What the API accepts is wider than what a form can hold, and what it writes
//! is wider than what was sent. Seen on a Cloud site, and the reason for the
//! checks made here before anything is saved:
//!
//! - an answer can be saved to a submitted or locked form;
//! - a choice the question does not have, two choices for a single-choice
//!   question and an account ID nobody has are saved without complaint;
//! - saving any answer writes **every** answer the form holds for a question
//!   linked to a Jira field back to that field, over whatever was edited there
//!   since, and clearing such an answer empties the field;
//! - an answer a linked field refuses can stay stored in the form although the
//!   save failed.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atlassian::account_id::is_account_id;
use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_validated::markdown_to_validated_adf;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::convert::adf_to_markdown;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::request_url::path_segment;
use crate::atlassian::unconfirmed_create::{is_unconfirmed, Create, UnreadBody};

/// What a Forms call is, for [`AtlassianClient::require_jira_cloud`].
const WHAT: &str = "Jira Forms";

/// What a form status change does, for messages.
const PDF_NOTE: &str = "Submitting attaches a PDF of the form to the issue, which reopening the \
                        form does not remove";

/// What is said of a form that customers can see.
const EXTERNAL_NOTE: &str = "This form is external: customers can read its answers in the portal";

/// A form on an issue, as the list of them gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraFormSummary {
    /// The ID of this form on this issue.
    pub id: String,
    /// The form's name.
    pub name: String,
    /// Whether it is submitted (a locked form is).
    pub submitted: bool,
    /// Whether it is locked.
    pub locked: bool,
    /// Whether it is hidden from the portal. Only Service Management says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub internal: Option<bool>,
    /// When it was last changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
}

/// One entry of `GET issue/{key}/form`.
#[derive(Debug, Deserialize)]
struct IndexEntry {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    submitted: bool,
    #[serde(default)]
    lock: bool,
    internal: Option<bool>,
    updated: Option<String>,
}

impl From<IndexEntry> for JiraFormSummary {
    fn from(entry: IndexEntry) -> Self {
        Self {
            id: entry.id,
            name: entry.name,
            submitted: entry.submitted,
            locked: entry.lock,
            internal: entry.internal,
            updated: entry.updated,
        }
    }
}

/// Where a form is in being filled in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JiraFormStatus {
    /// Its answers can be changed.
    #[serde(alias = "o")]
    Open,
    /// Submitted; it can be reopened.
    #[serde(alias = "s")]
    Submitted,
    /// Submitted and locked; only a project admin can reopen it.
    #[serde(alias = "l")]
    Locked,
}

impl JiraFormStatus {
    /// The word for messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Submitted => "submitted",
            Self::Locked => "locked",
        }
    }
}

/// Who can see a form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JiraFormVisibility {
    /// Only the team.
    #[serde(alias = "i")]
    Internal,
    /// Customers too, in the portal.
    #[serde(alias = "e")]
    External,
}

impl JiraFormVisibility {
    /// The word for messages.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::External => "external",
        }
    }
}

/// A choice of a question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JiraFormChoice {
    /// The choice's ID, which an answer holds.
    pub id: String,
    /// What the form shows.
    #[serde(alias = "name", default)]
    pub label: String,
    /// The next level of a cascading choice.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Self>,
    /// Whether it is the "other" choice, which takes a text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub other: bool,
}

/// A user in an answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FormUser {
    id: String,
    #[serde(default)]
    name: String,
}

/// A file in an answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FormFile {
    #[serde(default)]
    name: String,
}

/// The answer to one question, as the API holds it. An empty one clears the
/// answer when saved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Answer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    choices: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    users: Option<Vec<FormUser>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    adf: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    files: Option<Vec<FormFile>>,
}

/// An ADF answer in JFM, or its JSON when it is not a document.
fn adf_text(adf: &Value) -> String {
    serde_json::from_value::<AdfDocument>(adf.clone())
        .ok()
        .and_then(|doc| adf_to_markdown(&doc).ok())
        .map_or_else(|| adf.to_string(), |text| text.trim_end().to_string())
}

/// Whether an ADF document holds nothing: no blocks, or only empty
/// paragraphs, which Jira stores for a cleared or never filled field.
fn is_blank_adf(adf: &Value) -> bool {
    fn empty(node: &Value) -> bool {
        node.get("content")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
    }
    adf.get("type").and_then(Value::as_str) == Some("doc")
        && adf
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .all(|block| {
                block.get("type").and_then(Value::as_str) == Some("paragraph") && empty(block)
            })
}

/// `HH:MM` of a time, which the API gives with seconds.
fn clock(time: &str) -> &str {
    time.strip_suffix(":00")
        .filter(|head| head.len() == 5)
        .unwrap_or(time)
}

/// The labels from the top level down to the choice `id`.
fn choice_path<'a>(choices: &'a [JiraFormChoice], id: &str) -> Option<Vec<&'a str>> {
    for choice in choices {
        if choice.id == id {
            return Some(vec![&choice.label]);
        }
    }
    for choice in choices {
        if let Some(mut path) = choice_path(&choice.children, id) {
            path.insert(0, &choice.label);
            return Some(path);
        }
    }
    None
}

impl Answer {
    /// What its rich text says, `None` for none or a blank document.
    fn rich_text(&self) -> Option<String> {
        self.adf
            .as_ref()
            .filter(|adf| !is_blank_adf(adf))
            .map(adf_text)
    }

    /// Whether it says nothing.
    fn is_empty(&self) -> bool {
        self.text.as_deref().unwrap_or_default().is_empty()
            && self.choices.as_ref().is_none_or(Vec::is_empty)
            && self.users.as_ref().is_none_or(Vec::is_empty)
            && self.date.is_none()
            && self.time.is_none()
            && self.rich_text().is_none()
            && self.files.as_ref().is_none_or(Vec::is_empty)
    }

    /// The answer in words, `None` when it says nothing. `question` names the
    /// choices.
    fn display(&self, question: &Question) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        if let Some(ids) = self.choices.as_deref().filter(|ids| !ids.is_empty()) {
            parts.push(describe_choices(question, ids, self.text.as_deref()));
        } else if let Some(text) = self.text.as_deref().filter(|text| !text.is_empty()) {
            parts.push(text.to_string());
        }
        if let Some(users) = self.users.as_deref().filter(|users| !users.is_empty()) {
            let names: Vec<&str> = users
                .iter()
                .map(|u| if u.name.is_empty() { &u.id } else { &u.name })
                .map(String::as_str)
                .collect();
            parts.push(names.join(", "));
        }
        if let Some(date) = &self.date {
            parts.push(date.clone());
        }
        if let Some(time) = &self.time {
            parts.push(clock(time).to_string());
        }
        if let Some(text) = self.rich_text() {
            parts.push(text);
        }
        if let Some(files) = self.files.as_deref().filter(|files| !files.is_empty()) {
            let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
            parts.push(names.join(", "));
        }
        Some(parts.join(" ")).filter(|shown| !shown.is_empty())
    }

    /// Whether writing this answer to a field that holds `field` would leave
    /// the field as it is. Only a `number` is the same however it is written:
    /// the text `1.10` is not `1.1`.
    fn same_as(&self, field: &Self, number: bool) -> bool {
        fn sorted<'a>(items: impl Iterator<Item = &'a String>) -> BTreeSet<&'a str> {
            items.map(String::as_str).collect()
        }
        fn text(answer: &Answer) -> &str {
            answer.text.as_deref().unwrap_or_default()
        }
        let same_text = text(self) == text(field)
            || (number
                && matches!(
                    (text(self).parse::<f64>(), text(field).parse::<f64>()),
                    (Ok(a), Ok(b)) if a.to_bits() == b.to_bits()
                ))
            // A choice's "other" text is not part of the field.
            || self.choices.as_ref().is_some_and(|c| !c.is_empty());
        same_text
            && sorted(self.choices.iter().flatten()) == sorted(field.choices.iter().flatten())
            && sorted(self.users.iter().flatten().map(|u| &u.id))
                == sorted(field.users.iter().flatten().map(|u| &u.id))
            && self.date == field.date
            && self.time.as_deref().map(clock) == field.time.as_deref().map(clock)
            && self.rich_text() == field.rich_text()
    }
}

/// `value` as a warning quotes it: whole when short, else its start.
fn excerpt(value: &str) -> String {
    const MAX_CHARS: usize = 200;
    match value.char_indices().nth(MAX_CHARS) {
        Some((end, _)) => format!("{}...", &value[..end]),
        None => value.to_string(),
    }
}

/// The chosen choices in words: the path of a cascading choice, else the
/// labels, with the "other" choice's text.
fn describe_choices(question: &Question, ids: &[String], other_text: Option<&str>) -> String {
    let label = |id: &String| -> String {
        let shown = choice_path(&question.choices, id)
            .and_then(|path| path.last().map(ToString::to_string))
            .unwrap_or_else(|| id.clone());
        let is_other = question.choices.iter().any(|c| c.other && &c.id == id);
        match other_text.filter(|text| is_other && !text.is_empty()) {
            Some(text) => format!("{shown}: {text}"),
            None => shown,
        }
    };
    let separator = if question.kind == "cc" { " > " } else { ", " };
    ids.iter().map(label).collect::<Vec<_>>().join(separator)
}

/// A question of a form.
#[derive(Debug, Clone, Default, Deserialize)]
struct Question {
    #[serde(default)]
    label: String,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(rename = "questionKey")]
    key: Option<String>,
    description: Option<String>,
    #[serde(default)]
    choices: Vec<JiraFormChoice>,
    #[serde(rename = "jiraField")]
    jira_field: Option<String>,
    #[serde(rename = "dcId")]
    data_connection: Option<String>,
    #[serde(default)]
    validation: Validation,
}

impl Question {
    fn is_number(&self) -> bool {
        self.kind == "no"
    }

    /// Whether its answer is choices.
    fn takes_choices(&self) -> bool {
        matches!(self.kind.as_str(), "cc" | "cd" | "cl" | "cm" | "cs")
    }
}

/// What the Jira field linked to a question holds.
enum FieldNow {
    /// No field to overwrite: the question is not linked, or it takes files,
    /// whose field Jira does not report.
    Unlinked,
    Holds(Answer),
    /// The question is linked, and Jira did not say what the field holds.
    Unread,
}

/// The part of a question's validation that is reported.
#[derive(Debug, Clone, Default, Deserialize)]
struct Validation {
    #[serde(default)]
    rq: bool,
}

/// The name of a question type's code.
fn type_name(code: &str) -> &str {
    match code {
        "at" => "attachment",
        "cc" => "cascading dropdown",
        "cd" => "dropdown",
        "cl" => "multiselect",
        "cm" => "checkboxes",
        "cs" => "radio buttons",
        "ob" => "assets object",
        "da" => "date",
        "dt" => "date and time",
        "no" => "number",
        "rt" => "paragraph",
        "te" => "email",
        "tl" => "long text",
        "pg" => "paragraph (legacy)",
        "ts" => "short text",
        "tu" => "URL",
        "ti" => "time",
        "um" => "users",
        "us" => "user",
        other => other,
    }
}

/// What a form asks.
#[derive(Debug, Deserialize)]
struct Design {
    #[serde(default)]
    questions: BTreeMap<String, Question>,
    #[serde(default)]
    conditions: serde_json::Map<String, Value>,
    #[serde(default)]
    layout: Vec<Value>,
    settings: Settings,
}

#[derive(Debug, Deserialize)]
struct Settings {
    #[serde(default)]
    name: String,
    #[serde(default)]
    submit: SubmitSettings,
}

#[derive(Debug, Default, Deserialize)]
struct SubmitSettings {
    #[serde(default)]
    lock: bool,
    #[serde(default)]
    pdf: bool,
}

/// What has been filled in.
#[derive(Debug, Deserialize)]
struct State {
    status: JiraFormStatus,
    visibility: JiraFormVisibility,
    #[serde(default)]
    answers: BTreeMap<String, Answer>,
}

/// `GET issue/{key}/form/{id}`.
#[derive(Debug, Deserialize)]
struct RawForm {
    id: String,
    updated: Option<String>,
    design: Design,
    state: State,
}

/// The IDs of the questions in the order the layout places them.
fn layout_order(node: &Value, order: &mut Vec<String>) {
    match node {
        Value::Object(map) => {
            if map.get("extensionKey").and_then(Value::as_str) == Some("question") {
                if let Some(id) = map.get("parameters").and_then(|p| p.get("id")) {
                    let id = id
                        .as_str()
                        .map_or_else(|| id.to_string(), ToString::to_string);
                    order.push(id);
                }
            }
            map.values().for_each(|value| layout_order(value, order));
        }
        Value::Array(items) => items.iter().for_each(|item| layout_order(item, order)),
        _ => {}
    }
}

impl RawForm {
    /// The question IDs: as laid out, then any the layout leaves out.
    fn question_ids(&self) -> Vec<String> {
        let mut laid_out = Vec::new();
        self.design
            .layout
            .iter()
            .for_each(|section| layout_order(section, &mut laid_out));
        let mut rest: Vec<&String> = self.design.questions.keys().collect();
        rest.sort_by_key(|id| (id.parse::<u64>().unwrap_or(u64::MAX), id.as_str()));
        let mut seen = BTreeSet::new();
        laid_out
            .into_iter()
            .chain(rest.into_iter().cloned())
            .filter(|id| self.design.questions.contains_key(id) && seen.insert(id.clone()))
            .collect()
    }

    /// Whether a question takes its choices or value from outside the form.
    fn has_external_data(&self) -> bool {
        self.design
            .questions
            .values()
            .any(|q| q.jira_field.is_some() || q.data_connection.is_some())
    }
}

/// `GET issue/{key}/form/{id}/externaldata`.
#[derive(Debug, Default, Deserialize)]
struct ExternalData {
    #[serde(default)]
    fields: BTreeMap<String, ExternalField>,
}

#[derive(Debug, Default, Deserialize)]
struct ExternalField {
    answer: Option<ExternalAnswer>,
    #[serde(default)]
    choices: Vec<JiraFormChoice>,
    #[serde(rename = "jiraField")]
    jira_field: Option<FieldDetails>,
}

#[derive(Debug, Default, Deserialize)]
struct FieldDetails {
    system: Option<String>,
    custom: Option<String>,
}

impl FieldDetails {
    /// Whether the field takes any value, so its choices are only those in use.
    fn takes_any_value(&self) -> bool {
        self.system.as_deref() == Some("labels")
            || self
                .custom
                .as_deref()
                .is_some_and(|custom| custom.ends_with(":labels"))
    }
}

/// A Jira field's value, where choices are objects and not IDs.
#[derive(Debug, Default, Deserialize)]
struct ExternalAnswer {
    text: Option<String>,
    choices: Option<Vec<JiraFormChoice>>,
    users: Option<Vec<FormUser>>,
    date: Option<String>,
    time: Option<String>,
    adf: Option<Value>,
}

impl ExternalAnswer {
    fn answer(&self) -> Answer {
        Answer {
            text: self.text.clone(),
            choices: self
                .choices
                .as_ref()
                .map(|choices| choices.iter().map(|c| c.id.clone()).collect()),
            users: self.users.clone(),
            date: self.date.clone(),
            time: self.time.clone(),
            adf: self.adf.clone(),
            files: None,
        }
    }
}

/// A form with what is outside it filled in.
struct LoadedForm {
    raw: RawForm,
    external: ExternalData,
}

impl LoadedForm {
    /// The question `id`, with the choices of its Jira field or data
    /// connection when the form lists none.
    fn question(&self, id: &str) -> Question {
        let mut question = self
            .raw
            .design
            .questions
            .get(id)
            .cloned()
            .unwrap_or_default();
        if question.choices.is_empty() {
            if let Some(field) = self.external.fields.get(id) {
                question.choices.clone_from(&field.choices);
            }
        }
        question
    }

    /// What the Jira field linked to question `id` holds.
    fn field_now(&self, id: &str) -> FieldNow {
        let question = self.raw.design.questions.get(id);
        let Some(question) = question.filter(|q| q.jira_field.is_some() && q.kind != "at") else {
            return FieldNow::Unlinked;
        };
        let answer = self
            .external
            .fields
            .get(id)
            .and_then(|field| field.answer.as_ref())
            .map(ExternalAnswer::answer);
        match answer {
            // An Assets field may hold objects in a shape jiraiya does not
            // read, so one that seems empty is not taken to be.
            Some(answer) if question.kind == "ob" && answer.is_empty() => FieldNow::Unread,
            Some(answer) => FieldNow::Holds(answer),
            None => FieldNow::Unread,
        }
    }

    /// Whether question `id` is linked to a field that takes any value.
    fn takes_any_value(&self, id: &str) -> bool {
        self.external
            .fields
            .get(id)
            .and_then(|field| field.jira_field.as_ref())
            .is_some_and(FieldDetails::takes_any_value)
    }

    /// The form as jiraiya shows it.
    fn view(&self) -> JiraForm {
        let raw = &self.raw;
        let questions = raw
            .question_ids()
            .into_iter()
            .map(|id| {
                let question = self.question(&id);
                let answer = raw.state.answers.get(&id).filter(|a| !a.is_empty());
                // The field's value is only worth saying where it differs.
                let (jira_field_value, jira_field_unread) = match self.field_now(&id) {
                    FieldNow::Holds(field) => {
                        let answer = answer.cloned().unwrap_or_default();
                        let differs = !answer.same_as(&field, question.is_number());
                        let shown = field.display(&question).unwrap_or_default();
                        (differs.then_some(shown), false)
                    }
                    FieldNow::Unread => (None, true),
                    FieldNow::Unlinked => (None, false),
                };
                JiraFormQuestion {
                    key: question.key.clone(),
                    label: question.label.clone(),
                    kind: type_name(&question.kind).to_string(),
                    description: question.description.clone(),
                    required: question.validation.rq,
                    jira_field: question.jira_field.clone(),
                    answer: answer.and_then(|a| a.display(&question)),
                    value: answer.and_then(|a| serde_json::to_value(a).ok()),
                    jira_field_value,
                    jira_field_unread,
                    choices: question.choices,
                    id,
                }
            })
            .collect();
        JiraForm {
            id: raw.id.clone(),
            name: raw.design.settings.name.clone(),
            status: raw.state.status,
            visibility: raw.state.visibility,
            updated: raw.updated.clone(),
            locks_on_submit: raw.design.settings.submit.lock,
            pdf_on_submit: raw.design.settings.submit.pdf,
            has_conditions: !raw.design.conditions.is_empty(),
            questions,
        }
    }
}

/// A form on an issue, with its questions and answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraForm {
    /// The ID of this form on this issue.
    pub id: String,
    /// The form's name.
    pub name: String,
    /// Whether it is open, submitted or locked.
    pub status: JiraFormStatus,
    /// Whether customers can see it.
    pub visibility: JiraFormVisibility,
    /// When it was last changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    /// Whether submitting it locks it.
    pub locks_on_submit: bool,
    /// Whether submitting it attaches a PDF to the issue.
    pub pdf_on_submit: bool,
    /// Whether conditions hide some of it depending on the answers.
    pub has_conditions: bool,
    /// The questions, in the form's order.
    pub questions: Vec<JiraFormQuestion>,
}

/// A question of a form and its answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraFormQuestion {
    /// The question's ID in the form.
    pub id: String,
    /// Its key, where the form's author gave one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The question.
    pub label: String,
    /// The type of question.
    #[serde(rename = "type")]
    pub kind: String,
    /// The author's description of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether an answer is required.
    pub required: bool,
    /// The Jira field it is linked to, which saving the form writes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jira_field: Option<String>,
    /// The choices it offers.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<JiraFormChoice>,
    /// The answer in words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// The answer as the API holds it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    /// What the linked Jira field holds, where that is not the answer: empty
    /// for a field with no value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jira_field_value: Option<String>,
    /// Whether it is linked to a field whose value Jira did not say.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub jira_field_unread: bool,
}

/// The answer to give one question, as the user writes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JiraFormAnswerInput {
    /// The question's ID, key or label.
    pub question: String,
    /// The answer: one value, or one per choice, user or cascading level.
    /// None, and no `other`, clears the answer.
    pub values: Vec<String>,
    /// The text of the question's "other" choice, which this chooses.
    pub other: Option<String>,
}

/// One change a save makes to a form's answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraFormChange {
    /// The question's ID.
    pub id: String,
    /// The question.
    pub question: String,
    /// The answer now.
    pub from: Option<String>,
    /// The answer after, `None` to clear it.
    pub to: Option<String>,
    /// The Jira field the question is linked to, which is written too.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jira_field: Option<String>,
    /// What that field holds before the save: empty for no value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jira_field_value: Option<String>,
    /// Whether Jira did not say what that field holds.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub jira_field_unread: bool,
}

/// A Jira field whose value a save overwrites, which has to be allowed.
///
/// The question was not named, the answer empties the field, the field was
/// edited since the form was answered, or its value could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraFormFieldWrite {
    /// The field.
    pub jira_field: String,
    /// The linked question.
    pub question: String,
    /// What the field holds now, `None` for nothing.
    pub from: Option<String>,
    /// What it will hold, `None` for nothing.
    pub to: Option<String>,
    /// Whether the save names the question; else Jira writes the answer the
    /// form already holds.
    pub named: bool,
    /// Whether Jira did not say what the field holds, so `from` is not known.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
}

impl JiraFormFieldWrite {
    /// What the save does to the field, for a person to judge.
    fn warning(&self) -> String {
        let Self {
            jira_field,
            question,
            ..
        } = self;
        let shown = |value: &Option<String>| {
            value
                .as_deref()
                .map_or_else(|| "(empty)".to_string(), excerpt)
        };
        let (from, to) = (shown(&self.from), shown(&self.to));
        match (self.named, self.unread) {
            (false, false) => format!(
                "Saving overwrites Jira field {jira_field} with the stored answer to \
                 {question:?}, which you did not name: {from} becomes {to}"
            ),
            (false, true) => format!(
                "Saving writes the stored answer to {question:?}, which you did not name, to \
                 Jira field {jira_field} ({to}) over a value jiraiya could not read"
            ),
            (true, true) => format!(
                "Saving writes {to} to Jira field {jira_field} (question {question:?}) over a \
                 value jiraiya could not read"
            ),
            (true, false) if self.to.is_none() => format!(
                "Saving empties Jira field {jira_field} (question {question:?}), which holds {from}"
            ),
            (true, false) => format!(
                "Saving overwrites Jira field {jira_field}, edited since the form was answered: \
                 {from} becomes {to} (question {question:?})"
            ),
        }
    }
}

/// A save of answers, checked and ready to send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraFormAnswerPlan {
    /// The issue.
    pub issue: String,
    /// The form on it.
    pub form_id: String,
    /// The form's name.
    pub form_name: String,
    /// Who can see it.
    pub visibility: JiraFormVisibility,
    /// What to know before sending it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Field values it overwrites that have to be allowed first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overwrites: Vec<JiraFormFieldWrite>,
    /// The answers it changes.
    pub changes: Vec<JiraFormChange>,
    /// The request body.
    pub body: Value,
    /// Whether Jira may write a linked field: an answer to a linked question
    /// is sent, or held by the form.
    #[serde(skip)]
    writes_fields: bool,
}

/// A change of a form's status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JiraFormAction {
    /// Submit an open form.
    Submit,
    /// Reopen a submitted or locked one.
    Reopen,
}

impl JiraFormAction {
    /// The word for messages, and the endpoint's last segment.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Submit => "submit",
            Self::Reopen => "reopen",
        }
    }
}

/// A submit or reopen, read and ready to send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraFormTransition {
    /// The issue.
    pub issue: String,
    /// The form on it.
    pub form_id: String,
    /// The form's name.
    pub form_name: String,
    /// What is to be done.
    pub action: JiraFormAction,
    /// The status now.
    pub status: JiraFormStatus,
    /// Whether the form is already where `action` would put it, so that
    /// nothing is to be sent.
    pub unchanged: bool,
    /// Whether submitting this form locks it.
    pub locks_on_submit: bool,
    /// Whether submitting this form attaches a PDF of it to the issue.
    pub pdf_on_submit: bool,
    /// Required questions the form holds no answer for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unanswered_required: Vec<String>,
    /// What to know before sending it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Each question's answer and field value as they were read, so that a
    /// second reading shows whether anything changed.
    #[serde(skip)]
    read: Vec<(String, Option<Answer>, Option<Answer>)>,
}

/// A write to a form, for what is said when its outcome is not known.
struct FormWrite {
    /// For a failure that leaves open whether Jira did it.
    unknown: Create,
    /// For a success whose response could not be read.
    done: Create,
}

impl FormWrite {
    fn new(may_have: String, has: String, check: &str) -> Self {
        Self {
            unknown: Create::new(may_have, check),
            done: Create::new(has, check),
        }
    }

    /// `error`, from sending the write.
    fn send_failed(&self, error: anyhow::Error) -> anyhow::Error {
        let succeeded = error
            .downcast_ref::<UnreadBody>()
            .is_some_and(|unread| (200..300).contains(&unread.status));
        if succeeded {
            self.done.response_unread(error)
        } else {
            self.unknown.send_failed(error)
        }
    }
}

/// The answer of a submit or reopen.
#[derive(Debug, Deserialize)]
struct StatusResponse {
    status: JiraFormStatus,
}

/// A question as the user might name it, for errors.
fn describe_question(id: &str, question: &Question) -> String {
    let key = question
        .key
        .as_deref()
        .map(|key| format!("{key}, "))
        .unwrap_or_default();
    format!("{id} ({key}{:?})", question.label)
}

/// The ID of the question `name` names: its ID, its key, or its label.
fn find_question(form: &LoadedForm, name: &str) -> Result<String> {
    let questions = &form.raw.design.questions;
    if questions.contains_key(name) {
        return Ok(name.to_string());
    }
    let matching = |test: &dyn Fn(&Question) -> bool| -> Vec<&String> {
        questions
            .iter()
            .filter(|(_, q)| test(q))
            .map(|(id, _)| id)
            .collect()
    };
    let mut found = matching(&|q| q.key.as_deref() == Some(name));
    if found.is_empty() {
        let wanted = name.to_lowercase();
        found = matching(&|q| q.label.to_lowercase() == wanted);
    }
    match found.as_slice() {
        [id] => Ok((*id).clone()),
        [] => {
            let all: Vec<String> = form
                .raw
                .question_ids()
                .iter()
                .map(|id| describe_question(id, &form.question(id)))
                .collect();
            bail!(
                "The form has no question {name:?}. Its questions are: {}",
                all.join("; ")
            )
        }
        several => bail!(
            "Several questions match {name:?}: name one by its ID ({})",
            several
                .iter()
                .map(|id| id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The choice `value` names among `choices`: by label, then ID, then label in
/// any case.
fn find_choice<'a>(choices: &'a [JiraFormChoice], value: &str) -> Result<&'a JiraFormChoice> {
    let lower = value.to_lowercase();
    let tests: [&dyn Fn(&JiraFormChoice) -> bool; 3] =
        [&|c| c.label == value, &|c| c.id == value, &|c| {
            c.label.to_lowercase() == lower
        }];
    for test in tests {
        let found: Vec<&JiraFormChoice> = choices.iter().filter(|c| test(c)).collect();
        match found.as_slice() {
            [] => {}
            [choice] => return Ok(choice),
            several => bail!(
                "Several choices are called {value:?}: name one by its ID ({})",
                several
                    .iter()
                    .map(|c| c.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
    let offered: Vec<String> = choices
        .iter()
        .map(|c| format!("{:?} (ID {})", c.label, c.id))
        .collect();
    bail!(
        "No choice {value:?}. The choices are: {}",
        if offered.is_empty() {
            "none".to_string()
        } else {
            offered.join(", ")
        }
    )
}

/// The one value of a question that takes one.
fn single(values: &[String]) -> Result<&str> {
    match values {
        [value] => Ok(value),
        _ => bail!("It takes one value, and {} were given", values.len()),
    }
}

/// `value` as a date, `YYYY-MM-DD`.
fn date(value: &str) -> Result<String> {
    jiff::civil::Date::strptime("%Y-%m-%d", value)
        .map(|date| date.to_string())
        .map_err(|_| anyhow!("{value:?} is not a date (YYYY-MM-DD)"))
}

/// `value` as a time of day, `HH:MM`.
fn time(value: &str) -> Result<String> {
    jiff::civil::Time::strptime("%H:%M", value)
        .map(|time| time.strftime("%H:%M").to_string())
        .map_err(|_| anyhow!("{value:?} is not a time (HH:MM, 24-hour)"))
}

/// The choice IDs `values` and `other` name for a question of choices.
fn chosen(
    question: &Question,
    any_value: bool,
    values: &[String],
    other: Option<&str>,
    warnings: &mut Vec<String>,
) -> Result<Vec<String>> {
    let mut ids: Vec<String> = Vec::new();
    if question.kind == "cc" {
        // Each value is a level below the one before.
        let mut level = question.choices.as_slice();
        for value in values {
            let choice = find_choice(level, value)?;
            ids.push(choice.id.clone());
            level = &choice.children;
        }
    } else if any_value {
        ids.extend(values.iter().cloned());
    } else if question.choices.is_empty() {
        warnings.push(format!(
            "The choices of {:?} could not be listed, so its values are not checked",
            question.label
        ));
        ids.extend(values.iter().cloned());
    } else {
        for value in values {
            ids.push(find_choice(&question.choices, value)?.id.clone());
        }
    }
    if other.is_some() {
        let choice = question
            .choices
            .iter()
            .find(|c| c.other)
            .context("It has no \"other\" choice, so it takes no other text")?;
        if !ids.contains(&choice.id) {
            ids.push(choice.id.clone());
        }
    }
    let mut seen = BTreeSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    if matches!(question.kind.as_str(), "cd" | "cs") && ids.len() > 1 {
        bail!("It takes one choice, and {} were given", ids.len());
    }
    Ok(ids)
}

impl AtlassianClient {
    /// The URL of a Forms API resource, `path` below the API's root.
    async fn forms_url(&self, path: &str) -> Result<String> {
        self.require_jira_cloud(WHAT, ServerDcGap::CloudOnly)?;
        // The OAuth gateway serves it under the site's own `/forms`.
        if self.uses_oauth() {
            return Ok(format!("{}/forms/{path}", self.instance_url()));
        }
        let cloud_id = self.site_cloud_id().await?;
        Ok(format!(
            "{}/jira/forms/cloud/{cloud_id}/{path}",
            self.forms_api_base()
        ))
    }

    /// Where an API token's Forms requests go.
    fn forms_api_base(&self) -> &str {
        // A test's mock site stands for the API too, so that no test reaches
        // the real one.
        #[cfg(test)]
        if ["http://127.0.0.1:", "http://localhost:"]
            .iter()
            .any(|local| self.instance_url().starts_with(local))
        {
            return self.instance_url();
        }
        crate::atlassian::oauth::API_BASE
    }

    /// `issue/{key}/form`, and the form's ID and what follows it.
    fn form_path(key: &str, form_id: Option<&str>, tail: &str) -> Result<String> {
        let mut path = format!("issue/{}/form", path_segment("issue key", key)?);
        if let Some(id) = form_id {
            let _ = write!(path, "/{}{tail}", path_segment("form ID", id)?);
        }
        Ok(path)
    }

    /// The forms on an issue.
    ///
    /// # Errors
    ///
    /// When the client uses a personal access token, or Jira refuses the
    /// request.
    pub async fn list_issue_forms(&self, key: &str) -> Result<Vec<JiraFormSummary>> {
        let url = self.forms_url(&Self::form_path(key, None, "")?).await?;
        let response = Self::ensure_success(self.get_json(&url).await?).await?;
        let entries: Vec<IndexEntry> =
            Self::parse_json(response, "Failed to parse the list of forms").await?;
        Ok(entries.into_iter().map(Into::into).collect())
    }

    /// Reads a form and, where it has any, what it takes from outside itself.
    async fn load_form(&self, key: &str, form_id: &str) -> Result<LoadedForm> {
        let url = self
            .forms_url(&Self::form_path(key, Some(form_id), "")?)
            .await?;
        let response = Self::ensure_success(self.get_json(&url).await?).await?;
        let raw: RawForm = Self::parse_json(response, "Failed to parse the form").await?;
        let external = if raw.has_external_data() {
            let url = self
                .forms_url(&Self::form_path(key, Some(form_id), "/externaldata")?)
                .await?;
            let response = Self::ensure_success(self.get_json(&url).await?).await?;
            Self::parse_json(response, "Failed to parse the form's external data").await?
        } else {
            ExternalData::default()
        };
        Ok(LoadedForm { raw, external })
    }

    /// A form on an issue, with its questions and answers.
    ///
    /// # Errors
    ///
    /// When the client uses a personal access token, or Jira refuses the
    /// request.
    pub async fn get_issue_form(&self, key: &str, form_id: &str) -> Result<JiraForm> {
        Ok(self.load_form(key, form_id).await?.view())
    }

    /// Checks `inputs` against the form and works out what saving them would
    /// change. Only reads.
    ///
    /// # Errors
    ///
    /// When the form is not open, an input names no question or gives an
    /// answer the question does not take, or a read fails.
    pub async fn plan_form_answers(
        &self,
        key: &str,
        form_id: &str,
        inputs: &[JiraFormAnswerInput],
    ) -> Result<JiraFormAnswerPlan> {
        if inputs.is_empty() {
            bail!("Give at least one answer");
        }
        let form = self.load_form(key, form_id).await?;
        let status = form.raw.state.status;
        if status != JiraFormStatus::Open {
            bail!(
                "The form is {}, so its answers are not changed: reopen it first (`jiraiya jira \
                 form reopen {key} {form_id}`, MCP `jira_form_reopen`). Nothing was saved",
                status.name()
            );
        }

        let mut warnings = Vec::new();
        let mut new: BTreeMap<String, Answer> = BTreeMap::new();
        for input in inputs {
            let id = find_question(&form, &input.question)?;
            let question = form.question(&id);
            let answer = self
                .encode_answer(&form, &id, &question, input, &mut warnings)
                .await
                .with_context(|| format!("Question {}", describe_question(&id, &question)))?;
            if new.insert(id.clone(), answer).is_some() {
                bail!(
                    "Question {} is answered twice",
                    describe_question(&id, &question)
                );
            }
        }

        let mut changes = Vec::new();
        let mut overwrites = Vec::new();
        let mut writes_fields = false;
        for id in form.raw.question_ids() {
            let question = form.question(&id);
            let stored = form.raw.state.answers.get(&id);
            let named = new.get(&id);
            let field = form.field_now(&id);
            if let Some(answer) = named {
                changes.push(JiraFormChange {
                    id: id.clone(),
                    question: question.label.clone(),
                    from: stored.and_then(|a| a.display(&question)),
                    to: answer.display(&question),
                    jira_field: question.jira_field.clone(),
                    jira_field_value: match &field {
                        FieldNow::Holds(field) => {
                            Some(field.display(&question).unwrap_or_default())
                        }
                        _ => None,
                    },
                    jira_field_unread: matches!(field, FieldNow::Unread),
                });
            }
            // Jira writes what is sent and what the form holds, even an empty
            // answer; a question never answered has nothing to write.
            let (Some(written), Some(jira_field)) = (named.or(stored), &question.jira_field) else {
                continue;
            };
            let (from, unread) = match field {
                FieldNow::Unlinked => continue,
                FieldNow::Unread => (None, true),
                FieldNow::Holds(field) => {
                    let number = question.is_number();
                    let allowed_anyway = named.is_some()
                        && !written.is_empty()
                        && stored.is_none_or(|stored| stored.same_as(&field, number));
                    if written.same_as(&field, number) || allowed_anyway {
                        writes_fields = true;
                        continue;
                    }
                    (field.display(&question), false)
                }
            };
            writes_fields = true;
            overwrites.push(JiraFormFieldWrite {
                jira_field: jira_field.clone(),
                question: question.label.clone(),
                from,
                to: written.display(&question),
                named: named.is_some(),
                unread,
            });
        }

        if form.raw.state.visibility == JiraFormVisibility::External {
            warnings.push(EXTERNAL_NOTE.to_string());
        }
        let linked: Vec<&str> = changes
            .iter()
            .filter_map(|c| c.jira_field.as_deref())
            .collect();
        if !linked.is_empty() {
            warnings.push(format!(
                "Saving also writes the linked Jira field(s) {}, and empties the field of a \
                 cleared answer",
                linked.join(", ")
            ));
        }
        warnings.extend(overwrites.iter().map(JiraFormFieldWrite::warning));

        Ok(JiraFormAnswerPlan {
            issue: key.to_string(),
            form_id: form.raw.id.clone(),
            form_name: form.raw.design.settings.name.clone(),
            visibility: form.raw.state.visibility,
            changes,
            overwrites,
            body: serde_json::json!({ "answers": new }),
            warnings,
            writes_fields,
        })
    }

    /// The API's form of one input.
    async fn encode_answer(
        &self,
        form: &LoadedForm,
        id: &str,
        question: &Question,
        input: &JiraFormAnswerInput,
        warnings: &mut Vec<String>,
    ) -> Result<Answer> {
        let values = input.values.as_slice();
        let other = input.other.as_deref();
        let kind = question.kind.as_str();
        if matches!(kind, "at" | "ob") {
            bail!(
                "jiraiya cannot answer a question of type {}: answer it in Jira",
                type_name(kind)
            );
        }
        let choice_kind = question.takes_choices();
        if other.is_some() && !choice_kind {
            bail!("A question of type {} takes no other text", type_name(kind));
        }
        let blank_paragraph =
            matches!(kind, "rt" | "pg") && matches!(values, [value] if value.trim().is_empty());
        if other.is_none() && (values.is_empty() || blank_paragraph) {
            // Jira leaves a linked field as it is when its choices are only
            // left out, and empties it for an empty list of them.
            return Ok(Answer {
                choices: (choice_kind && question.jira_field.is_some()).then(Vec::new),
                ..Answer::default()
            });
        }
        let mut answer = Answer::default();
        match kind {
            "ts" | "tl" | "te" | "tu" | "pg" => answer.text = Some(single(values)?.to_string()),
            "no" => {
                let value = single(values)?.trim();
                if !value.parse::<f64>().is_ok_and(f64::is_finite) {
                    bail!("{value:?} is not a number");
                }
                answer.text = Some(value.to_string());
            }
            "rt" => {
                let doc = markdown_to_validated_adf(single(values)?)?;
                answer.adf = Some(serde_json::to_value(&*doc)?);
            }
            "da" => answer.date = Some(date(single(values)?)?),
            "ti" => answer.time = Some(time(single(values)?)?),
            "dt" => {
                let value = single(values)?;
                let (day, clock) = value
                    .split_once([' ', 'T'])
                    .with_context(|| format!("{value:?} is not \"YYYY-MM-DD HH:MM\""))?;
                answer.date = Some(date(day)?);
                answer.time = Some(time(clock)?);
            }
            "us" | "um" => {
                if kind == "us" {
                    single(values)?;
                }
                let mut users: Vec<FormUser> = Vec::new();
                for value in values {
                    let user = self.form_user(value).await?;
                    if !users.iter().any(|u| u.id == user.id) {
                        users.push(user);
                    }
                }
                answer.users = Some(users);
            }
            _ if choice_kind => {
                let mut ids = chosen(question, form.takes_any_value(id), values, other, warnings)?;
                let held = form.raw.state.answers.get(id);
                let held_ids = held.and_then(|a| a.choices.as_deref()).unwrap_or_default();
                // `other` alone, where several can be chosen, adds to them.
                if values.is_empty() && matches!(kind, "cl" | "cm") {
                    let mut kept = held_ids.to_vec();
                    ids.retain(|id| !kept.contains(id));
                    kept.append(&mut ids);
                    ids = kept;
                }
                // Choosing "other" again keeps the text it had.
                let other_still_chosen = question
                    .choices
                    .iter()
                    .any(|c| c.other && ids.contains(&c.id) && held_ids.contains(&c.id));
                answer.text = other.map(ToString::to_string).or_else(|| {
                    held.filter(|_| other_still_chosen)
                        .and_then(|a| a.text.clone())
                });
                answer.choices = Some(ids);
            }
            _ => bail!("jiraiya cannot answer a question of type {kind:?}: answer it in Jira"),
        }
        Ok(answer)
    }

    /// The user an account ID or `me` names. It is looked up, because a form
    /// stores an ID that nobody has as readily as a real one.
    async fn form_user(&self, value: &str) -> Result<FormUser> {
        let value = value.trim();
        if value.eq_ignore_ascii_case("me") {
            let me = self.get_myself().await?;
            return Ok(FormUser {
                id: me.account_id,
                name: me.display_name,
            });
        }
        if !is_account_id(value) {
            bail!(
                "{value:?} is not an account ID. Give an account ID or `me` (`jira user search`, \
                 MCP `jira_user_search`, finds one)"
            );
        }
        let user = self.get_jira_user(value).await?;
        if let Some(error) = user.error {
            bail!("No user was found with the account ID {value:?} ({error})");
        }
        Ok(FormUser {
            id: user.account_id,
            name: user.display_name.unwrap_or_default(),
        })
    }

    /// The path, below the Forms API's root, that `plan` puts to.
    ///
    /// # Errors
    ///
    /// When the key or the form ID cannot be part of a path.
    pub fn form_answers_path(plan: &JiraFormAnswerPlan) -> Result<String> {
        Self::form_path(&plan.issue, Some(&plan.form_id), "")
    }

    /// Sends a planned save and returns the form as Jira then holds it.
    ///
    /// # Errors
    ///
    /// When Jira refuses it, where a linked field may have kept the answers
    /// all the same, or when no answer shows whether it was saved. The error
    /// says which.
    pub async fn save_form_answers(&self, plan: &JiraFormAnswerPlan) -> Result<JiraFormStatus> {
        let url = self.forms_url(&Self::form_answers_path(plan)?).await?;
        let (issue, form_id) = (&plan.issue, &plan.form_id);
        let fields = if plan.writes_fields {
            " and the issue's linked Jira fields"
        } else {
            ""
        };
        let write = FormWrite::new(
            format!("The answers may have been saved to form {form_id} on {issue}"),
            format!("The answers were saved to form {form_id} on {issue}"),
            &format!(
                "the form with `jiraiya jira form get {issue} {form_id}` (MCP: \
                 `jira_form_get`){fields}"
            ),
        );
        let response = self.put_json(&url, &plan.body).await;
        let raw: RawForm = Self::form_written(
            response,
            &write,
            "Failed to parse the saved form",
            |status, error| {
                if plan.writes_fields && status != 401 {
                    error.context(format!(
                        "Jira refused the save, but a form can keep answers whose Jira field \
                         refused them: check with `jiraiya jira form get {issue} {form_id}` (MCP: \
                         `jira_form_get`)"
                    ))
                } else {
                    error
                }
            },
        )
        .await?;
        Ok(raw.state.status)
    }

    /// What answered a write to a form, or what is known of its outcome.
    /// `refused` adds to the error of an answer that shows it was not done.
    async fn form_written<T: serde::de::DeserializeOwned>(
        response: Result<reqwest::Response>,
        write: &FormWrite,
        parse_context: &'static str,
        refused: impl FnOnce(u16, anyhow::Error) -> anyhow::Error + Send,
    ) -> Result<T> {
        let response = response.map_err(|error| write.send_failed(error))?;
        let status = response.status().as_u16();
        let response = match Self::ensure_success(response).await {
            Ok(response) => response,
            Err(error) => {
                let error = write.unknown.answered(status, error);
                return Err(if is_unconfirmed(&error) {
                    error
                } else {
                    refused(status, error)
                });
            }
        };
        Self::parse_json(response, parse_context)
            .await
            .map_err(|error| write.done.response_unread(error))
    }

    /// Reads the form and works out what `action` would do. Only reads.
    ///
    /// # Errors
    ///
    /// When a read fails.
    pub async fn plan_form_transition(
        &self,
        key: &str,
        form_id: &str,
        action: JiraFormAction,
    ) -> Result<JiraFormTransition> {
        let form = self.load_form(key, form_id).await?;
        let status = form.raw.state.status;
        let settings = &form.raw.design.settings;
        let mut unanswered_required = Vec::new();
        let mut warnings = Vec::new();
        let unchanged = match action {
            JiraFormAction::Submit => status != JiraFormStatus::Open,
            JiraFormAction::Reopen => status == JiraFormStatus::Open,
        };
        let mut read = Vec::new();
        for id in form.raw.question_ids() {
            let field = match form.field_now(&id) {
                FieldNow::Holds(field) => Some(field),
                _ => None,
            };
            read.push((id.clone(), form.raw.state.answers.get(&id).cloned(), field));
        }
        if !unchanged {
            match action {
                JiraFormAction::Submit => {
                    for id in form.raw.question_ids() {
                        let question = form.question(&id);
                        let answer = form.raw.state.answers.get(&id).filter(|a| !a.is_empty());
                        let jira_field = question.jira_field.as_deref().unwrap_or_default();
                        // Submitting takes the field's value as the answer of
                        // a linked question.
                        let answered = match form.field_now(&id) {
                            FieldNow::Unlinked => answer.is_some(),
                            FieldNow::Unread => {
                                warnings.push(format!(
                                    "jiraiya could not read what Jira field {jira_field} holds, \
                                     which submitting takes as the answer to {:?}",
                                    question.label
                                ));
                                // Not known to be unanswered.
                                true
                            }
                            FieldNow::Holds(field) => {
                                let replaced = answer
                                    .filter(|answer| !answer.same_as(&field, question.is_number()));
                                if let Some(answer) = replaced {
                                    warnings.push(format!(
                                        "Submitting replaces the answer to {:?} ({}) with what \
                                         its Jira field {jira_field} holds now ({})",
                                        question.label,
                                        excerpt(&answer.display(&question).unwrap_or_default()),
                                        field.display(&question).map_or_else(
                                            || "nothing".to_string(),
                                            |value| excerpt(&value)
                                        ),
                                    ));
                                }
                                !field.is_empty()
                            }
                        };
                        if question.validation.rq && !answered {
                            unanswered_required.push(describe_question(&id, &question));
                        }
                    }
                    if !unanswered_required.is_empty() {
                        let hidden = if form.raw.design.conditions.is_empty() {
                            "Jira will refuse to submit"
                        } else {
                            "Jira refuses to submit unless a condition hides them"
                        };
                        warnings.push(format!(
                            "No answer to the required question(s) {}: {hidden}",
                            unanswered_required.join(", ")
                        ));
                    }
                    if settings.submit.lock {
                        warnings.push(
                            "Submitting locks this form: only a project admin can reopen it"
                                .to_string(),
                        );
                    }
                    if settings.submit.pdf {
                        warnings.push(PDF_NOTE.to_string());
                    }
                    if form.raw.state.visibility == JiraFormVisibility::External {
                        warnings.push(EXTERNAL_NOTE.to_string());
                    }
                }
                JiraFormAction::Reopen => {
                    if status == JiraFormStatus::Locked {
                        warnings.push(
                            "The form is locked, so reopening it needs the project's admin \
                             permission"
                                .to_string(),
                        );
                    }
                }
            }
        }
        Ok(JiraFormTransition {
            issue: key.to_string(),
            form_id: form.raw.id.clone(),
            form_name: form.raw.design.settings.name.clone(),
            action,
            status,
            unchanged,
            locks_on_submit: settings.submit.lock,
            pdf_on_submit: settings.submit.pdf,
            unanswered_required,
            warnings,
            read,
        })
    }

    /// The path, below the Forms API's root, that `transition` puts to.
    ///
    /// # Errors
    ///
    /// When the key or the form ID cannot be part of a path.
    pub fn form_transition_path(transition: &JiraFormTransition) -> Result<String> {
        Self::form_path(
            &transition.issue,
            Some(&transition.form_id),
            &format!("/action/{}", transition.action.name()),
        )
    }

    /// Submits or reopens a form, and returns the status it then has. Sends
    /// nothing for a transition that would leave the form unchanged.
    ///
    /// # Errors
    ///
    /// When Jira refuses it (an answer that fails the form's validation, or a
    /// locked form reopened without the permission to), or when no answer
    /// shows whether it was done. The error says which.
    pub async fn transition_form(&self, transition: &JiraFormTransition) -> Result<JiraFormStatus> {
        if transition.unchanged {
            return Ok(transition.status);
        }
        let url = self
            .forms_url(&Self::form_transition_path(transition)?)
            .await?;
        let (issue, form_id) = (&transition.issue, &transition.form_id);
        let submit = transition.action == JiraFormAction::Submit;
        let done = if submit { "submitted" } else { "reopened" };
        let mut effects = Vec::new();
        if submit && transition.locks_on_submit {
            effects.push("locked");
        }
        if submit && transition.pdf_on_submit {
            effects.push("given a PDF on the issue");
        }
        let effects = if effects.is_empty() {
            String::new()
        } else {
            format!(" (and so {})", effects.join(" and "))
        };
        let attachments = if submit && transition.pdf_on_submit {
            " and the issue's attachments"
        } else {
            ""
        };
        let write = FormWrite::new(
            format!("Form {form_id} on {issue} may have been {done}{effects}"),
            format!("Form {form_id} on {issue} was {done}{effects}"),
            &format!(
                "the form with `jiraiya jira form get {issue} {form_id}` (MCP: \
                 `jira_form_get`){attachments}"
            ),
        );
        let response = self.put_empty(&url).await;
        let answer: StatusResponse = Self::form_written(
            response,
            &write,
            "Failed to parse the form's status",
            |status, error| match status {
                422 if submit => error.context(format!(
                    "The form was not submitted: an answer fails its validation. `jiraiya jira \
                     form get {issue} {form_id}` lists the questions by ID"
                )),
                422 => error.context("Jira refused to reopen the form"),
                _ => error,
            },
        )
        .await?;
        Ok(answer.status)
    }
}

/// A mock site with Jira Forms, shared with the tests of the command and the
/// tools.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod test_support {
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::atlassian::client::AtlassianClient;

    /// The issue of the mock form.
    pub(crate) const ISSUE: &str = "PROJ-1";
    /// The form on it.
    pub(crate) const FORM: &str = "11111111-2222-3333-4444-555555555555";
    /// The path of the forms API of the mock site.
    pub(crate) const API: &str = "/jira/forms/cloud/cloud-1";
    /// An account ID of the right shape.
    pub(crate) const ALICE: &str = "123456:00000000-0000-0000-0000-00000000000a";

    pub(crate) fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    /// The path of the mock form, followed by `tail`.
    pub(crate) fn form_path(tail: &str) -> String {
        format!("{API}/issue/{ISSUE}/form/{FORM}{tail}")
    }

    pub(crate) async fn mount_get(server: &MockServer, at: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    pub(crate) async fn mount_tenant(server: &MockServer) {
        mount_get(server, "/_edge/tenant_info", json!({"cloudId": "cloud-1"})).await;
    }

    /// A form with a question of every type, one of them linked to the
    /// summary and one to the priority.
    pub(crate) fn form_body(status: &str, visibility: &str, answers: Value) -> Value {
        let choices = json!([
            {"id": "1", "label": "Alpha"},
            {"id": "2", "label": "Beta"},
            {"id": "3", "label": "Twin"},
            {"id": "4", "label": "Twin"},
            {"id": "5", "label": "Other", "other": true},
        ]);
        let q = |kind: &str, label: &str, key: &str| json!({"type": kind, "label": label, "questionKey": key, "validation": {}});
        let mut questions = json!({
            "1": q("ts", "Short text", "short"),
            "2": q("no", "Number", "num"),
            "3": q("rt", "Paragraph", "para"),
            "4": q("da", "Date", "date"),
            "5": q("dt", "Date and time", "when"),
            "6": q("ti", "Time", "time"),
            "7": q("cd", "Dropdown", "drop"),
            "8": q("cl", "Multiselect", "multi"),
            "9": q("cs", "Radio", "radio"),
            "10": q("cc", "Cascading", "cascade"),
            "11": q("us", "Owner", "owner"),
            "12": q("um", "Reviewers", "reviewers"),
            "13": q("at", "Evidence", "files"),
            "14": q("ts", "Summary", "summary"),
            "15": q("cd", "Priority", "priority"),
            "16": q("cl", "Labels", "labels"),
            "17": q("zz", "Novel", "novel"),
            "18": q("ob", "Asset", "asset"),
        });
        for id in ["7", "8", "9"] {
            questions[id]["choices"] = choices.clone();
        }
        questions["10"]["choices"] = json!([
            {"id": "1", "label": "Fruit", "children": [{"id": "11", "label": "Apple"}]},
            {"id": "2", "label": "Veg", "children": [{"id": "21", "label": "Leek"}]},
        ]);
        questions["1"]["validation"] = json!({"rq": true});
        questions["14"]["validation"] = json!({"rq": true});
        questions["14"]["jiraField"] = json!("summary");
        questions["15"]["jiraField"] = json!("priority");
        questions["16"]["jiraField"] = json!("labels");
        // The layout puts 2 before 1; the rest are left out of it.
        let node = |id: u32| {
            json!({"type": "extension", "attrs": {"extensionKey": "question",
                "parameters": {"id": id}}})
        };
        json!({
            "id": FORM,
            "updated": "2026-01-02T03:04:05Z",
            "design": {
                "settings": {"name": "Intake", "submit": {"lock": false, "pdf": false}},
                "conditions": {},
                "layout": [{"type": "doc", "content": [node(2), node(1)]}],
                "questions": questions,
            },
            "state": {"status": status, "visibility": visibility, "answers": answers},
        })
    }

    /// What the linked fields hold: the summary, the priority and no labels.
    pub(crate) fn external_body(summary: &str) -> Value {
        json!({"fields": {
            "14": {"jiraField": {"id": "summary", "system": "summary"},
                   "answer": {"text": summary}},
            "15": {"jiraField": {"id": "priority", "system": "priority"},
                   "choices": [{"id": "1", "name": "High"}, {"id": "2", "name": "Low"}],
                   "answer": {"choices": [{"id": "2", "name": "Low"}]}},
            "16": {"jiraField": {"id": "labels", "system": "labels"},
                   "choices": [], "answer": {"choices": []}},
        }})
    }

    /// Mounts the site's cloud ID, the form and its external data.
    pub(crate) async fn mount_form(
        server: &MockServer,
        status: &str,
        visibility: &str,
        answers: Value,
        summary: &str,
    ) {
        mount_tenant(server).await;
        mount_get(
            server,
            &form_path(""),
            form_body(status, visibility, answers),
        )
        .await;
        mount_get(server, &form_path("/externaldata"), external_body(summary)).await;
    }

    /// The bodies of the requests that change something.
    pub(crate) async fn writes(server: &MockServer) -> Vec<(String, String)> {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.method.as_str() != "GET")
            .map(|request| {
                (
                    request.url.path().to_string(),
                    String::from_utf8(request.body).unwrap(),
                )
            })
            .collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::test_support::*;
    use super::*;
    use crate::atlassian::auth::AtlassianAuth;
    use crate::atlassian::jira_deployment::ServerDcUnsupported;
    use crate::test_support::oauth_site::OAuthSite;

    fn input(question: &str, values: &[&str]) -> JiraFormAnswerInput {
        JiraFormAnswerInput {
            question: question.to_string(),
            values: values.iter().map(ToString::to_string).collect(),
            other: None,
        }
    }

    fn other(question: &str, text: &str) -> JiraFormAnswerInput {
        JiraFormAnswerInput {
            other: Some(text.to_string()),
            ..input(question, &[])
        }
    }

    async fn plan(
        server: &MockServer,
        inputs: &[JiraFormAnswerInput],
    ) -> Result<JiraFormAnswerPlan> {
        client(server).plan_form_answers(ISSUE, FORM, inputs).await
    }

    async fn refusal(server: &MockServer, inputs: &[JiraFormAnswerInput]) -> String {
        format!("{:#}", plan(server, inputs).await.unwrap_err())
    }

    async fn open_form(answers: Value) -> MockServer {
        let server = MockServer::start().await;
        mount_form(&server, "o", "i", answers, "Title").await;
        server
    }

    #[tokio::test]
    async fn the_list_goes_to_the_forms_api_and_the_cloud_id_is_read_once_without_credentials() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/_edge/tenant_info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"cloudId": "cloud-1"})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{API}/issue/{ISSUE}/form")))
            .and(header(
                "Authorization",
                "Basic dXNlckBleGFtcGxlLmNvbTp0b2tlbg==",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id": FORM, "name": "Intake", "submitted": true, "lock": true,
                 "internal": false, "updated": "2026-01-02T03:04:05Z"},
                {"id": "x", "name": "Plain"},
            ])))
            .expect(2)
            .mount(&server)
            .await;

        let client = client(&server);
        let forms = client.list_issue_forms(ISSUE).await.unwrap();
        client.list_issue_forms(ISSUE).await.unwrap();

        assert_eq!(forms[0].name, "Intake");
        assert!(forms[0].submitted && forms[0].locked);
        assert_eq!(forms[0].internal, Some(false));
        assert_eq!(forms[1].internal, None);
        let tenant = &server.received_requests().await.unwrap()[0];
        assert_eq!(tenant.url.path(), "/_edge/tenant_info");
        assert!(tenant.headers.get("authorization").is_none());
    }

    #[tokio::test]
    async fn an_unusable_cloud_id_sends_no_credentials_anywhere() {
        for answer in [
            ResponseTemplate::new(200).set_body_json(json!({"cloudId": "a/../b"})),
            ResponseTemplate::new(200).set_body_json(json!({"cloudId": ""})),
            ResponseTemplate::new(200).set_body_json(json!({})),
            ResponseTemplate::new(404),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/_edge/tenant_info"))
                .respond_with(answer)
                .mount(&server)
                .await;
            let error = client(&server).list_issue_forms(ISSUE).await.unwrap_err();
            assert!(format!("{error:#}").contains("cloud ID"), "{error:#}");
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn a_personal_access_token_is_refused_before_anything_is_sent() {
        let server = MockServer::start().await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let error = client.list_issue_forms(ISSUE).await.unwrap_err();
        assert!(error.downcast_ref::<ServerDcUnsupported>().is_some());
        assert!(client.get_issue_form(ISSUE, FORM).await.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_oauth_login_goes_through_the_gateway_and_asks_no_cloud_id() {
        let (site, client) = OAuthSite::start(3600).await;
        let at = format!("/ex/jira/cloud-1/forms/issue/{ISSUE}/form");
        mount_get(&site.server, &at, json!([])).await;
        mount_get(
            &site.server,
            &format!("{at}/{FORM}"),
            form_body("o", "i", json!({})),
        )
        .await;
        mount_get(
            &site.server,
            &format!("{at}/{FORM}/externaldata"),
            external_body("Title"),
        )
        .await;
        Mock::given(method("PUT"))
            .and(path(format!("{at}/{FORM}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(form_body("o", "i", json!({}))))
            .mount(&site.server)
            .await;
        for action in ["submit", "reopen"] {
            Mock::given(method("PUT"))
                .and(path(format!("{at}/{FORM}/action/{action}")))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"status": "submitted"})),
                )
                .mount(&site.server)
                .await;
        }

        assert!(client.list_issue_forms(ISSUE).await.unwrap().is_empty());
        let plan = client
            .plan_form_answers(ISSUE, FORM, &[input("short", &["x"])])
            .await
            .unwrap();
        client.save_form_answers(&plan).await.unwrap();
        for action in [JiraFormAction::Submit, JiraFormAction::Reopen] {
            let mut transition = client
                .plan_form_transition(ISSUE, FORM, action)
                .await
                .unwrap();
            transition.unchanged = false;
            client.transition_form(&transition).await.unwrap();
        }
        let requests = site.server.received_requests().await.unwrap();
        assert!(requests
            .iter()
            .all(|r| r.url.path().starts_with("/ex/jira/cloud-1/forms/")));
    }

    #[tokio::test]
    async fn a_form_shows_its_questions_in_layout_order_with_answers_in_words() {
        let server = MockServer::start().await;
        mount_form(
            &server,
            "l",
            "e",
            json!({
                "1": {"text": "hello"},
                "3": {"adf": {"version": 1, "type": "doc", "content": [{"type": "paragraph",
                    "content": [{"type": "text", "text": "rich",
                        "marks": [{"type": "strong"}]}]}]}},
                "5": {"date": "2026-01-02", "time": "13:45:00"},
                "8": {"choices": ["1", "99"]},
                "9": {"choices": ["5"], "text": "mine"},
                "10": {"choices": ["1", "11"]},
                "11": {"users": [{"id": ALICE, "name": "Alice"}]},
                "12": {"users": [{"id": "a", "name": ""}, {"id": "b", "name": "Bo"}]},
                "13": {"files": [{"name": "a.png"}]},
                "14": {"text": "Old title"},
                "15": {"choices": ["2"]},
                "4": {},
            }),
            "New title",
        )
        .await;

        let form = client(&server).get_issue_form(ISSUE, FORM).await.unwrap();

        assert_eq!(form.name, "Intake");
        assert_eq!(form.status, JiraFormStatus::Locked);
        assert_eq!(form.visibility, JiraFormVisibility::External);
        let ids: Vec<&str> = form.questions.iter().map(|q| q.id.as_str()).collect();
        assert_eq!(&ids[..4], ["2", "1", "3", "4"]);
        assert_eq!(ids.len(), 18);
        let question = |id: &str| form.questions.iter().find(|q| q.id == id).unwrap();
        let answer = |id: &str| question(id).answer.clone().unwrap_or_default();
        assert_eq!(answer("1"), "hello");
        assert_eq!(answer("3"), "**rich**");
        assert_eq!(answer("5"), "2026-01-02 13:45");
        assert_eq!(answer("8"), "Alpha, 99");
        assert_eq!(answer("9"), "Other: mine");
        assert_eq!(answer("10"), "Fruit > Apple");
        assert_eq!(answer("11"), "Alice");
        assert_eq!(answer("12"), "a, Bo");
        assert_eq!(answer("13"), "a.png");
        assert_eq!(question("4").answer, None);
        assert_eq!(question("4").value, None);
        assert_eq!(question("17").kind, "zz");
        assert!(question("1").required);
        // The linked field was edited since the form was answered.
        assert_eq!(
            question("14").jira_field_value.as_deref(),
            Some("New title")
        );
        // The same as the answer, so not repeated.
        assert_eq!(question("15").jira_field_value, None);
        assert_eq!(answer("15"), "Low");
        assert_eq!(question("15").choices[0].label, "High");
        assert_eq!(question("16").jira_field_value, None);
    }

    #[tokio::test]
    async fn a_form_with_nothing_outside_it_reads_no_external_data() {
        let server = MockServer::start().await;
        mount_tenant(&server).await;
        mount_get(
            &server,
            &form_path(""),
            json!({"id": FORM, "design": {"settings": {"name": "Bare"}},
                   "state": {"status": "s", "visibility": "i"}}),
        )
        .await;
        let form = client(&server).get_issue_form(ISSUE, FORM).await.unwrap();
        assert_eq!(form.status, JiraFormStatus::Submitted);
        assert!(form.questions.is_empty());
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn each_type_of_answer_is_sent_as_the_api_holds_it() {
        let server = open_form(json!({"1": {"text": "before"}})).await;
        mount_get(
            &server,
            "/rest/api/3/myself",
            json!({"accountId": "me-id", "displayName": "Me"}),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/user",
            json!({"accountId": ALICE, "displayName": "Alice", "active": true}),
        )
        .await;

        let plan = plan(
            &server,
            &[
                input("short text", &["after"]),
                input("num", &[" 4.5 "]),
                input("3", &["**bold**"]),
                input("date", &["2026-02-03"]),
                input("when", &["2026-02-03T08:05"]),
                input("time", &["23:59"]),
                input("drop", &["beta"]),
                input("multi", &["2", "Alpha", "Beta"]),
                other("radio", "mine"),
                input("cascade", &["Veg", "21"]),
                input("owner", &["me"]),
                input("reviewers", &[ALICE, ALICE]),
                input("summary", &["Renamed"]),
                input("priority", &["High"]),
                input("labels", &["brand-new"]),
            ],
        )
        .await
        .unwrap();

        let answers = &plan.body["answers"];
        assert_eq!(answers["1"], json!({"text": "after"}));
        assert_eq!(answers["2"], json!({"text": "4.5"}));
        assert_eq!(answers["3"]["adf"]["type"], "doc");
        assert_eq!(answers["4"], json!({"date": "2026-02-03"}));
        assert_eq!(answers["5"], json!({"date": "2026-02-03", "time": "08:05"}));
        assert_eq!(answers["6"], json!({"time": "23:59"}));
        assert_eq!(answers["7"], json!({"choices": ["2"]}));
        assert_eq!(answers["8"], json!({"choices": ["2", "1"]}));
        assert_eq!(answers["9"], json!({"choices": ["5"], "text": "mine"}));
        assert_eq!(answers["10"], json!({"choices": ["2", "21"]}));
        assert_eq!(
            answers["11"],
            json!({"users": [{"id": "me-id", "name": "Me"}]})
        );
        assert_eq!(
            answers["12"],
            json!({"users": [{"id": ALICE, "name": "Alice"}]})
        );
        assert_eq!(answers["15"], json!({"choices": ["1"]}));
        assert_eq!(answers["16"], json!({"choices": ["brand-new"]}));
        let change = |id: &str| plan.changes.iter().find(|c| c.id == id).unwrap();
        assert_eq!(change("1").from.as_deref(), Some("before"));
        assert_eq!(change("1").to.as_deref(), Some("after"));
        assert_eq!(change("9").to.as_deref(), Some("Other: mine"));
        assert_eq!(change("14").jira_field.as_deref(), Some("summary"));
        assert!(plan.overwrites.is_empty(), "{:?}", plan.overwrites);
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
        assert!(plan.warnings[0].contains("summary, priority, labels"));
    }

    #[tokio::test]
    async fn an_empty_answer_clears() {
        let server = open_form(json!({"1": {"text": "before"}})).await;
        let plan = plan(&server, &[input("short", &[])]).await.unwrap();
        assert_eq!(plan.body, json!({"answers": {"1": {}}}));
        assert_eq!(plan.changes[0].to, None);
    }

    #[tokio::test]
    async fn a_cleared_linked_choice_is_sent_as_an_empty_list_and_a_blank_paragraph_clears() {
        let server = open_form(json!({})).await;
        let plan = plan(
            &server,
            &[
                input("drop", &[]),
                input("labels", &[]),
                input("para", &[" \n  "]),
            ],
        )
        .await
        .unwrap();
        // Jira empties a linked field only for an empty list of choices.
        assert_eq!(
            plan.body,
            json!({"answers": {"3": {}, "7": {}, "16": {"choices": []}}})
        );
        assert!(plan.changes.iter().all(|change| change.to.is_none()));
    }

    #[tokio::test]
    async fn other_alone_adds_to_several_choices_and_keeps_its_text() {
        let server = open_form(json!({
            "8": {"choices": ["1", "5"], "text": "kept"},
            "9": {"choices": ["1"]},
        }))
        .await;
        let choices = |plan: &JiraFormAnswerPlan, id: &str| plan.body["answers"][id].clone();

        let added = plan(&server, &[other("multi", "new"), other("radio", "mine")])
            .await
            .unwrap();
        assert_eq!(
            choices(&added, "8"),
            json!({"choices": ["1", "5"], "text": "new"})
        );
        // Where one is chosen, it replaces.
        assert_eq!(
            choices(&added, "9"),
            json!({"choices": ["5"], "text": "mine"})
        );

        let again = plan(&server, &[input("multi", &["Beta", "Other"])])
            .await
            .unwrap();
        assert_eq!(
            choices(&again, "8"),
            json!({"choices": ["2", "5"], "text": "kept"})
        );
        let without = plan(&server, &[input("multi", &["Beta"])]).await.unwrap();
        assert_eq!(choices(&without, "8"), json!({"choices": ["2"]}));
    }

    #[tokio::test]
    async fn what_a_form_cannot_hold_is_refused() {
        let server = open_form(json!({})).await;
        mount_tenant(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/user"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        for (inputs, message) in [
            (vec![], "at least one answer"),
            (vec![input("nope", &["x"])], "no question \"nope\""),
            (vec![input("short", &["a", "b"])], "takes one value"),
            (
                vec![input("short", &["a"]), input("1", &["b"])],
                "answered twice",
            ),
            (vec![input("num", &["NaN"])], "not a number"),
            (vec![input("num", &["a"])], "not a number"),
            (vec![input("date", &["03/02/2026"])], "not a date"),
            (vec![input("time", &["8pm"])], "not a time"),
            (vec![input("when", &["2026-02-03"])], "YYYY-MM-DD HH:MM"),
            (vec![input("drop", &["Gamma"])], "No choice \"Gamma\""),
            (vec![input("drop", &["Twin"])], "name one by its ID (3, 4)"),
            (vec![input("drop", &["1", "2"])], "takes one choice"),
            (vec![input("cascade", &["Leek"])], "No choice \"Leek\""),
            (
                vec![input("cascade", &["Veg", "Apple"])],
                "No choice \"Apple\"",
            ),
            (vec![input("priority", &["Urgent"])], "No choice \"Urgent\""),
            (vec![other("short", "x")], "takes no other text"),
            (vec![other("priority", "x")], "no \"other\" choice"),
            (vec![input("owner", &["Alice"])], "not an account ID"),
            (vec![input("owner", &[ALICE, ALICE])], "takes one value"),
            (vec![input("reviewers", &[ALICE])], "No user was found"),
            (vec![input("files", &["a.png"])], "type attachment"),
            (vec![input("asset", &[])], "type assets object"),
            (vec![input("novel", &["x"])], "type \"zz\""),
        ] {
            let message_seen = refusal(&server, &inputs).await;
            assert!(message_seen.contains(message), "{message}: {message_seen}");
        }
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_label_two_questions_share_is_refused() {
        let server = MockServer::start().await;
        mount_tenant(&server).await;
        mount_get(
            &server,
            &form_path(""),
            json!({"id": FORM, "design": {"settings": {"name": "F"}, "questions": {
                "1": {"type": "ts", "label": "Name"},
                "2": {"type": "ts", "label": "name"},
                "3": {"type": "cd", "label": "Empty"},
            }}, "state": {"status": "o", "visibility": "i"}}),
        )
        .await;
        let message = refusal(&server, &[input("NAME", &["x"])]).await;
        assert!(message.contains("by its ID (1, 2)"), "{message}");
        // Choices that cannot be listed are sent as given, and said so.
        let plan = plan(&server, &[input("Empty", &["7"])]).await.unwrap();
        assert_eq!(plan.body, json!({"answers": {"3": {"choices": ["7"]}}}));
        assert!(plan.warnings[0].contains("not checked"));
    }

    #[tokio::test]
    async fn a_submitted_or_locked_form_takes_no_answers() {
        for (status, name) in [("s", "submitted"), ("l", "locked")] {
            let server = MockServer::start().await;
            mount_form(&server, status, "i", json!({}), "Title").await;
            let message = refusal(&server, &[input("short", &["x"])]).await;
            assert!(
                message.contains(&format!("The form is {name}")),
                "{message}"
            );
            assert!(message.contains("jira form reopen"), "{message}");
            assert!(writes(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_save_says_which_edited_fields_it_overwrites() {
        let server = MockServer::start().await;
        mount_form(
            &server,
            "o",
            "e",
            json!({"14": {"text": "Old title"}, "15": {"choices": ["2"]}}),
            "Edited title",
        )
        .await;

        let plan = plan(&server, &[input("short", &["x"])]).await.unwrap();

        assert_eq!(
            plan.overwrites,
            [JiraFormFieldWrite {
                jira_field: "summary".to_string(),
                question: "Summary".to_string(),
                from: Some("Edited title".to_string()),
                to: Some("Old title".to_string()),
                named: false,
                unread: false,
            }]
        );
        assert!(
            plan.warnings[0].contains("customers"),
            "{:?}",
            plan.warnings
        );
        assert!(
            plan.warnings[1].contains("did not name"),
            "{:?}",
            plan.warnings
        );
    }

    /// A form with a short text linked to the summary, a paragraph linked to
    /// the description, a number and an Assets question linked to fields and a
    /// file question linked to the attachments.
    async fn linked_form(answers: Value, fields: Value) -> MockServer {
        let server = MockServer::start().await;
        mount_tenant(&server).await;
        let question = |kind: &str, label: &str, field: &str| json!({"type": kind, "label": label, "jiraField": field});
        mount_get(
            &server,
            &form_path(""),
            json!({"id": FORM, "design": {"settings": {"name": "L"}, "questions": {
                "1": question("ts", "Title", "summary"),
                "2": question("rt", "Story", "description"),
                "3": question("no", "Points", "customfield_1"),
                "4": question("at", "Files", "attachment"),
                "5": {"type": "ts", "label": "Plain"},
                "6": question("ob", "Asset", "customfield_2"),
            }}, "state": {"status": "o", "visibility": "i", "answers": answers}}),
        )
        .await;
        mount_get(
            &server,
            &form_path("/externaldata"),
            json!({ "fields": fields }),
        )
        .await;
        server
    }

    fn doc(text: &str) -> Value {
        json!({"type": "doc", "version": 1, "content": [{"type": "paragraph",
            "content": [{"type": "text", "text": text}]}]})
    }

    fn holds(answer: Value) -> Value {
        json!({ "answer": answer })
    }

    /// The fields a save of `inputs` would need to be allowed to overwrite.
    async fn gated(
        answers: Value,
        fields: Value,
        inputs: &[JiraFormAnswerInput],
    ) -> (Vec<String>, JiraFormAnswerPlan) {
        let server = linked_form(answers, fields).await;
        let plan = plan(&server, inputs).await.unwrap();
        let gated = plan
            .overwrites
            .iter()
            .map(|o| o.jira_field.clone())
            .collect();
        (gated, plan)
    }

    #[tokio::test]
    async fn clearing_a_field_that_holds_something_has_to_be_allowed() {
        let empty = json!({"type": "doc", "version": 1, "content": []});
        let fields = json!({"1": holds(json!({"text": "Real"})),
            "2": holds(json!({ "adf": empty })), "3": holds(json!({}))});
        let (gate, plan) = gated(json!({}), fields, &[input("Title", &[])]).await;
        assert_eq!(gate, ["summary"]);
        assert_eq!(plan.changes[0].from, None);
        assert_eq!(plan.changes[0].jira_field_value.as_deref(), Some("Real"));
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("empties Jira field summary") && w.contains("holds Real")),
            "{:?}",
            plan.warnings
        );

        // Nothing to lose.
        let fields = json!({"1": holds(json!({"text": ""})),
            "2": holds(json!({ "adf": empty })), "3": holds(json!({}))});
        let (gate, plan) =
            gated(json!({"2": {"adf": empty}}), fields, &[input("Story", &[])]).await;
        assert!(gate.is_empty(), "{gate:?}");
        assert_eq!(plan.changes[0].jira_field_value.as_deref(), Some(""));
    }

    #[tokio::test]
    async fn an_answer_over_a_field_edited_since_has_to_be_allowed() {
        let answers = json!({"1": {"text": "Old"}, "2": {"adf": doc("old")}});
        let edited = json!({"1": holds(json!({"text": "Edited"})),
            "2": holds(json!({"adf": doc("edited")})), "3": holds(json!({}))});
        // Sending the stored answer again reverts the edit.
        for inputs in [
            [input("Title", &["Old"]), input("Story", &["old"])],
            [input("Title", &["New"]), input("Story", &["new"])],
        ] {
            let (gate, plan) = gated(answers.clone(), edited.clone(), &inputs).await;
            assert_eq!(gate, ["summary", "description"]);
            assert!(plan.overwrites.iter().all(|o| o.named));
            assert!(
                plan.warnings[1].contains("edited since the form was answered: Edited"),
                "{:?}",
                plan.warnings
            );
        }
        // What the field already holds replaces nothing.
        let (gate, _) = gated(
            answers.clone(),
            edited,
            &[input("Title", &["Edited"]), input("Story", &["edited"])],
        )
        .await;
        assert!(gate.is_empty(), "{gate:?}");

        // A field not edited since is changed without asking.
        let unedited = json!({"1": holds(json!({"text": "Old"})),
            "2": holds(json!({"adf": doc("old")})), "3": holds(json!({}))});
        let (gate, plan) = gated(answers, unedited, &[input("Title", &["New"])]).await;
        assert!(gate.is_empty(), "{gate:?}");
        assert_eq!(plan.changes[0].jira_field_value.as_deref(), Some("Old"));
    }

    #[tokio::test]
    async fn a_first_answer_says_what_it_replaces() {
        let fields = json!({"1": holds(json!({"text": "Written elsewhere"})),
            "2": holds(json!({})), "3": holds(json!({}))});
        let (gate, plan) = gated(json!({}), fields, &[input("Title", &["First"])]).await;
        assert!(gate.is_empty(), "{gate:?}");
        assert_eq!(
            plan.changes[0].jira_field_value.as_deref(),
            Some("Written elsewhere")
        );
    }

    #[tokio::test]
    async fn an_empty_answer_the_form_holds_is_written_back_over_a_filled_field() {
        let empty = json!({"type": "doc", "version": 1, "content": []});
        let fields = json!({"1": holds(json!({"text": "Kept"})),
            "2": holds(json!({"adf": doc("filled since")})), "3": holds(json!({}))});
        // Jira stores this for a paragraph whose field was empty at submit,
        // and writes it back on the next save.
        let (gate, plan) = gated(
            json!({"2": {"adf": empty}}),
            fields.clone(),
            &[input("Plain", &["x"])],
        )
        .await;
        assert_eq!(gate, ["description"]);
        assert_eq!(plan.overwrites[0].to, None);
        assert_eq!(plan.overwrites[0].from.as_deref(), Some("filled since"));
        // A question never answered has nothing to write back.
        let (gate, _) = gated(json!({}), fields, &[input("Plain", &["x"])]).await;
        assert!(gate.is_empty(), "{gate:?}");
    }

    #[tokio::test]
    async fn only_a_number_is_the_same_however_it_is_written() {
        let answers = json!({"1": {"text": "1.10"}, "3": {"text": "1000"}});
        let fields = json!({"1": holds(json!({"text": "1.1"})), "2": holds(json!({})),
            "3": holds(json!({"text": "1e3"}))});
        let (gate, _) = gated(answers, fields, &[input("Plain", &["x"])]).await;
        assert_eq!(gate, ["summary"]);
    }

    /// jiraiya cannot answer an Assets question, but a save writes the answer
    /// the form holds to its field like any other.
    #[tokio::test]
    async fn a_stored_assets_answer_is_not_written_back_unasked() {
        let stored = json!({"6": {"choices": ["a"]}});
        let asset = |id: &str| holds(json!({"choices": [{"id": id, "name": id}]}));
        for (field, gate, unread) in [
            (Some(asset("a")), false, false),
            (Some(asset("b")), true, false),
            // Empty, in a shape jiraiya does not read, or not reported.
            (Some(holds(json!({}))), true, true),
            (Some(holds(json!({"choices": []}))), true, true),
            (Some(holds(json!({"objects": ["b"]}))), true, true),
            (None, true, true),
        ] {
            let mut fields = json!({"1": holds(json!({})), "2": holds(json!({})),
                "3": holds(json!({}))});
            if let Some(field) = field.clone() {
                fields["6"] = field;
            }
            let (gated_fields, plan) =
                gated(stored.clone(), fields.clone(), &[input("Plain", &["x"])]).await;
            assert_eq!(!gated_fields.is_empty(), gate, "{field:?}");
            assert_eq!(
                plan.overwrites.iter().any(|o| o.unread),
                unread,
                "{field:?}"
            );
            // Never answered, so there is nothing to write back.
            let (gated_fields, _) = gated(json!({}), fields, &[input("Plain", &["x"])]).await;
            assert!(gated_fields.is_empty(), "{field:?}");
        }
    }

    #[tokio::test]
    async fn a_field_jira_does_not_report_is_not_overwritten_unasked() {
        // No answer for the summary, and no entry for the description.
        let fields = json!({"1": {"jiraField": {"id": "summary"}}, "3": holds(json!({}))});
        let answers = json!({"1": {"text": "Old"}, "4": {"files": [{"name": "a"}]}});
        let (gate, plan) = gated(answers.clone(), fields.clone(), &[input("Story", &["x"])]).await;
        assert_eq!(gate, ["summary", "description"]);
        assert!(plan.overwrites.iter().all(|o| o.unread && o.from.is_none()));
        assert!(plan.changes[0].jira_field_unread);
        assert_eq!(plan.changes[0].jira_field_value, None);
        assert!(
            plan.warnings[1..]
                .iter()
                .all(|w| w.contains("could not read")),
            "{:?}",
            plan.warnings
        );

        let server = linked_form(answers, fields).await;
        let form = client(&server).get_issue_form(ISSUE, FORM).await.unwrap();
        let unread: Vec<&str> = form
            .questions
            .iter()
            .filter(|q| q.jira_field_unread)
            .map(|q| q.id.as_str())
            .collect();
        assert_eq!(unread, ["1", "2", "6"]);
        let submit = transition(&server, JiraFormAction::Submit).await;
        assert!(
            submit.warnings.join("\n").contains("could not read"),
            "{:?}",
            submit.warnings
        );
    }

    #[tokio::test]
    async fn a_warning_quotes_only_the_start_of_a_long_value() {
        let long = "é".repeat(5000);
        let fields = json!({"1": holds(json!({ "text": long })), "2": holds(json!({})),
            "3": holds(json!({}))});
        let (_, plan) = gated(json!({}), fields, &[input("Title", &[])]).await;
        assert!(plan.warnings[1].len() < 600, "{}", plan.warnings[1].len());
        assert!(plan.warnings[1].ends_with("..."), "{}", plan.warnings[1]);
        assert_eq!(
            plan.changes[0].jira_field_value.as_deref(),
            Some(long.as_str())
        );
    }

    #[tokio::test]
    async fn a_save_puts_the_answers_and_says_when_a_refusal_may_have_stored_them() {
        let server = open_form(json!({})).await;
        Mock::given(method("PUT"))
            .and(path(form_path("")))
            .respond_with(ResponseTemplate::new(200).set_body_json(form_body("o", "i", json!({}))))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(form_path("")))
            .respond_with(ResponseTemplate::new(400).set_body_string("INVALID_ANSWER"))
            .mount(&server)
            .await;
        let client = client(&server);
        let linked = client
            .plan_form_answers(ISSUE, FORM, &[input("summary", &["x"])])
            .await
            .unwrap();
        let plain = client
            .plan_form_answers(ISSUE, FORM, &[input("short", &["x"])])
            .await
            .unwrap();

        assert_eq!(
            client.save_form_answers(&linked).await.unwrap(),
            JiraFormStatus::Open
        );
        let refused = format!("{:#}", client.save_form_answers(&linked).await.unwrap_err());
        assert!(refused.contains("can keep answers"), "{refused}");
        assert!(refused.contains("INVALID_ANSWER"), "{refused}");
        let refused = format!("{:#}", client.save_form_answers(&plain).await.unwrap_err());
        assert!(!refused.contains("can keep answers"), "{refused}");

        let (at, body) = &writes(&server).await[0];
        assert_eq!(at, &form_path(""));
        assert_eq!(
            serde_json::from_str::<Value>(body).unwrap(),
            json!({"answers": {"14": {"text": "x"}}})
        );
    }

    /// Answers the `PUT` of `at` with `status` and `body`, or drops the
    /// connection for no status.
    async fn answer_put(server: &MockServer, at: &str, status: Option<u16>, body: &str) {
        let mock = Mock::given(method("PUT")).and(path(at));
        match status {
            Some(status) => mock.respond_with(ResponseTemplate::new(status).set_body_string(body)),
            None => mock.respond_with_err(|_: &wiremock::Request| {
                std::io::Error::from(std::io::ErrorKind::ConnectionReset)
            }),
        }
        .expect(1)
        .mount(server)
        .await;
    }

    #[tokio::test]
    async fn a_save_whose_outcome_is_not_known_is_not_called_refused() {
        for (status, said) in [
            (None, "may have been saved"),
            (Some(500), "may have been saved"),
            (Some(502), "may have been saved"),
            (Some(504), "may have been saved"),
            (Some(200), "were saved"),
        ] {
            let server = open_form(json!({})).await;
            answer_put(&server, &form_path(""), status, "<html>").await;
            let client = client(&server);
            let plan = client
                .plan_form_answers(ISSUE, FORM, &[input("summary", &["x"])])
                .await
                .unwrap();
            let error = format!("{:#}", client.save_form_answers(&plan).await.unwrap_err());
            for part in [said, "jiraiya jira form get", "linked Jira fields"] {
                assert!(error.contains(part), "{status:?} {part}: {error}");
            }
            assert!(!error.contains("refused"), "{status:?}: {error}");
        }
    }

    #[tokio::test]
    async fn a_submit_or_reopen_whose_outcome_is_not_known_says_so() {
        for (action, from, may, did) in [
            (
                JiraFormAction::Submit,
                "o",
                "may have been submitted (and so locked and given a PDF on the issue)",
                "was submitted",
            ),
            (
                JiraFormAction::Reopen,
                "s",
                "may have been reopened",
                "was reopened",
            ),
        ] {
            for (status, said) in [
                (None, may),
                (Some(500), may),
                (Some(502), may),
                (Some(504), may),
                (Some(200), did),
            ] {
                let server = MockServer::start().await;
                mount_tenant(&server).await;
                let mut form = form_body(from, "i", json!({}));
                form["design"]["settings"]["submit"] = json!({"lock": true, "pdf": true});
                mount_get(&server, &form_path(""), form).await;
                mount_get(&server, &form_path("/externaldata"), external_body("T")).await;
                let at = form_path(&format!("/action/{}", action.name()));
                answer_put(&server, &at, status, "<html>").await;
                let plan = transition(&server, action).await;
                let error = format!(
                    "{:#}",
                    client(&server).transition_form(&plan).await.unwrap_err()
                );
                assert!(error.contains(said), "{status:?}: {error}");
                assert!(error.contains("jiraiya jira form get"), "{error}");
            }
        }
    }

    #[tokio::test]
    async fn a_refused_reopen_is_not_said_to_be_a_refused_submit() {
        let server = MockServer::start().await;
        mount_form(&server, "s", "i", json!({}), "Title").await;
        answer_put(&server, &form_path("/action/reopen"), Some(422), "no").await;
        let plan = transition(&server, JiraFormAction::Reopen).await;
        let error = format!(
            "{:#}",
            client(&server).transition_form(&plan).await.unwrap_err()
        );
        assert!(error.contains("refused to reopen"), "{error}");
        assert!(!error.contains("submitted"), "{error}");
    }

    async fn transition(server: &MockServer, action: JiraFormAction) -> JiraFormTransition {
        client(server)
            .plan_form_transition(ISSUE, FORM, action)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_submit_says_what_it_would_do() {
        let server = MockServer::start().await;
        mount_tenant(&server).await;
        let mut form = form_body("o", "e", json!({"14": {"text": "Old title"}}));
        form["design"]["settings"]["submit"] = json!({"lock": true, "pdf": true});
        mount_get(&server, &form_path(""), form).await;
        mount_get(&server, &form_path("/externaldata"), external_body("New")).await;

        let plan = transition(&server, JiraFormAction::Submit).await;

        assert!(!plan.unchanged);
        // The summary is answered by its field.
        assert_eq!(plan.unanswered_required, ["1 (short, \"Short text\")"]);
        let warnings = plan.warnings.join("\n");
        for part in [
            "replaces the answer to \"Summary\" (Old title) with what its Jira field summary \
             holds now (New)",
            "Jira will refuse to submit",
            "locks this form",
            "PDF",
            "customers",
        ] {
            assert!(warnings.contains(part), "{part}: {warnings}");
        }
        assert_eq!(
            AtlassianClient::form_transition_path(&plan).unwrap(),
            format!("issue/{ISSUE}/form/{FORM}/action/submit")
        );
    }

    #[tokio::test]
    async fn a_condition_and_an_emptied_field_are_allowed_for_in_a_submit() {
        let server = MockServer::start().await;
        mount_tenant(&server).await;
        let mut form = form_body("o", "i", json!({"14": {"text": "Old"}}));
        form["design"]["conditions"] = json!({"c": {}});
        mount_get(&server, &form_path(""), form).await;
        mount_get(&server, &form_path("/externaldata"), external_body("")).await;

        let plan = transition(&server, JiraFormAction::Submit).await;

        assert_eq!(plan.unanswered_required.len(), 2);
        let warnings = plan.warnings.join("\n");
        assert!(warnings.contains("holds now (nothing)"), "{warnings}");
        assert!(
            warnings.contains("unless a condition hides them"),
            "{warnings}"
        );
    }

    #[tokio::test]
    async fn a_transition_that_would_change_nothing_sends_nothing() {
        for (status, action) in [
            ("s", JiraFormAction::Submit),
            ("l", JiraFormAction::Submit),
            ("o", JiraFormAction::Reopen),
        ] {
            let server = MockServer::start().await;
            mount_form(&server, status, "i", json!({}), "Title").await;
            let plan = transition(&server, action).await;
            assert!(plan.unchanged && plan.warnings.is_empty());
            let after = client(&server).transition_form(&plan).await.unwrap();
            assert_eq!(after, plan.status);
            assert!(writes(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_reopen_puts_and_warns_of_a_lock() {
        let server = MockServer::start().await;
        mount_form(&server, "l", "i", json!({}), "Title").await;
        Mock::given(method("PUT"))
            .and(path(form_path("/action/reopen")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "open"})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(form_path("/action/reopen")))
            .respond_with(ResponseTemplate::new(403).set_body_string("locked"))
            .mount(&server)
            .await;

        let plan = transition(&server, JiraFormAction::Reopen).await;
        assert!(plan.warnings[0].contains("admin"), "{:?}", plan.warnings);
        let client = client(&server);
        assert_eq!(
            client.transition_form(&plan).await.unwrap(),
            JiraFormStatus::Open
        );
        let refused = format!("{:#}", client.transition_form(&plan).await.unwrap_err());
        assert!(refused.contains("403"), "{refused}");
    }

    #[tokio::test]
    async fn a_submit_that_fails_validation_says_so() {
        let server = open_form(json!({})).await;
        Mock::given(method("PUT"))
            .and(path(form_path("/action/submit")))
            .respond_with(ResponseTemplate::new(422).set_body_string("Field is required"))
            .mount(&server)
            .await;
        let plan = transition(&server, JiraFormAction::Submit).await;
        let refused = format!(
            "{:#}",
            client(&server).transition_form(&plan).await.unwrap_err()
        );
        assert!(refused.contains("not submitted"), "{refused}");
        assert!(refused.contains("Field is required"), "{refused}");
    }

    #[test]
    fn a_field_holds_an_answer_however_it_is_written() {
        let answer = |value: Value| serde_json::from_value::<Answer>(value).unwrap();
        let empty_doc = json!({"type": "doc", "version": 1, "content": []});
        let empty_paragraph =
            json!({"type": "doc", "version": 1, "content": [{"type": "paragraph"}]});
        for (a, b) in [
            (
                json!({"choices": ["2", "1"]}),
                json!({"choices": ["1", "2"]}),
            ),
            (
                json!({"choices": ["5"], "text": "mine"}),
                json!({"choices": ["5"]}),
            ),
            (json!({"time": "09:30:00"}), json!({"time": "09:30"})),
            (
                json!({"users": [{"id": "a", "name": "x"}]}),
                json!({"users": [{"id": "a", "name": "y"}]}),
            ),
            (json!({}), json!({"choices": [], "text": ""})),
            (json!({"adf": doc("same")}), json!({"adf": doc("same")})),
            (json!({ "adf": empty_doc }), json!({})),
            (
                json!({ "adf": empty_paragraph }),
                json!({ "adf": empty_doc }),
            ),
        ] {
            assert!(
                answer(a.clone()).same_as(&answer(b.clone()), false),
                "{a} {b}"
            );
        }
        for (a, b) in [
            (json!({"text": "a"}), json!({"text": "b"})),
            (json!({"text": "a"}), json!({})),
            (json!({"choices": ["1"]}), json!({"choices": ["2"]})),
            (json!({"date": "2026-01-01"}), json!({})),
            (json!({"time": "09:30"}), json!({"time": "09:31"})),
            (json!({"time": "09:30"}), json!({})),
            (json!({"adf": doc("a")}), json!({"adf": doc("b")})),
            (json!({"adf": doc("a")}), json!({})),
            (
                json!({"users": [{"id": "a"}]}),
                json!({"users": [{"id": "b"}]}),
            ),
        ] {
            assert!(
                !answer(a.clone()).same_as(&answer(b.clone()), false),
                "{a} {b}"
            );
        }
        for (a, b) in [("42.50", "42.5"), ("7", "007"), ("1000", "1e3")] {
            let (a, b) = (answer(json!({ "text": a })), answer(json!({ "text": b })));
            assert!(a.same_as(&b, true), "{a:?} {b:?}");
            assert!(!a.same_as(&b, false), "{a:?} {b:?}");
        }
        assert_eq!(adf_text(&json!({"nonsense": 1})), r#"{"nonsense":1}"#);
        assert_eq!(clock("10:00:30"), "10:00:30");
    }
}
