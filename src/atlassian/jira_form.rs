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
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::request_url::path_segment;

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
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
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
    /// Whether it says nothing.
    fn is_empty(&self) -> bool {
        self.text.as_deref().unwrap_or_default().is_empty()
            && self.choices.as_ref().is_none_or(Vec::is_empty)
            && self.users.as_ref().is_none_or(Vec::is_empty)
            && self.date.is_none()
            && self.time.is_none()
            && self.adf.is_none()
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
        if let Some(adf) = &self.adf {
            parts.push(adf_text(adf));
        }
        if let Some(files) = self.files.as_deref().filter(|files| !files.is_empty()) {
            let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
            parts.push(names.join(", "));
        }
        Some(parts.join(" ")).filter(|shown| !shown.is_empty())
    }

    /// Whether writing this answer to a field that holds `field` would leave
    /// the field as it is.
    fn same_as(&self, field: &Self) -> bool {
        fn sorted<'a>(items: impl Iterator<Item = &'a String>) -> BTreeSet<&'a str> {
            items.map(String::as_str).collect()
        }
        fn text(answer: &Answer) -> &str {
            answer.text.as_deref().unwrap_or_default()
        }
        let same_text = text(self) == text(field)
            || matches!(
                (text(self).parse::<f64>(), text(field).parse::<f64>()),
                (Ok(a), Ok(b)) if a.to_bits() == b.to_bits()
            )
            // A choice's "other" text is not part of the field.
            || self.choices.as_ref().is_some_and(|c| !c.is_empty());
        same_text
            && sorted(self.choices.iter().flatten()) == sorted(field.choices.iter().flatten())
            && sorted(self.users.iter().flatten().map(|u| &u.id))
                == sorted(field.users.iter().flatten().map(|u| &u.id))
            && self.date == field.date
            && self.time.as_deref().map(clock) == field.time.as_deref().map(clock)
            && self.adf.as_ref().map(adf_text) == field.adf.as_ref().map(adf_text)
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

    /// The value the Jira field linked to question `id` holds.
    fn field_value(&self, id: &str) -> Option<Answer> {
        self.raw.design.questions.get(id)?.jira_field.as_ref()?;
        let field = self.external.fields.get(id)?;
        field.answer.as_ref().map(ExternalAnswer::answer)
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
                let jira_field_value = self
                    .field_value(&id)
                    .filter(|field| {
                        !answer
                            .map_or_else(Answer::default, Clone::clone)
                            .same_as(field)
                    })
                    .map(|field| field.display(&question).unwrap_or_default());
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
}

/// A Jira field a save writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraFormFieldWrite {
    /// The field.
    pub jira_field: String,
    /// The linked question.
    pub question: String,
    /// What the field holds now.
    pub from: Option<String>,
    /// What it will hold, `None` for nothing.
    pub to: Option<String>,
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
    /// The answers it changes.
    pub changes: Vec<JiraFormChange>,
    /// Fields it overwrites although their questions were not named: the
    /// form holds an answer that is no longer the field's value.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reverts: Vec<JiraFormFieldWrite>,
    /// The request body.
    pub body: Value,
    /// What to know before sending it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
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
    /// Required questions the form holds no answer for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unanswered_required: Vec<String>,
    /// What to know before sending it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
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
        let mut reverts = Vec::new();
        for id in form.raw.question_ids() {
            let question = form.question(&id);
            let current = form.raw.state.answers.get(&id);
            if let Some(answer) = new.get(&id) {
                changes.push(JiraFormChange {
                    question: question.label.clone(),
                    from: current.and_then(|a| a.display(&question)),
                    to: answer.display(&question),
                    jira_field: question.jira_field.clone(),
                    id,
                });
            } else if let (Some(answer), Some(field), Some(jira_field)) = (
                current.filter(|a| !a.is_empty()),
                form.field_value(&id),
                question.jira_field.as_ref(),
            ) {
                if !answer.same_as(&field) {
                    reverts.push(JiraFormFieldWrite {
                        jira_field: jira_field.clone(),
                        question: question.label.clone(),
                        from: field.display(&question),
                        to: answer.display(&question),
                    });
                }
            }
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
        for revert in &reverts {
            warnings.push(format!(
                "Saving overwrites Jira field {}, edited since the form was answered: {} becomes \
                 {} (question {:?}, which you did not name)",
                revert.jira_field,
                revert.from.as_deref().unwrap_or("(empty)"),
                revert.to.as_deref().unwrap_or("(empty)"),
                revert.question,
            ));
        }

        Ok(JiraFormAnswerPlan {
            issue: key.to_string(),
            form_id: form.raw.id.clone(),
            form_name: form.raw.design.settings.name.clone(),
            visibility: form.raw.state.visibility,
            changes,
            reverts,
            body: serde_json::json!({ "answers": new }),
            warnings,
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
        if values.is_empty() && other.is_none() {
            return Ok(Answer::default());
        }
        let choice_kind = matches!(kind, "cc" | "cd" | "cl" | "cm" | "cs");
        if other.is_some() && !choice_kind {
            bail!("A question of type {} takes no other text", type_name(kind));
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
                answer.choices = Some(chosen(
                    question,
                    form.takes_any_value(id),
                    values,
                    other,
                    warnings,
                )?);
                answer.text = other.map(ToString::to_string);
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
    /// When Jira refuses it. Where a linked field refuses, the form may have
    /// kept the answers all the same, which the error says.
    pub async fn save_form_answers(&self, plan: &JiraFormAnswerPlan) -> Result<JiraFormStatus> {
        let url = self.forms_url(&Self::form_answers_path(plan)?).await?;
        let response = self.put_json(&url, &plan.body).await?;
        let writes_fields =
            !plan.reverts.is_empty() || plan.changes.iter().any(|c| c.jira_field.is_some());
        let response = Self::ensure_success(response).await.map_err(|error| {
            if writes_fields {
                error.context(format!(
                    "Jira refused the save, but a form can keep answers whose Jira field refused \
                     them: check with `jiraiya jira form get {} {}` (MCP `jira_form_get`)",
                    plan.issue, plan.form_id
                ))
            } else {
                error
            }
        })?;
        let raw: RawForm = Self::parse_json(response, "Failed to parse the saved form").await?;
        Ok(raw.state.status)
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
        if !unchanged {
            match action {
                JiraFormAction::Submit => {
                    for id in form.raw.question_ids() {
                        let question = form.question(&id);
                        let answer = form.raw.state.answers.get(&id).filter(|a| !a.is_empty());
                        // Submitting takes the field's value as the answer of
                        // a linked question.
                        let field = form.field_value(&id);
                        let after = field.as_ref().or(answer).filter(|a| !a.is_empty());
                        if question.validation.rq && after.is_none() {
                            unanswered_required.push(describe_question(&id, &question));
                        }
                        if let (Some(answer), Some(field)) = (answer, field.as_ref()) {
                            if !answer.same_as(field) {
                                warnings.push(format!(
                                    "Submitting replaces the answer to {:?} ({}) with what its \
                                     Jira field {} holds now ({})",
                                    question.label,
                                    answer.display(&question).unwrap_or_default(),
                                    question.jira_field.as_deref().unwrap_or_default(),
                                    field
                                        .display(&question)
                                        .unwrap_or_else(|| "nothing".to_string()),
                                ));
                            }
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
            unanswered_required,
            warnings,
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
    /// When Jira refuses it: an answer that fails the form's validation, or a
    /// locked form reopened without the permission to.
    pub async fn transition_form(&self, transition: &JiraFormTransition) -> Result<JiraFormStatus> {
        if transition.unchanged {
            return Ok(transition.status);
        }
        let url = self
            .forms_url(&Self::form_transition_path(transition)?)
            .await?;
        let response = self.put_empty(&url).await?;
        let response = Self::ensure_success(response).await.map_err(|error| {
            let refused = matches!(
                error.downcast_ref::<AtlassianError>(),
                Some(AtlassianError::ApiRequestFailed { status: 422, .. })
            );
            if refused {
                error.context(format!(
                    "The form was not submitted: an answer fails its validation. `jiraiya jira \
                     form get {} {}` lists the questions by ID",
                    transition.issue, transition.form_id
                ))
            } else {
                error
            }
        })?;
        let answer: StatusResponse =
            Self::parse_json(response, "Failed to parse the form's status").await?;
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
        assert!(plan.reverts.is_empty());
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
            plan.reverts,
            [JiraFormFieldWrite {
                jira_field: "summary".to_string(),
                question: "Summary".to_string(),
                from: Some("Edited title".to_string()),
                to: Some("Old title".to_string()),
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
        // Naming the question makes it a change, not a surprise.
        let named = client(&server)
            .plan_form_answers(ISSUE, FORM, &[input("summary", &["x"])])
            .await
            .unwrap();
        assert!(named.reverts.is_empty());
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
        for (a, b) in [
            (json!({"text": "42.50"}), json!({"text": "42.5"})),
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
        ] {
            assert!(answer(a.clone()).same_as(&answer(b.clone())), "{a} {b}");
        }
        for (a, b) in [
            (json!({"text": "a"}), json!({"text": "b"})),
            (json!({"text": "a"}), json!({})),
            (json!({"choices": ["1"]}), json!({"choices": ["2"]})),
            (json!({"date": "2026-01-01"}), json!({})),
            (
                json!({"users": [{"id": "a"}]}),
                json!({"users": [{"id": "b"}]}),
            ),
        ] {
            assert!(!answer(a.clone()).same_as(&answer(b.clone())), "{a} {b}");
        }
        assert_eq!(adf_text(&json!({"nonsense": 1})), r#"{"nonsense":1}"#);
        assert_eq!(clock("10:00:30"), "10:00:30");
    }
}
