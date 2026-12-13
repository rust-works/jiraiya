//! Where an OAuth request goes: the Atlassian API gateway.
//!
//! An OAuth token is not accepted at the site's own URL. Jira's REST APIs are at
//! `https://api.atlassian.com/ex/jira/{cloud ID}/rest/...` and Confluence's at
//! `https://api.atlassian.com/ex/confluence/{cloud ID}/wiki/...`, the path
//! after the product being the one on the site (Confluence's keeps its
//! `/wiki`). Jira Forms, which no site serves, is at
//! `/ex/jira/{cloud ID}/forms/...`.
//!
//! The rest of jiraiya builds every URL from the site, as it always has, so
//! that web links, same-site checks and the Server and Data Center paths are
//! untouched. The client maps a URL to the gateway here, just before it sends
//! it, and an OAuth request that cannot be mapped is refused instead of going
//! anywhere else with the token.

use anyhow::{bail, Result};
use reqwest::Url;

/// How a path on the site is reached through the gateway. The first matching
/// row wins, so a more specific prefix goes before a more general one.
const ROUTES: &[Route] = &[
    Route {
        prefix: "/wiki/download/",
        target: Target::Unsupported(
            "Confluence `/wiki/download/...` links are served by the site itself, which does \
             not accept an OAuth token; use an API token (`jiraiya auth login`) for this one",
        ),
    },
    Route {
        prefix: "/wiki/",
        target: Target::Product("confluence"),
    },
    Route {
        prefix: "/rest/",
        target: Target::Product("jira"),
    },
    // Jira Forms. The site does not serve it; `jira_form.rs` names it so for
    // an OAuth login only.
    Route {
        prefix: "/forms/",
        target: Target::Product("jira"),
    },
];

/// One row of [`ROUTES`].
struct Route {
    /// The start of the path on the site.
    prefix: &'static str,
    /// What to do with a path that starts so.
    target: Target,
}

/// What a [`Route`] does with a path.
enum Target {
    /// Send it to `/ex/<product>/<cloud ID>` on the gateway, path unchanged.
    Product(&'static str),
    /// Refuse it, with this explanation.
    Unsupported(&'static str),
}

/// The products the gateway serves, as `/ex/<product>/` names them, each once.
fn products() -> impl Iterator<Item = &'static str> {
    let mut seen = Vec::new();
    ROUTES.iter().filter_map(move |route| match route.target {
        Target::Product(product) if !seen.contains(&product) => {
            seen.push(product);
            Some(product)
        }
        Target::Product(_) | Target::Unsupported(_) => None,
    })
}

/// The gateway for one login: its base URL, the site it is for and the site's
/// cloud ID.
#[derive(Debug, Clone)]
pub(crate) struct Gateway {
    base: Url,
    site: Url,
    cloud_id: String,
}

impl Gateway {
    /// The gateway at `api_base` for `site_url`, whose cloud ID is `cloud_id`.
    pub(crate) fn new(api_base: &str, site_url: &str, cloud_id: &str) -> Result<Self> {
        let base = Url::parse(api_base)
            .map_err(|_| anyhow::anyhow!("the Atlassian API gateway address is not a URL"))?;
        let site = Url::parse(site_url)
            .map_err(|_| anyhow::anyhow!("the site address of this login is not a URL"))?;
        let cloud_id = cloud_id.trim();
        let plain = !cloud_id.is_empty()
            && cloud_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !plain {
            bail!("the cloud ID of this login is not valid (letters, digits and - only)");
        }
        Ok(Self {
            base,
            site,
            cloud_id: cloud_id.to_string(),
        })
    }

    /// Whether `url` is on the gateway's origin: the only place, beside the
    /// authorization server's token endpoint, that the token is ever sent.
    pub(crate) fn is_gateway(&self, url: &Url) -> bool {
        same_origin(&self.base, url)
    }

    /// Whether `url` is on the gateway or on this login's own site: the two
    /// places a redirect may lead without the token being withheld, because
    /// [`Gateway::route`] maps both to the gateway.
    pub(crate) fn is_ours(&self, url: &Url) -> bool {
        self.is_gateway(url) || same_origin(&self.site, url)
    }

    /// The gateway URL for `url`, a URL on the site (or already on this
    /// login's gateway).
    ///
    /// # Errors
    ///
    /// The URL is on another host, has `.` or `..` segments, or is a path the
    /// gateway does not serve; the message says so. The token is then not sent
    /// anywhere.
    pub(crate) fn route(&self, url: &str) -> Result<Url> {
        let parsed = Url::parse(url).map_err(|_| {
            anyhow::anyhow!("OAuth cannot send a request to {url:?}: it is not a URL")
        })?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            bail!("OAuth cannot send a request to a URL that carries a user name or password");
        }
        if self.is_gateway(&parsed) {
            return self.accept_gateway_url(parsed);
        }
        if !same_origin(&self.site, &parsed) {
            bail!(
                "OAuth credentials are sent only to the Atlassian API gateway, so a request to \
                 {} is refused: it is not the site this login is for ({})",
                parsed.host_str().unwrap_or("another host"),
                self.site.host_str().unwrap_or("the site"),
            );
        }
        let path = parsed.path();
        let Some(route) = ROUTES.iter().find(|r| path.starts_with(r.prefix)) else {
            bail!(
                "OAuth cannot reach {path}: only the Jira, Jira Forms and Confluence REST APIs \
                 (/rest/..., /forms/... and /wiki/...) go through the Atlassian API gateway"
            );
        };
        match route.target {
            Target::Unsupported(why) => bail!("{why}"),
            Target::Product(product) => {
                let mut routed = self.base.clone();
                routed.set_path(&format!(
                    "{}/ex/{product}/{}{path}",
                    self.base.path().trim_end_matches('/'),
                    self.cloud_id
                ));
                routed.set_query(parsed.query());
                routed.set_fragment(None);
                Ok(routed)
            }
        }
    }

    /// A URL already on the gateway is accepted when it is for this login's
    /// own site and a product (a link a response gave, say), refused otherwise.
    fn accept_gateway_url(&self, url: Url) -> Result<Url> {
        let ours = products().any(|product| {
            let prefix = format!(
                "{}/ex/{product}/{}/",
                self.base.path().trim_end_matches('/'),
                self.cloud_id
            );
            url.path().starts_with(&prefix)
        });
        if ours {
            Ok(url)
        } else {
            bail!(
                "OAuth cannot send a request to {} on the Atlassian API gateway: only this \
                 login's own site (/ex/jira/... and /ex/confluence/...) is served",
                url.path()
            )
        }
    }
}

/// Whether two URLs have the same scheme, host and port.
pub(crate) fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const SITE: &str = "https://example.atlassian.net";
    const CLOUD: &str = "11111111-2222-3333-4444-555555555555";

    fn gateway() -> Gateway {
        Gateway::new("https://api.atlassian.com", SITE, CLOUD).unwrap()
    }

    fn routed(url: &str) -> String {
        gateway().route(url).unwrap().to_string()
    }

    fn refused(url: &str) -> String {
        format!("{:#}", gateway().route(url).unwrap_err())
    }

    #[test]
    fn jira_and_confluence_paths_go_to_their_products_with_the_path_unchanged() {
        let ex = "https://api.atlassian.com/ex";
        for (url, expected) in [
            (
                format!("{SITE}/rest/api/3/issue/PROJ-1"),
                format!("{ex}/jira/{CLOUD}/rest/api/3/issue/PROJ-1"),
            ),
            (
                format!("{SITE}/rest/agile/1.0/board?maxResults=50&startAt=0"),
                format!("{ex}/jira/{CLOUD}/rest/agile/1.0/board?maxResults=50&startAt=0"),
            ),
            (
                format!("{SITE}/rest/software/1.0/board/1/issue"),
                format!("{ex}/jira/{CLOUD}/rest/software/1.0/board/1/issue"),
            ),
            (
                format!("{SITE}/forms/issue/PROJ-1/form"),
                format!("{ex}/jira/{CLOUD}/forms/issue/PROJ-1/form"),
            ),
            (
                format!("{SITE}/wiki/rest/api/search?cql=type%3Dpage"),
                format!("{ex}/confluence/{CLOUD}/wiki/rest/api/search?cql=type%3Dpage"),
            ),
            (
                format!("{SITE}/wiki/api/v2/spaces?limit=25"),
                format!("{ex}/confluence/{CLOUD}/wiki/api/v2/spaces?limit=25"),
            ),
            (
                format!("{SITE}/rest/api/3/issue/PROJ%2F1"),
                format!("{ex}/jira/{CLOUD}/rest/api/3/issue/PROJ%2F1"),
            ),
        ] {
            assert_eq!(routed(&url), expected, "{url}");
        }
    }

    #[test]
    fn a_fragment_is_dropped_and_a_port_on_the_site_is_honoured() {
        assert_eq!(
            routed(&format!("{SITE}/rest/api/3/myself#x")),
            format!("https://api.atlassian.com/ex/jira/{CLOUD}/rest/api/3/myself")
        );
        let gateway =
            Gateway::new("http://127.0.0.1:9001", "http://127.0.0.1:9000", "cloud-1").unwrap();
        assert_eq!(
            gateway
                .route("http://127.0.0.1:9000/rest/api/3/myself")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:9001/ex/jira/cloud-1/rest/api/3/myself"
        );
        // The other port is another host.
        assert!(gateway
            .route("http://127.0.0.1:9002/rest/api/3/myself")
            .is_err());
    }

    #[test]
    fn a_gateway_base_with_a_path_keeps_it() {
        let gateway = Gateway::new(
            "http://127.0.0.1:9001/prefix/",
            "http://127.0.0.1:9000",
            "c",
        )
        .unwrap();
        assert_eq!(
            gateway
                .route("http://127.0.0.1:9000/wiki/rest/api/space")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:9001/prefix/ex/confluence/c/wiki/rest/api/space"
        );
        // ... and recognises its own URLs by it.
        assert!(gateway
            .route("http://127.0.0.1:9001/prefix/ex/jira/c/rest/api/3/myself")
            .is_ok());
        assert!(gateway
            .route("http://127.0.0.1:9001/ex/jira/c/rest/api/3/myself")
            .is_err());
    }

    #[test]
    fn another_host_is_refused_and_named_without_its_path() {
        for url in [
            "https://evil.example.com/rest/api/3/issue/PROJ-1",
            "https://example.atlassian.net.evil.example.com/rest/api/3/x?token=abc",
            "http://example.atlassian.net/rest/api/3/issue/PROJ-1",
            "https://example.atlassian.net:8443/rest/api/3/issue/PROJ-1",
            "https://api.media.atlassian.com/file/1/binary",
        ] {
            let message = refused(url);
            assert!(
                message.contains("sent only to the Atlassian API gateway"),
                "{url}: {message}"
            );
            assert!(!message.contains("token=abc"), "{message}");
            assert!(!message.contains("/file/1"), "{message}");
        }
    }

    #[test]
    fn dot_segments_are_resolved_by_the_url_parser_before_the_path_is_checked() {
        // `%2e%2e` is `..` to the parser, so what is routed (and sent) is the
        // resolved path, and an escape from the API paths is refused as such.
        assert_eq!(
            routed(&format!("{SITE}/rest/api/3/%2e%2e/%2E%2e/secure/x")),
            format!("https://api.atlassian.com/ex/jira/{CLOUD}/rest/secure/x")
        );
        assert_eq!(
            routed(&format!("{SITE}/rest/api/3/../3/myself")),
            format!("https://api.atlassian.com/ex/jira/{CLOUD}/rest/api/3/myself")
        );
        for url in [
            format!("{SITE}/wiki/../x"),
            format!("{SITE}/rest/%2e%2e/%2e%2e/ex/jira/other/x"),
        ] {
            assert!(refused(&url).contains("cannot reach"), "{url}");
        }
        // A link on the gateway that climbs out of this login's own site.
        let escaped = refused(&format!(
            "https://api.atlassian.com/ex/jira/{CLOUD}/rest/%2e%2e/%2e%2e/ex/jira/other/x"
        ));
        assert!(escaped.contains("only this login's own site"), "{escaped}");
    }

    #[test]
    fn confluence_download_links_say_oauth_cannot_fetch_them() {
        let message = refused(&format!(
            "{SITE}/wiki/download/attachments/123/a.png?version=1"
        ));
        assert!(
            message.contains("does not accept an OAuth token"),
            "{message}"
        );
        assert!(message.contains("jiraiya auth login"), "{message}");
    }

    #[test]
    fn paths_the_gateway_does_not_serve_are_refused() {
        for path in [
            "/secure/attachment/1/a.png",
            "/browse/PROJ-1",
            "/",
            "/plugins/servlet/x",
        ] {
            let message = refused(&format!("{SITE}{path}"));
            assert!(message.contains("OAuth cannot reach"), "{path}: {message}");
        }
        // A prefix is a segment boundary, not a string prefix.
        assert!(refused(&format!("{SITE}/rest")).contains("OAuth cannot reach"));
        assert!(refused(&format!("{SITE}/wikipedia/x")).contains("OAuth cannot reach"));
    }

    #[test]
    fn a_url_with_credentials_or_that_is_no_url_is_refused() {
        assert!(
            refused("https://user:pw@example.atlassian.net/rest/api/3/x").contains("user name")
        );
        assert!(
            refused("https://example.atlassian.net@evil.example/rest/api/3/x")
                .contains("user name")
        );
        assert!(refused("not a url").contains("not a URL"));
        assert!(refused("/rest/api/3/x").contains("not a URL"));
    }

    #[test]
    fn a_gateway_url_of_this_login_passes_and_any_other_is_refused() {
        let own = format!("https://api.atlassian.com/ex/jira/{CLOUD}/rest/api/3/issue/PROJ-1");
        assert_eq!(routed(&own), own);
        let own_confluence =
            format!("https://api.atlassian.com/ex/confluence/{CLOUD}/wiki/api/v2/spaces?cursor=x");
        assert_eq!(routed(&own_confluence), own_confluence);
        for other in [
            "https://api.atlassian.com/ex/jira/99999999-0000-0000-0000-000000000000/rest/api/3/myself",
            "https://api.atlassian.com/oauth/token/accessible-resources",
            "https://api.atlassian.com/me",
            "https://api.atlassian.com/ex/bitbucket/x/y",
        ] {
            assert!(refused(other).contains("on the Atlassian API gateway"), "{other}");
        }
    }

    #[test]
    fn the_gateway_origin_is_told_from_every_other() {
        let gateway = gateway();
        let url = |u: &str| Url::parse(u).unwrap();
        assert!(gateway.is_gateway(&url("https://api.atlassian.com/anything")));
        assert!(gateway.is_gateway(&url("https://api.atlassian.com:443/anything")));
        assert!(!gateway.is_gateway(&url("http://api.atlassian.com/anything")));
        assert!(!gateway.is_gateway(&url("https://api.atlassian.com:8443/anything")));
        assert!(!gateway.is_gateway(&url("https://api.atlassian.com.evil.example/x")));
        assert!(!gateway.is_gateway(&url("https://auth.atlassian.com/x")));
        assert!(!gateway.is_gateway(&url(SITE)));
    }

    #[test]
    fn a_bad_gateway_site_or_cloud_id_is_an_error() {
        assert!(Gateway::new("nope", SITE, CLOUD).is_err());
        assert!(Gateway::new("https://api.atlassian.com", "nope", CLOUD).is_err());
        for id in ["", "  ", "a/b", "a b", "a?b", "../x"] {
            let error = Gateway::new("https://api.atlassian.com", SITE, id).unwrap_err();
            assert!(error.to_string().contains("cloud ID"), "{id:?}: {error}");
        }
        assert!(Gateway::new("https://api.atlassian.com", SITE, " abc-123_X ").is_ok());
    }

    #[test]
    fn every_route_prefix_is_a_whole_directory() {
        for route in ROUTES {
            assert!(
                route.prefix.starts_with('/') && route.prefix.ends_with('/'),
                "{}",
                route.prefix
            );
        }
        assert_eq!(products().collect::<Vec<_>>(), ["confluence", "jira"]);
    }
}
