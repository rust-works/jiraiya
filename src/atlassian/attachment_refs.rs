//! Refuses to send an `attachment:` image that nothing embedded (issue #915).
//!
//! `![alt](attachment:<id-or-filename>)` is JFM's way to name an attachment of
//! the issue or page being written. The commands that embed attachments
//! rewrite it before the body is converted to ADF
//! ([`crate::atlassian::media_embed`]). Left as it is, it becomes an external
//! image whose URL is `attachment:…`, which Jira and Confluence take and show
//! as a broken image.
//!
//! So a write may not add such a URL. Every API send signature takes a
//! [`ValidatedAdfDocument`](crate::atlassian::adf_validated::ValidatedAdfDocument),
//! and making one refuses every reference. Field values that are passed
//! through as JSON are checked with [`AttachmentRefs::check`] too, as is a
//! template body in storage format ([`AttachmentRefs::of_storage`]).
//!
//! Content written before this was refused may hold such a URL already, and a
//! write over it has to be able to send it back: otherwise nothing else in it
//! could be edited. Those writes give the references the content holds now,
//! and only one more than it holds is refused.

use std::collections::BTreeMap;
use std::future::Future;

use anyhow::Result;
use serde_json::Value;

use crate::atlassian::adf::{AdfDocument, AdfNode};
use crate::atlassian::adf_validated::AdfValidationError;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_media::storage_image_urls;
use crate::atlassian::media_embed::attachment_spec;

/// The `attachment:` media URLs of a document or field value, each with how
/// often it occurs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttachmentRefs(BTreeMap<String, usize>);

impl AttachmentRefs {
    /// The references of the media of `doc`.
    #[must_use]
    pub fn of_doc(doc: &AdfDocument) -> Self {
        let mut refs = Self::default();
        refs.add_nodes(&doc.content);
        refs
    }

    /// The references of the media anywhere in `value`: an ADF document, field
    /// values, or a request body of Jira's own shape.
    #[must_use]
    pub fn of_value(value: &Value) -> Self {
        let mut refs = Self::default();
        refs.add_value(value);
        refs
    }

    /// The references of the media of `input`, an ADF body as it is given;
    /// none when it is not JSON, which names no media by URL.
    #[must_use]
    pub fn of_json(input: &str) -> Self {
        serde_json::from_str(input)
            .map(|value| Self::of_value(&value))
            .unwrap_or_default()
    }

    /// The references that content holds, read as `body`; none without it.
    #[must_use]
    pub fn of_stored(body: Option<&Value>) -> Self {
        body.map(Self::of_value).unwrap_or_default()
    }

    /// How often `url` is among these.
    #[must_use]
    pub fn count(&self, url: &str) -> usize {
        self.0.get(url.trim()).copied().unwrap_or_default()
    }

    /// Adds the references of `other` to these.
    pub fn add(&mut self, other: Self) {
        for (url, count) in other.0 {
            *self.0.entry(url).or_default() += count;
        }
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Refuses these, the references of what is about to be sent, where one
    /// occurs more often than in `stored`, what it is written over.
    ///
    /// # Errors
    ///
    /// Returns [`UnembeddedAttachments`], naming each.
    pub fn check(&self, stored: &Self) -> Result<(), UnembeddedAttachments> {
        let added: Vec<String> = self
            .0
            .iter()
            .filter(|(url, count)| stored.0.get(*url).is_none_or(|held| held < *count))
            .map(|(url, _)| url.clone())
            .collect();
        if added.is_empty() {
            Ok(())
        } else {
            Err(UnembeddedAttachments {
                urls: added,
                by: RefusedBy::Write,
            })
        }
    }

    /// What `new` may keep of the content it is written over: the references
    /// `read` gives. The content is read only when `new` holds a reference.
    ///
    /// # Errors
    ///
    /// Fails as `read` does.
    pub async fn read_stored<F, Fut>(new: &Self, read: F) -> Result<Self>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Option<Value>>>,
    {
        if new.is_empty() {
            return Ok(Self::default());
        }
        Ok(Self::of_stored(read().await?.as_ref()))
    }

    /// [`Self::read_stored`] for the description of issue `key`.
    ///
    /// # Errors
    ///
    /// Fails when `new` holds a reference and the issue cannot be read.
    pub async fn of_description(
        client: &AtlassianClient,
        key: &str,
        new: &AdfDocument,
    ) -> Result<Self> {
        Self::read_stored(&Self::of_doc(new), || async {
            Ok(client.get_issue(key).await?.description_adf)
        })
        .await
    }

    /// The references of the images of `body`, in Confluence storage format.
    #[must_use]
    pub fn of_storage(body: &str) -> Self {
        let mut refs = Self::default();
        for url in storage_image_urls(body) {
            refs.add_url(&url);
        }
        refs
    }

    /// Records `url` when it names an attachment.
    fn add_url(&mut self, url: &str) {
        let url = url.trim();
        if attachment_spec(url).is_some() {
            *self.0.entry(url.to_string()).or_default() += 1;
        }
    }

    fn add_nodes(&mut self, nodes: &[AdfNode]) {
        for node in nodes {
            if is_media(&node.node_type) {
                if let Some(url) = node.attrs.as_ref().and_then(|attrs| attrs["url"].as_str()) {
                    self.add_url(url);
                }
            }
            if let Some(content) = &node.content {
                self.add_nodes(content);
            }
        }
    }

    fn add_value(&mut self, value: &Value) {
        match value {
            Value::Object(members) => {
                if members
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(is_media)
                {
                    if let Some(url) = members
                        .get("attrs")
                        .and_then(|attrs| attrs.get("url"))
                        .and_then(Value::as_str)
                    {
                        self.add_url(url);
                    }
                }
                for member in members.values() {
                    self.add_value(member);
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.add_value(item);
                }
            }
            _ => {}
        }
    }
}

/// Whether a node of type `node_type` is media, which can name a URL.
fn is_media(node_type: &str) -> bool {
    matches!(node_type, "media" | "mediaInline")
}

/// What refused to send the references, which decides what the message advises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusedBy {
    /// A write of an issue, page, blog post or comment.
    Write,
    /// A write of a Confluence template, or of a page made from one.
    Template,
    /// A `jira clone`.
    Clone,
}

/// The `attachment:` references a write would have sent as they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnembeddedAttachments {
    /// The references, as they are written.
    pub urls: Vec<String>,
    /// What refused them.
    pub by: RefusedBy,
}

/// `err`, with a refusal of `attachment:` images in it advising what `by` can
/// do about them. Any other error is returned as it is.
pub(crate) fn refused_by(mut err: anyhow::Error, by: RefusedBy) -> anyhow::Error {
    if let Some(unembedded) = err.downcast_mut::<UnembeddedAttachments>() {
        unembedded.by = by;
    } else if let Some(unembedded) = err
        .downcast_mut::<AdfValidationError>()
        .and_then(|invalid| invalid.unembedded.as_mut())
    {
        unembedded.by = by;
    }
    err
}

impl std::fmt::Display for UnembeddedAttachments {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let named: Vec<String> = self.urls.iter().map(|url| format!("`{url}`")).collect();
        let advice = match self.by {
            RefusedBy::Write => {
                "nothing embeds it here, so it would be a broken external image. To embed one, \
                 upload the file to the issue or page, then name it in a JFM body given to \
                 `jira write`, `jira patch`, `jira edit`, `jira comment add`, `confluence write`, \
                 `confluence patch`, `confluence edit`, `confluence blog write` or \
                 `confluence comment add` (MCP: `jira_write`, `jira_patch`, `jira_comment`, \
                 `confluence_write`, `confluence_patch`, `confluence_blog_write`, \
                 `confluence_comment_add`). Otherwise remove it, or give the image an `https:` URL"
            }
            RefusedBy::Template => {
                "a template cannot embed an attachment, so it would be a broken external image. \
                 Remove it from the template body, or give the image an `https:` URL"
            }
            RefusedBy::Clone => {
                "a clone does not embed attachments, so it would be a broken external image. \
                 Remove it from the original issue or the field value that holds it, or give the \
                 image an `https:` URL there, then clone again"
            }
        };
        write!(f, "Refused to send {}: {advice}", named.join(", "))
    }
}

impl std::error::Error for UnembeddedAttachments {}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::atlassian::convert::markdown_to_adf;

    fn refs(markdown: &str) -> AttachmentRefs {
        AttachmentRefs::of_doc(&markdown_to_adf(markdown).unwrap())
    }

    #[test]
    fn finds_attachment_images_at_any_depth() {
        let found = refs(
            "![a](attachment:a.png)\n\n- item\n\n  ![b](attachment:my file.png)\n\n\
             | h |\n|---|\n| c |\n\n> ![c](Attachment:246725)\n",
        );
        let message = found
            .check(&AttachmentRefs::default())
            .unwrap_err()
            .to_string();
        for url in [
            "attachment:a.png",
            "attachment:my file.png",
            "Attachment:246725",
        ] {
            assert!(message.contains(&format!("`{url}`")), "{message}");
        }
        assert!(message.contains("`confluence write`"), "{message}");
    }

    #[test]
    fn links_code_and_other_urls_are_not_media() {
        let found = refs(
            "[a](attachment:a.png) `![b](attachment:b.png)`\n\n\
             ```\n![c](attachment:c.png)\n```\n\n![d](https://example.com/d.png)\n",
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_media_inline_node_and_a_nested_value_count() {
        let value = json!({"fields": [{"type": "doc", "content": [
            {"type": "paragraph", "content": [
                {"type": "mediaInline", "attrs": {"url": " attachment:a.png "}}
            ]}
        ]}]});
        assert_eq!(
            AttachmentRefs::of_value(&value),
            AttachmentRefs(BTreeMap::from([("attachment:a.png".to_string(), 1)]))
        );
        let other = json!({"type": "card", "attrs": {"url": "attachment:a.png"}});
        assert!(AttachmentRefs::of_value(&other).is_empty());
    }

    #[test]
    fn what_is_stored_may_be_kept_but_not_added_to() {
        let one = refs("![a](attachment:a.png)\n");
        let two = refs("![a](attachment:a.png)\n\n![a](attachment:a.png)\n");
        one.check(&one).unwrap();
        one.check(&two).unwrap();
        assert_eq!(
            two.check(&one).unwrap_err().urls,
            vec!["attachment:a.png".to_string()]
        );
        assert!(refs("![b](attachment:b.png)\n").check(&one).is_err());

        two.check(&two).unwrap();
    }

    #[tokio::test]
    async fn stored_content_is_read_only_for_a_reference() {
        let read = AttachmentRefs::read_stored(&AttachmentRefs::default(), || async {
            anyhow::bail!("not read")
        })
        .await
        .unwrap();
        assert!(read.is_empty());

        let new = refs("![a](attachment:a.png)\n");
        let body = serde_json::to_value(markdown_to_adf("![a](attachment:a.png)\n").unwrap()).ok();
        let read = AttachmentRefs::read_stored(&new, || async { Ok(body) })
            .await
            .unwrap();
        assert_eq!(read, new);
    }
}
