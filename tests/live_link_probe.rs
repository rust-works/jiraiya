//! A live probe that replays the Confluence link tables
//! (`src/atlassian/confluence_link_tables.rs`) against a real Confluence site,
//! to tell when Confluence changes what it stores for a link
//! (rust-works/jiraiya#304).
//!
//! It sends real requests, so it is `#[ignore]`d and runs only when asked to,
//! with the `live-probe` feature and `JIRAIYA_LIVE_PROBE=1`:
//!
//! ```sh
//! JIRAIYA_LIVE_PROBE=1 JIRAIYA_LIVE_PROBE_SPACE=SPACE \
//!   JIRAIYA_INSTANCE=https://example.atlassian.net \
//!   cargo test --features live-probe --test live_link_probe -- --ignored --nocapture
//! ```
//!
//! The credentials are read as every jiraiya command reads them
//! (`ATLASSIAN_EMAIL` and `ATLASSIAN_API_TOKEN`, or `jiraiya auth login`), and
//! `JIRAIYA_INSTANCE` overrides the instance. It creates one page titled
//! `probe-links-<seconds since 1970>` in the space, replays every row through
//! the create, an update and a footer comment, and then moves the page to the
//! trash (never purging it). It fails, listing each one, when Confluence
//! stores any link differently from its row.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::{SystemTime, UNIX_EPOCH};

use jiraiya::atlassian::auth::load_credentials;
use jiraiya::atlassian::client::AtlassianClient;
use jiraiya::atlassian::confluence_api::ConfluenceApi;
use jiraiya::atlassian::confluence_link_probe::run_link_probe;

/// Set to `1` to run the probe.
const ENABLE_VAR: &str = "JIRAIYA_LIVE_PROBE";

/// The key of the space the probe page is created in.
const SPACE_VAR: &str = "JIRAIYA_LIVE_PROBE_SPACE";

#[tokio::test]
#[ignore = "sends real requests to a Confluence site; set JIRAIYA_LIVE_PROBE=1 to run it"]
async fn confluence_stores_each_link_as_the_tables_say() {
    if std::env::var(ENABLE_VAR).as_deref() != Ok("1") {
        eprintln!("skipped: set {ENABLE_VAR}=1 to run the live link probe");
        return;
    }
    let space = std::env::var(SPACE_VAR)
        .ok()
        .filter(|space| !space.trim().is_empty())
        .unwrap_or_else(|| panic!("{SPACE_VAR} must name the space to create the probe page in"));
    let credentials = load_credentials().expect("Atlassian credentials");
    let api = ConfluenceApi::new(AtlassianClient::from_credentials(&credentials).unwrap());
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let title = format!("probe-links-{seconds}");

    let report = run_link_probe(&api, &space, &title).await.unwrap();

    eprintln!(
        "replayed {} rows: {} links checked, {} mismatched",
        report.rows,
        report.checked,
        report.mismatches.len()
    );
    for mismatch in &report.mismatches {
        eprintln!("  {mismatch}");
    }
    assert!(
        report.mismatches.is_empty(),
        "Confluence stored {} of {} links differently from the tables in \
         src/atlassian/confluence_link_tables.rs",
        report.mismatches.len(),
        report.checked
    );
}
