//! Routing of site URLs to Atlassian's API gateway.
//!
//! An OAuth 2.0 (3LO) token is not accepted at the site
//! (`https://example.atlassian.net`): requests go to
//! `https://api.atlassian.com/ex/jira/{cloudId}/...` and
//! `https://api.atlassian.com/ex/confluence/{cloudId}/...` instead. jiraiya
//! builds every URL from the site URL, as it does for an API token; the shared
//! transport maps it here, in one place, just before sending.
//!
//! The mapping is the table [`ROUTES`]. Atlassian documents the gateway only
//! for Jira's `/rest/api/2/...` and one Confluence example,
//! `/rest/api/space`, without the `/wiki` prefix Confluence Cloud's REST paths
//! have at the site. Community reports show `/wiki/rest/api/...` and
//! `/wiki/api/v2/...` working under the gateway, so the prefix is kept; this is
//! the first thing to check against a real app (`docs/oauth.md`).
//!
//! Anything the table does not name is refused, so a token is never sent to
//! the site, to another host, or to another site's cloud ID.

use anyhow::Result;
use url::Url;

use super::{check_cloud_id, OAuthError};

/// The product a gateway path belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Product {
    /// `/ex/jira/{cloudId}`.
    Jira,
    /// `/ex/confluence/{cloudId}`.
    Confluence,
}

impl Product {
    /// The gateway path segment of the product.
    #[must_use]
    pub const fn segment(self) -> &'static str {
        match self {
            Self::Jira => "jira",
            Self::Confluence => "confluence",
        }
    }
}

/// One row of the routing table: site paths that start with `prefix` go to
/// `product`, with the path kept as it is. Rows are tried in order.
#[derive(Debug, Clone, Copy)]
pub struct Route {
    /// The start of the site path.
    pub prefix: &'static str,
    /// The product it belongs to.
    pub product: Product,
}

/// The paths the gateway is known or expected to serve, in the order tried.
pub const ROUTES: &[Route] = &[
    // Confluence Cloud: REST v1 and v2 live under `/wiki` at the site.
    Route {
        prefix: "/wiki/rest/",
        product: Product::Confluence,
    },
    Route {
        prefix: "/wiki/api/",
        product: Product::Confluence,
    },
    // Jira: REST v2 and v3, agile, and the other `/rest/` resources.
    Route {
        prefix: "/rest/",
        product: Product::Jira,
    },
];

/// Maps the URLs of one site to the gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gateway {
    gateway: Url,
    site: Url,
    cloud_id: String,
}

impl Gateway {
    /// A gateway at `gateway` (an origin) for the site at `site_url`, whose
    /// cloud ID is `cloud_id`.
    ///
    /// # Errors
    ///
    /// A URL that does not parse, a gateway with a path, or a malformed cloud
    /// ID.
    pub fn new(gateway: &str, site_url: &str, cloud_id: &str) -> Result<Self> {
        check_cloud_id(cloud_id)?;
        let gateway = Url::parse(gateway.trim_end_matches('/'))
            .map_err(|e| anyhow::anyhow!("The API gateway address is invalid: {e}"))?;
        if gateway.path() != "/" || gateway.query().is_some() || gateway.fragment().is_some() {
            anyhow::bail!("The API gateway address must be an origin, without a path");
        }
        let site = Url::parse(site_url)
            .map_err(|e| anyhow::anyhow!("The site address `{site_url}` is invalid: {e}"))?;
        Ok(Self {
            gateway,
            site,
            cloud_id: cloud_id.to_string(),
        })
    }

    /// The gateway address of the site URL `url`.
    ///
    /// # Errors
    ///
    /// [`OAuthError::Unsupported`] for a URL that is not on the site, whose
    /// path the table does not name, or that tries to leave its product's
    /// path with `..`.
    pub fn route(&self, url: &str) -> Result<String> {
        let target = Url::parse(url).map_err(|_| {
            OAuthError::Unsupported(format!(
                "Refusing to send the OAuth token to `{}`: it is not a URL on the site",
                crate::utils::terminal::line(url)
            ))
        })?;
        if target.origin() != self.site.origin() {
            return Err(OAuthError::Unsupported(format!(
                "Refusing to send the OAuth token to {}: it is not on the site {}",
                crate::utils::terminal::line(&origin_of(&target)),
                origin_of(&self.site)
            ))
            .into());
        }
        let path = target.path();
        let Some(route) = ROUTES.iter().find(|route| path.starts_with(route.prefix)) else {
            return Err(OAuthError::Unsupported(format!(
                "`{}` cannot be reached with OAuth credentials yet: the API gateway serves REST \
                 resources (`/rest/...` and `/wiki/rest/...`, `/wiki/api/...`), not downloads or \
                 web pages. Use an API token for this (`jiraiya auth login`)",
                crate::utils::terminal::line(path)
            ))
            .into());
        };
        let prefix = format!("/ex/{}/{}", route.product.segment(), self.cloud_id);
        let mut routed = self.gateway.clone();
        routed.set_path(&format!("{prefix}{path}"));
        routed.set_query(target.query());
        // A `..` in the path would be resolved by the URL parser, and could
        // climb out of this site's product (`/rest/../../<other cloud ID>`).
        if !routed.path().starts_with(&format!("{prefix}/")) {
            // patchcov: coverage ignore reason="defensive: Url::parse has already resolved every dot segment, so a path that passed the table cannot leave the prefix; kept so that a change to either cannot send a token elsewhere"
            return Err(OAuthError::Unsupported(format!(
                "Refusing `{}`: its path leaves the site's API",
                crate::utils::terminal::line(path)
            ))
            .into());
            // patchcov: coverage end
        }
        Ok(routed.into())
    }
}

/// `scheme://host[:port]` of `url`, for messages.
fn origin_of(url: &Url) -> String {
    url.origin().ascii_serialization()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const SITE: &str = "https://example.atlassian.net";
    const GATEWAY: &str = "https://api.atlassian.com";
    const CLOUD: &str = "11111111-2222-3333-4444-555555555555";

    fn gateway() -> Gateway {
        Gateway::new(GATEWAY, SITE, CLOUD).unwrap()
    }

    #[test]
    fn the_table_maps_each_family_of_paths_to_its_product() {
        let prefix = |product: &str| format!("{GATEWAY}/ex/{product}/{CLOUD}");
        for (site_path, expected) in [
            // Jira
            (
                "/rest/api/3/issue/PROJ-1?fields=summary",
                format!("{}/rest/api/3/issue/PROJ-1?fields=summary", prefix("jira")),
            ),
            (
                "/rest/api/2/project",
                format!("{}/rest/api/2/project", prefix("jira")),
            ),
            (
                "/rest/agile/1.0/board/1/sprint",
                format!("{}/rest/agile/1.0/board/1/sprint", prefix("jira")),
            ),
            (
                "/rest/api/3/attachment/content/10001",
                format!("{}/rest/api/3/attachment/content/10001", prefix("jira")),
            ),
            // Confluence
            (
                "/wiki/rest/api/content/123456?expand=body.storage",
                format!(
                    "{}/wiki/rest/api/content/123456?expand=body.storage",
                    prefix("confluence")
                ),
            ),
            (
                "/wiki/api/v2/pages/123456",
                format!("{}/wiki/api/v2/pages/123456", prefix("confluence")),
            ),
        ] {
            assert_eq!(
                gateway().route(&format!("{SITE}{site_path}")).unwrap(),
                expected,
                "{site_path}"
            );
        }
    }

    #[test]
    fn the_query_is_kept_exactly() {
        let routed = gateway()
            .route(&format!(
                "{SITE}/rest/api/3/search/jql?jql=a%20%26%20b&x=%E2%9C%93"
            ))
            .unwrap();
        assert!(routed.ends_with("/rest/api/3/search/jql?jql=a%20%26%20b&x=%E2%9C%93"));
    }

    #[test]
    fn what_the_gateway_does_not_serve_is_refused_with_a_reason() {
        for site_path in [
            "/wiki/download/attachments/123456/file.png",
            "/wiki/spaces/SPACE/pages/123456",
            "/secure/attachment/10001/file.png",
            "/browse/PROJ-1",
            "/",
            "",
        ] {
            let error = gateway()
                .route(&format!("{SITE}{site_path}"))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("cannot be reached with OAuth credentials"),
                "{site_path}: {error}"
            );
        }
    }

    #[test]
    fn another_host_is_refused_and_never_receives_the_token() {
        for url in [
            "https://other.atlassian.net/rest/api/3/issue/PROJ-1",
            "https://example.atlassian.net.evil.example/rest/api/3/myself",
            "http://example.atlassian.net/rest/api/3/myself",
            "https://example.atlassian.net:8443/rest/api/3/myself",
            "https://api.media.atlassian.com/file/1/binary",
            "not a url",
        ] {
            let error = gateway().route(url).unwrap_err().to_string();
            assert!(
                error.contains("Refusing to send the OAuth token"),
                "{url}: {error}"
            );
        }
    }

    #[test]
    fn dot_segments_cannot_climb_out_of_the_site() {
        for path in [
            "/rest/../../../ex/jira/99999999-0000-0000-0000-000000000000/rest/api/3/myself",
            "/rest/%2e%2e/%2e%2e/ex/confluence/other/wiki/rest/api/space",
            "/wiki/rest/../../../../oauth/token",
        ] {
            // The URL parser resolves the dots first, leaving a path the
            // table does not name.
            let error = gateway().route(&format!("{SITE}{path}")).unwrap_err();
            assert!(
                error.to_string().contains("cannot be reached"),
                "{path}: {error}"
            );
        }
    }

    #[test]
    fn a_malformed_cloud_id_or_gateway_is_refused() {
        for cloud in ["", "a/b", "a b", "../x", "id?x=1"] {
            assert!(Gateway::new(GATEWAY, SITE, cloud).is_err(), "{cloud:?}");
        }
        assert!(Gateway::new("https://api.atlassian.com/ex", SITE, CLOUD).is_err());
        assert!(Gateway::new("not a url", SITE, CLOUD).is_err());
        assert!(Gateway::new(GATEWAY, "not a url", CLOUD).is_err());
    }

    #[test]
    fn products_name_their_gateway_segment() {
        assert_eq!(Product::Jira.segment(), "jira");
        assert_eq!(Product::Confluence.segment(), "confluence");
    }
}
