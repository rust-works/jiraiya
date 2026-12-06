//! Atlassian integration: JIRA and Confluence API clients, ADF/JFM conversion.
//!
//! Provides bidirectional conversion between markdown with YAML frontmatter
//! and Atlassian Document Format (ADF), plus Atlassian Cloud REST API clients
//! for JIRA and Confluence.

pub(crate) mod account_id;
pub mod adf;
pub mod adf_attr_schema;
pub mod adf_compare;
pub mod adf_hints;
pub mod adf_mark_schema;
pub mod adf_patch;
pub mod adf_schema;
pub mod adf_validated;
pub mod api;
pub mod attrs;
pub mod auth;
pub(crate) mod blog_date;
pub mod client;
pub mod comment_body;
pub mod confluence_api;
pub mod confluence_deployment;
#[cfg(any(test, feature = "live-probe"))]
pub mod confluence_link_probe;
#[cfg(any(test, feature = "live-probe"))]
pub mod confluence_link_tables;
pub mod confluence_links;
pub mod confluence_media;
pub mod confluence_push;
pub mod confluence_rendered;
pub mod confluence_task;
pub mod confluence_template;
pub mod confluence_types;
pub mod confluence_write;
pub mod content_patch;
pub mod convert;
pub mod create;
pub mod custom_fields;
pub mod delete_target;
pub mod diff;
pub mod diff_format;
pub mod directive;
pub mod document;
pub mod editor_draft;
pub mod error;
pub(crate) mod fence;
pub mod inline_comment;
pub mod instance_url;
pub mod interrupt;
pub mod jira_api;
pub mod jira_assign;
pub mod jira_bulk;
pub mod jira_bulk_edit;
pub mod jira_bulk_move;
pub mod jira_bulk_read;
pub mod jira_clone;
pub(crate) mod jira_comment_audience;
pub mod jira_component;
pub mod jira_create_check;
pub mod jira_dashboard;
pub mod jira_deployment;
pub mod jira_filter;
pub mod jira_filter_share;
pub mod jira_group_role;
pub mod jira_hierarchy;
pub mod jira_label;
pub mod jira_marks;
pub mod jira_move_subtasks;
pub(crate) mod jira_named_ids;
pub mod jira_notify;
pub mod jira_property;
pub mod jira_types;
pub mod jira_write;
pub mod jql_check;
pub mod jql_reference;
pub mod oauth;
pub mod pasted_url;
pub(crate) mod query_literal;
pub mod recheck;
pub(crate) mod rendered_html;
pub(crate) mod request_url;
pub mod search;
pub mod section_view;
pub mod transition_fields;
pub(crate) mod unconfirmed_create;
pub mod warnings;
pub(crate) mod worklog_started;
