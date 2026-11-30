# The Confluence link probe

Confluence changes some link addresses (`href`s) when it stores a body: it
replaces some with `#`, drops a few characters from a bare fragment, or writes
the page's or comment's own address instead. What it does depends on the kind
of request. jiraiya warns about each such link before sending it
(`src/atlassian/confluence_links.rs`).

Those rules come from live probes, and examples of each form probed are rows
of the tables in
[`src/atlassian/confluence_link_tables.rs`](../../src/atlassian/confluence_link_tables.rs):

| Table       | Rows                                                                                                                                                                             |
|-------------|----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `KEPT`      | `href`s stored as sent on every request                                                                                                                                          |
| `REWRITTEN` | `href`s stored as `#` on every request                                                                                                                                           |
| `FRAGMENTS` | bare fragments (`#…`), each with what a create, an update and a comment store: the fragment, `#`, the fragment without U+FFFE and U+FFFF, or the page's or comment's own address |

The unit tests check that jiraiya's warnings agree with every row. The live
probe checks that Confluence still agrees with them. If Confluence changes its
behaviour, the probe fails and names each row that moved.

## What a run does

1. Creates one page titled `probe-links-<seconds since 1970>` in the given
   space. Its body holds one paragraph per row, each a link to the row's
   `href` whose text, `r<index>`, finds it again.
2. Reads the page back and checks each link against the row's *create* column.
3. Updates the page with the same body, reads it back and checks the *update*
   column.
4. Adds a footer comment with the same body, reads it back and checks the
   *comment* column.
5. Moves the page to the trash, even when an earlier step failed. It never
   purges it, so the trash collects one page per run.

A run takes a few seconds: three writes of about 640 links each.

When comparing, a carriage return in a kept `href` may come back as a line
feed, and the page's or comment's own address is recognised by its ID. A
mismatch names the request, the `href` sent, what the row expects and what
Confluence stored. The probe's output may be read in a public workflow log,
so it never prints the page's or the comment's own address or ID, and names
the page by its title. GitHub masks the site's address and the space key,
both secrets, anywhere else they appear.

## Running it locally

The probe is an `#[ignore]`d integration test, `tests/live_link_probe.rs`,
built only with the `live-probe` feature. It does nothing unless
`JIRAIYA_LIVE_PROBE=1`:

```sh
JIRAIYA_LIVE_PROBE=1 \
JIRAIYA_LIVE_PROBE_SPACE=SPACE \
JIRAIYA_INSTANCE=https://example.atlassian.net \
  cargo test --features live-probe --test live_link_probe -- --ignored --nocapture
```

It reads the credentials as every jiraiya command does: `ATLASSIAN_EMAIL` and
`ATLASSIAN_API_TOKEN` (or their `_FILE`/`_COMMAND` companions), or what
`jiraiya auth login` saved. `JIRAIYA_INSTANCE` overrides the site. Use a test
site and a space the account may write to.

## Running it in GitHub Actions

The **Confluence Link Probe** workflow
([`.github/workflows/confluence-link-probe.yml`](../../.github/workflows/confluence-link-probe.yml))
runs the same test only when started by hand (Actions → Confluence Link Probe
→ Run workflow, or `gh workflow run confluence-link-probe.yml`). It has no
schedule, never runs on a pull request and is not a required check.
It reads four repository secrets:

| Secret                   | Value                                       |
|--------------------------|---------------------------------------------|
| `JIRAIYA_PROBE_INSTANCE` | the test site's URL                         |
| `JIRAIYA_PROBE_EMAIL`    | the account's email                         |
| `JIRAIYA_PROBE_TOKEN`    | the account's API token                     |
| `JIRAIYA_PROBE_SPACE`    | the key of a space the account may write to |

When any of them is missing, as on a fork, the job passes without probing.

## When it fails

A failure means Confluence now stores some `href` differently from its row.
Check the rows it names by hand, then update the row in
`confluence_link_tables.rs`. If jiraiya's warning for that `href` is now
wrong, fix `href_change` in `confluence_links.rs` and its documentation in
[`docs/specs/jfm.md`](../specs/jfm.md) (Links). A probed `href` that is in no
table yet can be added as a row, so the probe keeps checking it.
