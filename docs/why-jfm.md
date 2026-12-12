# Why JFM? The Advantage over Raw ADF

jiraiya reads, edits, and writes JIRA issues and Confluence pages as
**JFM** — JIRA-Flavored Markdown, a Markdown dialect that round-trips
losslessly with Atlassian Document Format (ADF). This page explains why
that layer exists and what it buys you over working with raw ADF JSON
directly — the format the Confluence REST API and the official Atlassian
(Rovo) MCP server expose.

For the syntax itself, see the [JFM specification](specs/jfm.md). For the
design decisions, see [ADR-0001](adrs/adr-0001.md) (the dialect) and
[ADR-0008](adrs/adr-0008.md) (the converter strategy).

## The problem with editing raw ADF

ADF is a deeply nested JSON tree. A single Confluence page — a panel, a
table, a couple of lists — is easily thousands of lines of JSON. To *edit*
such a page through a raw-ADF interface, an agent must emit the **entire**
tree back, including every node, attribute, and mark it did not intend to
touch. Two things go wrong:

- **Verbosity.** The same content is several times larger in ADF than in
  Markdown — more tokens to read, more to emit, slower, and far harder to
  diff or review.
- **No preservation guarantee.** Structural details the author isn't even
  thinking about — panel types, layout columns, status lozenges, and
  especially **inline review-comment anchors** — live in the tree and must
  be reproduced exactly or they are silently dropped on the next write.

JFM removes both problems: the human or model edits a compact, readable
Markdown document while a **deterministic converter** owns the ADF.

## The advantages

### 1. A deterministic, lossless round-trip

JFM ↔ ADF conversion is performed by a deterministic converter, not by the
language model. jiraiya reads a page as JFM, you (or an agent) edit the
Markdown, and the converter rebuilds the ADF. Reading ADF as JFM and
converting it back gives the same content for every node in the vendored
`@atlaskit/adf-schema` node set, in every place the schema lets it appear.
"The same content" is what an unchanged write compares (see
[Unchanged Writes](specs/jfm.md#unchanged-writes)): an empty `localId`, an empty `attrs` or
`marks`, the order of marks and where text is split into text nodes are not
content. A node the converter does not recognise is preserved verbatim through
an unsupported-node escape hatch (see [ADR-0008](adrs/adr-0008.md)). The
fidelity is a property of the code, not of how
carefully the model reproduced JSON.

`tests/jfm_schema_round_trip_test.rs` checks this from the schema: it builds
documents from every node's content model and attribute schema, and fails if
a node type, a parent and child pair, or a content difference goes
unaccounted for. It has no known exceptions. Two shapes of `taskList` have no
JFM spelling and are written as `adf-unsupported` JSON, which reads back
unchanged but is not readable Markdown: a list holding a `blockTaskItem`, and a
list that starts with a nested `taskList`. The schema allows both.

A second test adds to one node or mark of each type at a time what the schema
does not list: an attribute, a field beside the attributes, and a `localId`
where the node has none. Each must come back, as `adf-unsupported` JSON where
JFM has no syntax for it ([#871](https://github.com/rust-works/jiraiya/issues/871)).
What it does not cover is what the schema does not allow, such as a string
where an attribute takes a number, which is not kept (see
[Nodes JFM Cannot Hold](specs/jfm.md#nodes-jfm-cannot-hold)).

The test builds only documents Atlassian could produce, so it sets aside
attributes Atlassian's schema requires and jiraiya's own relaxes (a
`placeholder` with no text, for one). It goes from ADF to JFM and back, not
the other way, and it does not cover the server's own rewriting of a body on
save.

`tests/jfm_corpus_round_trip_test.rs` runs the same check on a directory of
real ADF bodies (`JIRAIYA_ROUND_TRIP_CORPUS`, ignored without it, since
bodies from a live site can hold account IDs). Run by hand on the 190 pages
and blog posts of the project's Confluence test site, 186 came back identical,
four differed only in what an unchanged write sets aside, none changed in
content, and two held a node (a `mediaGroup`, and code-marked text containing
a line break) only as `adf-unsupported` JSON, intact but not editable as
Markdown. Most of those pages are jiraiya's own test pages, so this is
server-stored ADF, not a sample of what people write.

### 2. Anchored review comments survive edits

Inline (anchored) review comments are stored in the page body as
`annotation` marks wrapping the commented text. JFM surfaces each as a
bracketed span:

```text
[anchored text]{annotation-id="…" annotation-type=inlineComment}
```

so the anchor travels with the text through an edit. Rewrite the
surrounding prose and the comment stays attached to exactly the right
words. Interfaces that flatten the body to plain Markdown drop the anchor
and orphan the comment; raw-ADF interfaces preserve it only if the model
reproduces the mark exactly, every time.

### 3. Far fewer tokens

For an identical, moderately complex page (heading, panel, table, lists,
task list, code block, inline marks), the JFM form is **several times
smaller** than the equivalent ADF JSON — roughly 4–10× fewer bytes
depending on formatting. Fewer tokens to read and emit means lower cost,
lower latency, and edits a human can actually review in a diff.

### 4. Human- and model-readable

JFM is Markdown. It renders in any editor, reviews cleanly in a pull
request, and is far easier for both people and language models to reason
about than a wall of nested JSON.

### 5. Pre-flight schema validation

Before any write, jiraiya validates the resulting ADF against a
data-driven content-model schema — node nesting and arity — and rejects an
invalid document with an actionable error rather than letting the API fail
opaquely (see [ADR-0003](adrs/adr-0003.md) and
[ADR-0005](adrs/adr-0005.md)).

### 6. Offline conversion, no credentials

`jiraiya convert to-adf` / `from-adf` (and the
`atlassian_convert` MCP tool) convert in either direction with no network
and no Atlassian credentials — useful for authoring, testing, and CI.

## How jiraiya compares

Other MCP servers also work with Jira and Confluence.

|                | jiraiya                                    | [sooperset/mcp-atlassian](https://github.com/sooperset/mcp-atlassian) | [Atlassian MCP Server](https://github.com/atlassian/atlassian-mcp-server) |
|----------------|--------------------------------------------|-----------------------------------------------------------------------|---------------------------------------------------------------------------|
| Runs           | On your machine: CLI, and MCP over stdio   | Self-run MCP server: local or HTTP transport                          | Hosted by Atlassian                                                       |
| Products       | Jira, Confluence                           | Jira, Confluence                                                      | Jira, Confluence and other Atlassian products                             |
| Sites          | Cloud; Server and Data Center sign-in only | Cloud, Server and Data Center                                         | Cloud                                                                     |
| Authentication | API token, personal access token           | API token, personal access token, OAuth 2.0                           | OAuth 2.1, API token                                                      |
| MCP tools      | 102                                        | 98                                                                    | A primary set, with the rest found on demand                              |

What jiraiya adds is the layer described above: a deterministic JFM ↔ ADF
converter that keeps comment anchors, validation before a write, and offline
conversion. Many jiraiya commands need Cloud, so a Server or Data Center user
should look at what works on
[Jira](user-guide.md#jira-server-and-data-center) and
[Confluence](user-guide.md#confluence-server-and-data-center) Server and Data
Center.

The other two columns summarise what each project's README said on 2026-11-30.
They were not tested here, and may have changed since: check the projects
themselves.

## What JFM is *not* claiming

JFM's value is **not** that language models cannot write ADF. Current
models author valid ADF directly with high reliability when constructing a
document from scratch. The advantage is narrower and more durable:

- **Guarantee, not best effort.** On an *edit*, the converter guarantees
  that untouched structure — panels, layouts, comment anchors — survives.
  Raw ADF puts that burden on the model to re-emit the whole tree correctly
  every time; JFM removes the burden entirely.
- **Efficiency and reviewability.** Even when a model produces correct ADF,
  the Markdown form is smaller, cheaper, and reviewable.

In short: raw ADF *can* be correct; JFM is correct **by construction**, and
cheaper and clearer while it is at it.

## See also

- [JFM specification](specs/jfm.md) — the syntax and the full ADF node
  coverage.
- [ADR-0001](adrs/adr-0001.md) — JFM as a Markdown dialect for bidirectional
  ADF interchange.
- [ADR-0008](adrs/adr-0008.md) — the JFM ↔ ADF converter strategy.
- [User guide](user-guide.md) — the commands that read and write JFM.
