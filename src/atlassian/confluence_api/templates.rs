//! Confluence page templates: listing and reading them, and creating a page
//! from one.
//!
//! Confluence REST API v2 has no template API, so these use v1:
//! `GET /wiki/rest/api/template/page` (content templates),
//! `GET /wiki/rest/api/template/blueprint` (blueprint templates) and
//! `GET /wiki/rest/api/template/{id}`. A page is created from a template's
//! body as ADF, through [`ConfluenceApi::create_content`], and then given the
//! template's labels. See [`crate::atlassian::confluence_template`].
//!
//! Server and Data Center serve templates at another, experimental endpoint
//! and only in storage format, so under a personal access token each of these
//! is refused before anything is sent.

use std::collections::BTreeMap;

use anyhow::{Context, Result};

use super::server_dc::next_cursor;
use super::{check_labels_can_be_added, label_names, page_limit, ConfluenceApi, Gap};
use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_links::{check_body, LinkWrite};
use crate::atlassian::confluence_template::{
    fill_variables, render_template, ConfluenceTemplate, ConfluenceTemplatePage, TemplateBody,
    TemplateEntry, TemplateFormat, TemplateKind,
};
use crate::atlassian::confluence_types::{
    ConfluenceContentType, ConfluenceListing, NewContentOptions, PageStatus,
};
use crate::atlassian::interrupt;
use crate::atlassian::request_url::{path_segment, query_value};
use crate::atlassian::warnings;

/// A page about to be created from a template: the template, and its body
/// with its variables filled. Made by [`ConfluenceApi::template_page`].
#[derive(Debug)]
pub struct TemplatePage {
    /// The template.
    pub template: ConfluenceTemplate,
    /// The body of the page.
    pub adf: ValidatedAdfDocument,
    /// The variables given no value, which show as their names in braces.
    pub unfilled: Vec<String>,
    /// The template's global labels, which the page is given, checked as a
    /// label add checks them.
    pub labels: Vec<String>,
}

/// The offset a template listing's cursor names.
fn template_cursor_offset(cursor: Option<&str>) -> Result<u64> {
    let Some(cursor) = cursor.filter(|cursor| !cursor.trim().is_empty()) else {
        return Ok(0);
    };
    cursor.trim().parse::<u64>().map_err(|_| {
        anyhow::anyhow!(
            "Invalid cursor {cursor:?}: a template listing's cursor is the offset (a number) \
             that the previous listing returned"
        )
    })
}

/// The warning for a template label that is not global, which a page
/// created from the template is not given.
pub(crate) fn personal_label_warning(label: &str) -> String {
    format!("template label \"{label}\" is not a global label, so the page is not given it")
}

/// The warning for a template variable given no value.
pub(crate) fn unfilled_warning(name: &str) -> String {
    format!(
        "template variable \"{name}\" was given no value, so the page shows {{{name}}} in its \
         place"
    )
}

impl ConfluenceApi {
    /// Lists one page of `kind` templates: the global ones, or those of
    /// space `space_key`. `cursor` is the offset a previous page returned;
    /// `limit` is the most to return, `0` for every one.
    ///
    /// `GET /wiki/rest/api/template/page` or `.../template/blueprint`, with
    /// `spaceKey` for a space's.
    pub async fn list_templates(
        &self,
        kind: TemplateKind,
        space_key: Option<&str>,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<ConfluenceTemplatePage> {
        self.require_cloud("Listing Confluence templates", Gap::ResponseShape)?;
        let start = template_cursor_offset(cursor)?;
        let mut url = self.client.confluence_rest_url(&format!(
            "{}?limit={}",
            kind.listing_path(),
            page_limit(limit)
        ));
        if let Some(space_key) = space_key {
            let space_key = space_key.trim();
            if space_key.is_empty() {
                anyhow::bail!("Space key must not be empty");
            }
            url.push_str("&spaceKey=");
            url.push_str(&query_value(space_key));
        }
        if start > 0 {
            url.push_str(&format!("&start={start}"));
        }

        if limit == 0 {
            let entries: Vec<TemplateEntry> = self.drain_listing(url, kind.noun()).await?;
            return Ok(ConfluenceTemplatePage {
                results: entries.into_iter().map(Into::into).collect(),
                next_cursor: None,
            });
        }
        let response = self
            .client
            .get_json(&url)
            .await
            .with_context(|| format!("Failed to fetch {}", kind.noun()))?;
        let listing: ConfluenceListing<TemplateEntry> = AtlassianClient::ensure_success(response)
            .await?
            .json()
            .await
            .with_context(|| format!("Failed to parse the {} response", kind.noun()))?;
        let next = listing.links.and_then(|links| links.next);
        let next_cursor = next_cursor(next.as_deref(), start, listing.results.len());
        Ok(ConfluenceTemplatePage {
            results: listing.results.into_iter().map(Into::into).collect(),
            next_cursor,
        })
    }

    /// Reads template `id` with its body in `representation`.
    ///
    /// `GET /wiki/rest/api/template/{id}?expand=body.{representation}`.
    pub async fn get_template(
        &self,
        id: &str,
        representation: TemplateBody,
    ) -> Result<(ConfluenceTemplate, String)> {
        let gap = match representation {
            TemplateBody::Adf => Gap::RichText,
            TemplateBody::Storage => Gap::ResponseShape,
        };
        self.require_cloud("Reading a Confluence template", gap)?;
        let url = self.client.confluence_rest_url(&format!(
            "template/{}?expand=body.{}",
            path_segment("template ID", id)?,
            representation.as_str()
        ));
        let response = self
            .client
            .get_json(&url)
            .await
            .context("Failed to fetch the Confluence template")?;
        let response = AtlassianClient::ensure_success(response)
            .await
            .with_context(|| format!("Failed to read Confluence template {id}"))?;
        let mut entry: TemplateEntry =
            AtlassianClient::parse_json(response, "Failed to parse the Confluence template")
                .await?;
        let body = entry
            .body
            .take()
            .and_then(|body| body.value(representation))
            .with_context(|| {
                format!(
                    "Confluence returned template {id} without its body in {}",
                    representation.as_str()
                )
            })?;
        Ok((entry.into(), body))
    }

    /// Reads template `id` and renders its body in `format` (see
    /// [`render_template`]).
    pub async fn read_template(&self, id: &str, format: TemplateFormat) -> Result<String> {
        let (_, body) = self.get_template(id, format.representation()).await?;
        render_template(format, &body)
    }

    /// Reads template `id` and fills its variables with `values`, ready for
    /// [`Self::create_from_template`]. Each variable given no value is
    /// reported through [`warnings::report`].
    ///
    /// Its global labels are checked as a label add checks them, so that a
    /// label Confluence would refuse or split stops the create before the
    /// page is made. Each other label (such as a personal `my` label) is left
    /// off the page, with a warning.
    ///
    /// # Errors
    ///
    /// Fails when `values` names a variable the template does not have, when
    /// its body is not valid ADF or holds a link a create would store wrongly,
    /// and when a global label cannot be added.
    pub async fn template_page(
        &self,
        id: &str,
        values: &BTreeMap<String, String>,
    ) -> Result<TemplatePage> {
        self.require_cloud("Creating a page from a Confluence template", Gap::RichText)?;
        let (template, body) = self.get_template(id, TemplateBody::Adf).await?;
        let doc = AdfDocument::from_json_str(&body)
            .with_context(|| format!("Failed to parse the body of template {id}"))?;
        let filled = fill_variables(doc, values)?;
        let adf = ValidatedAdfDocument::try_new(filled.doc)
            .with_context(|| format!("The body of template {id} is not valid ADF"))?;
        check_body(&adf, LinkWrite::Create)?;
        let (global, other): (Vec<String>, Vec<String>) = template
            .labels
            .iter()
            .cloned()
            .partition(|label| !label.contains(':'));
        let labels = label_names(&global)
            .and_then(|names| check_labels_can_be_added(&names).map(|()| names))
            .with_context(|| format!("The labels of template {id} cannot be given to a page"))?;
        for label in &other {
            warnings::report(personal_label_warning(label));
        }
        for name in &filled.unfilled {
            warnings::report(unfilled_warning(name));
        }
        Ok(TemplatePage {
            template,
            adf,
            unfilled: filled.unfilled,
            labels,
        })
    }

    /// Creates a published page in space `space_key` titled `title` (under
    /// `parent_id`, when given) with `page`'s body, then adds the template's
    /// labels to it. Returns the new page's ID. A cancel does not stop the
    /// labels, which would leave the new page without them.
    /// [`Self::create_from_template_with`] creates a private page, a page at
    /// the root level of its space, or a live doc.
    ///
    /// # Errors
    ///
    /// When the labels cannot be added, the error names the page, which was
    /// created.
    pub async fn create_from_template(
        &self,
        page: &TemplatePage,
        space_key: &str,
        title: &str,
        parent_id: Option<&str>,
    ) -> Result<String> {
        self.create_from_template_with(
            page,
            space_key,
            title,
            parent_id,
            NewContentOptions::default(),
        )
        .await
    }

    /// [`Self::create_from_template`] for a page created with `options`.
    ///
    /// # Errors
    ///
    /// As [`Self::create_from_template`].
    pub async fn create_from_template_with(
        &self,
        page: &TemplatePage,
        space_key: &str,
        title: &str,
        parent_id: Option<&str>,
        options: NewContentOptions,
    ) -> Result<String> {
        let id = self
            .create_content_with(
                ConfluenceContentType::Page,
                space_key,
                title,
                &page.adf,
                parent_id,
                PageStatus::Current,
                options,
            )
            .await?;
        if !page.labels.is_empty() {
            let labelled = interrupt::run_to_end(self.add_labels(&id, &page.labels)).await;
            labelled.with_context(|| {
                format!(
                    "Created page {id} from template {}, but failed to add the template's \
                         labels to it",
                    page.template.id
                )
            })?;
        }
        Ok(id)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{body_json, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::AtlassianAuth;
    use crate::atlassian::confluence_deployment::ConfluenceServerDcUnsupported;
    use crate::atlassian::confluence_template::{TEMPLATE_EXTENSION_TYPE, VARIABLE_EXTENSION_KEY};
    use crate::atlassian::interrupt::test_support::cancelled;

    fn cloud(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(
            AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap(),
        )
    }

    fn pat(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(
            AtlassianClient::with_auth(
                &server.uri(),
                &AtlassianAuth::Bearer {
                    token: "pat".into(),
                },
            )
            .unwrap(),
        )
    }

    fn entry(id: &str, space: Option<&str>) -> Value {
        let mut entry = json!({
            "templateId": id,
            "name": format!("Template {id}"),
            "description": "About it",
            "templateType": "page",
            "labels": [{"prefix": "global", "name": "meeting", "id": "1"}]
        });
        if let Some(key) = space {
            entry["space"] = json!({"id": 1, "key": key});
        }
        entry
    }

    fn adf_body(content: &Value) -> String {
        json!({"type": "doc", "version": 1, "content": content}).to_string()
    }

    fn variable(name: &str) -> Value {
        json!({"type": "inlineExtension", "attrs": {
            "extensionType": TEMPLATE_EXTENSION_TYPE,
            "extensionKey": VARIABLE_EXTENSION_KEY,
            "parameters": {"name": name, "type": "text"}
        }})
    }

    async fn mount_template(server: &MockServer, id: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(format!("/wiki/rest/api/template/{id}")))
            .and(query_param("expand", "body.atlas_doc_format"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    fn template_with(content: &Value, labels: Value) -> Value {
        let mut template = entry("77", Some("ENG"));
        template["labels"] = labels;
        template["body"] = json!({"atlas_doc_format": {
            "value": adf_body(content), "representation": "atlas_doc_format"
        }});
        template
    }

    /// Every request the server received, as `METHOD path?query`.
    async fn requests(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                let query = r.url.query().map(|q| format!("?{q}")).unwrap_or_default();
                format!("{} {}{query}", r.method, r.url.path())
            })
            .collect()
    }

    #[tokio::test]
    async fn list_templates_lists_one_page_of_global_content_templates() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/page"))
            .and(query_param("limit", "2"))
            .and(query_param_is_missing("spaceKey"))
            .and(query_param_is_missing("start"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [entry("1", None), entry("2", None)],
                "start": 0, "limit": 2, "size": 2,
                "_links": {"next": "/rest/api/template/page?limit=2&start=2"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let page = cloud(&server)
            .list_templates(TemplateKind::Content, None, None, 2)
            .await
            .unwrap();
        assert_eq!(page.results.len(), 2);
        assert_eq!(page.results[0].id, "1");
        assert_eq!(page.results[0].space_key, None);
        assert_eq!(page.results[0].labels, ["meeting"]);
        assert_eq!(page.next_cursor.as_deref(), Some("2"));
    }

    #[tokio::test]
    async fn list_templates_lists_a_space_s_blueprints_from_a_cursor() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/blueprint"))
            .and(query_param("spaceKey", "A&B"))
            .and(query_param("start", "5"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [entry("u-1", Some("A&B"))],
                "_links": {}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let page = cloud(&server)
            .list_templates(TemplateKind::Blueprint, Some(" A&B "), Some("5"), 25)
            .await
            .unwrap();
        assert_eq!(page.results[0].space_key.as_deref(), Some("A&B"));
        assert_eq!(page.next_cursor, None);
        assert_eq!(
            requests(&server).await,
            ["GET /wiki/rest/api/template/blueprint?limit=25&spaceKey=A%26B&start=5"]
        );
    }

    #[tokio::test]
    async fn list_templates_with_limit_zero_follows_every_page() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/page"))
            .and(query_param_is_missing("start"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [entry("1", Some("ENG"))],
                "_links": {"next": "/rest/api/template/page?spaceKey=ENG&limit=250&start=1"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/page"))
            .and(query_param("start", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [entry("2", Some("ENG"))],
                "_links": {}
            })))
            .mount(&server)
            .await;
        let page = cloud(&server)
            .list_templates(TemplateKind::Content, Some("ENG"), None, 0)
            .await
            .unwrap();
        let ids: Vec<&str> = page.results.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["1", "2"]);
        assert_eq!(page.next_cursor, None);
        assert_eq!(
            requests(&server).await,
            [
                "GET /wiki/rest/api/template/page?limit=250&spaceKey=ENG",
                "GET /wiki/rest/api/template/page?spaceKey=ENG&limit=250&start=1"
            ]
        );
    }

    #[tokio::test]
    async fn list_templates_reads_an_empty_cursor_as_the_start() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/page"))
            .and(query_param_is_missing("start"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .expect(1)
            .mount(&server)
            .await;
        let page = cloud(&server)
            .list_templates(TemplateKind::Content, None, Some(" "), 25)
            .await
            .unwrap();
        assert!(page.results.is_empty());
    }

    #[tokio::test]
    async fn template_page_gives_only_the_global_labels() {
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph", "content": [{"type": "text", "text": "x"}]}]);
        mount_template(
            &server,
            "77",
            template_with(
                &content,
                json!([
                    {"prefix": "global", "name": "meeting"},
                    {"prefix": "my", "name": "todo"},
                    {"prefix": "global", "name": "Meeting"}
                ]),
            ),
        )
        .await;
        let (page, reported) =
            warnings::collect(cloud(&server).template_page("77", &BTreeMap::new())).await;
        let page = page.unwrap();
        assert_eq!(page.template.labels, ["meeting", "my:todo", "Meeting"]);
        assert_eq!(page.labels, ["meeting"]);
        assert_eq!(reported, [personal_label_warning("my:todo")]);
        assert_eq!(
            reported[0],
            "template label \"my:todo\" is not a global label, so the page is not given it"
        );
    }

    #[tokio::test]
    async fn template_page_refuses_a_label_confluence_would_not_add() {
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph", "content": [{"type": "text", "text": "x"}]}]);
        mount_template(
            &server,
            "77",
            template_with(&content, json!([{"prefix": "global", "name": "two words"}])),
        )
        .await;
        let err = cloud(&server)
            .template_page("77", &BTreeMap::new())
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "The labels of template 77 cannot be given to a page"
        );
        assert!(format!("{err:#}").contains("\"two words\""), "{err:#}");
        assert_eq!(requests(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn list_templates_refuses_bad_input_before_sending() {
        let server = MockServer::start().await;
        let api = cloud(&server);
        let err = api
            .list_templates(TemplateKind::Content, None, Some("abc"), 25)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Invalid cursor \"abc\": a template listing's cursor is the offset (a number) that \
             the previous listing returned"
        );
        let err = api
            .list_templates(TemplateKind::Content, Some("  "), None, 25)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Space key must not be empty");
        assert!(requests(&server).await.is_empty());
    }

    #[tokio::test]
    async fn list_templates_reports_a_failed_or_unreadable_listing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/page"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/blueprint"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let api = cloud(&server);
        let err = api
            .list_templates(TemplateKind::Content, None, None, 25)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Failed to parse the Confluence content templates response"
        );
        let err = api
            .list_templates(TemplateKind::Blueprint, None, None, 25)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("500"), "{err:#}");
    }

    #[tokio::test]
    async fn get_template_reads_the_body_asked_for() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param("expand", "body.storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json({
                let mut template = entry("77", Some("ENG"));
                template["body"] =
                    json!({"storage": {"value": "<p>Hi</p>", "representation": "storage"}});
                template
            }))
            .expect(1)
            .mount(&server)
            .await;
        let (template, body) = cloud(&server)
            .get_template("77", TemplateBody::Storage)
            .await
            .unwrap();
        assert_eq!(template.name, "Template 77");
        assert_eq!(template.space_key.as_deref(), Some("ENG"));
        assert_eq!(body, "<p>Hi</p>");
    }

    #[tokio::test]
    async fn get_template_fails_without_the_body_or_the_template() {
        let server = MockServer::start().await;
        mount_template(&server, "77", entry("77", None)).await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/404"))
            .respond_with(ResponseTemplate::new(404).set_body_string("{}"))
            .mount(&server)
            .await;
        let api = cloud(&server);
        let err = api.get_template("77", TemplateBody::Adf).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Confluence returned template 77 without its body in atlas_doc_format"
        );
        let err = api
            .get_template("404", TemplateBody::Adf)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Failed to read Confluence template 404");
        let err = api
            .get_template("a/b", TemplateBody::Adf)
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with("Invalid template ID"), "{err}");
    }

    #[tokio::test]
    async fn template_calls_are_refused_under_a_personal_access_token() {
        let server = MockServer::start().await;
        let api = pat(&server);
        let refused =
            |err: anyhow::Error| *err.downcast_ref::<ConfluenceServerDcUnsupported>().unwrap();
        let err = api
            .list_templates(TemplateKind::Content, None, None, 25)
            .await
            .unwrap_err();
        assert_eq!(refused(err).what, "Listing Confluence templates");
        assert_eq!(
            refused(
                api.list_templates(TemplateKind::Blueprint, None, None, 0)
                    .await
                    .unwrap_err()
            )
            .gap,
            Gap::ResponseShape
        );
        let err = api.get_template("77", TemplateBody::Adf).await.unwrap_err();
        assert_eq!(refused(err).gap, Gap::RichText);
        let err = api
            .get_template("77", TemplateBody::Storage)
            .await
            .unwrap_err();
        assert_eq!(refused(err).what, "Reading a Confluence template");
        let err = api.template_page("77", &BTreeMap::new()).await.unwrap_err();
        assert_eq!(
            refused(err).what,
            "Creating a page from a Confluence template"
        );
        assert!(requests(&server).await.is_empty());
    }

    #[tokio::test]
    async fn template_page_fills_the_body_and_reports_what_is_left() {
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "By "}, variable("who"), variable("when")
        ]}]);
        mount_template(&server, "77", template_with(&content, json!([]))).await;
        let values = BTreeMap::from([("who".to_string(), "Ann".to_string())]);
        let (page, reported) = warnings::collect(cloud(&server).template_page("77", &values)).await;
        let page = page.unwrap();
        assert_eq!(page.unfilled, ["when"]);
        assert_eq!(reported, [unfilled_warning("when")]);
        assert_eq!(
            reported[0],
            "template variable \"when\" was given no value, so the page shows {when} in its place"
        );
        assert_eq!(
            serde_json::to_value(&*page.adf).unwrap()["content"][0]["content"],
            json!([
                {"type": "text", "text": "By "},
                {"type": "text", "text": "Ann"},
                {"type": "text", "text": "{when}"}
            ])
        );
    }

    #[tokio::test]
    async fn template_page_refuses_an_unusable_body() {
        let server = MockServer::start().await;
        let mut not_json = entry("1", None);
        not_json["body"] = json!({"atlas_doc_format": {"value": "nope"}});
        mount_template(&server, "1", not_json).await;
        let invalid = json!([{"type": "panel", "attrs": {"panelType": "info"}, "content": [
            {"type": "expand", "content": [{"type": "paragraph"}]}
        ]}]);
        mount_template(&server, "2", template_with(&invalid, json!([]))).await;
        let plain = json!([{"type": "paragraph", "content": [{"type": "text", "text": "x"}]}]);
        mount_template(&server, "3", template_with(&plain, json!([]))).await;
        let api = cloud(&server);
        let none = BTreeMap::new();
        let err = api.template_page("1", &none).await.unwrap_err();
        assert_eq!(err.to_string(), "Failed to parse the body of template 1");
        let err = api.template_page("2", &none).await.unwrap_err();
        assert_eq!(err.to_string(), "The body of template 2 is not valid ADF");
        let values = BTreeMap::from([("x".to_string(), "y".to_string())]);
        let err = api.template_page("3", &values).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "The template has no variable named x: the template has no variables"
        );
    }

    /// Mocks a page create in space `ENG` (ID `98765`) answering `54321`.
    async fn mount_create(server: &MockServer) {
        crate::test_support::mount_title_lookup(server, "98765", json!([])).await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "54321"})))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn create_from_template_creates_the_page_and_adds_the_labels() {
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph", "content": [{"type": "text", "text": "Body"}]}]);
        mount_template(
            &server,
            "77",
            template_with(
                &content,
                json!([{"prefix": "global", "name": "meeting"}, {"prefix": "global", "name": "notes"}]),
            ),
        )
        .await;
        mount_create(&server).await;
        crate::test_support::mount_parent(&server, "11111", "current", 98765, "ENG").await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/54321/label"))
            .and(body_json(json!([
                {"prefix": "global", "name": "meeting"},
                {"prefix": "global", "name": "notes"}
            ])))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .expect(1)
            .mount(&server)
            .await;
        let api = cloud(&server);
        let page = api.template_page("77", &BTreeMap::new()).await.unwrap();
        let id = api
            .create_from_template(&page, "ENG", "From a template", Some("11111"))
            .await
            .unwrap();
        assert_eq!(id, "54321");
        let received = server.received_requests().await.unwrap();
        let create = received
            .iter()
            .find(|r| r.url.path() == "/wiki/api/v2/pages")
            .unwrap();
        let sent: Value = serde_json::from_slice(&create.body).unwrap();
        assert_eq!(sent["spaceId"], "98765");
        assert_eq!(sent["title"], "From a template");
        assert_eq!(sent["parentId"], "11111");
        assert_eq!(sent["status"], "current");
        assert_eq!(sent["body"]["representation"], "atlas_doc_format");
        let body: Value = serde_json::from_str(sent["body"]["value"].as_str().unwrap()).unwrap();
        assert_eq!(body["content"], content);
    }

    /// rust-works/jiraiya#582: labelling the new page is the second step of
    /// one change, so a cancel does not leave labels off it, even those that
    /// take more than one request.
    #[tokio::test]
    async fn a_cancelled_create_from_template_still_adds_every_label() {
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph", "content": [{"type": "text", "text": "Body"}]}]);
        let labels: Vec<Value> = (1..=25)
            .map(|n| json!({"prefix": "global", "name": format!("l{n}")}))
            .collect();
        mount_template(&server, "77", template_with(&content, json!(labels))).await;
        mount_create(&server).await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/54321/label"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .expect(2)
            .mount(&server)
            .await;
        let api = cloud(&server);
        let page = api.template_page("77", &BTreeMap::new()).await.unwrap();

        let id = interrupt::scope(
            cancelled(),
            api.create_from_template(&page, "ENG", "From a template", None),
        )
        .await
        .unwrap();

        assert_eq!(id, "54321");
    }

    #[tokio::test]
    async fn create_from_template_without_labels_adds_none() {
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph", "content": [{"type": "text", "text": "Body"}]}]);
        mount_template(&server, "77", template_with(&content, json!([]))).await;
        mount_create(&server).await;
        let api = cloud(&server);
        let page = api.template_page("77", &BTreeMap::new()).await.unwrap();
        let id = api
            .create_from_template(&page, "ENG", "From a template", None)
            .await
            .unwrap();
        assert_eq!(id, "54321");
        assert!(!requests(&server).await.iter().any(|r| r.contains("/label")));
    }

    #[tokio::test]
    async fn create_from_template_names_the_page_when_the_labels_fail() {
        let server = MockServer::start().await;
        let content = json!([{"type": "paragraph", "content": [{"type": "text", "text": "Body"}]}]);
        mount_template(
            &server,
            "77",
            template_with(&content, json!([{"prefix": "global", "name": "meeting"}])),
        )
        .await;
        mount_create(&server).await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/54321/label"))
            .respond_with(ResponseTemplate::new(403).set_body_string("{}"))
            .mount(&server)
            .await;
        let api = cloud(&server);
        let page = api.template_page("77", &BTreeMap::new()).await.unwrap();
        let err = api
            .create_from_template(&page, "ENG", "From a template", None)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Created page 54321 from template 77, but failed to add the template's labels to it"
        );
    }
}
