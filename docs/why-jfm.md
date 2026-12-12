# Why JFM? The Advantage over Raw ADF

jiraiya reads, edits, and writes JIRA issues and Confluence pages as
**JFM** — JIRA-Flavored Markdown, a Markdown dialect that converts to and from
Atlassian Document Format (ADF). This page explains why that layer exists, what
it buys you over working with raw ADF JSON directly, and
[what it does and does not guarantee](#what-is-guaranteed-and-what-is-not).

For the syntax itself, see the [JFM specification](specs/jfm.md). For the
design decisions, see [ADR-0001](adrs/adr-0001.md) (the dialect) and
[ADR-0008](adrs/adr-0008.md) (the converter strategy).

## The problem with editing raw ADF

ADF is a deeply nested JSON tree. A page with a panel, a table and a couple of
lists is already hundreds of lines of it. To *edit* such a page through a
raw-ADF interface, an agent must send the **entire** tree back, including every
node, attribute, and mark it did not intend to touch. Two things go wrong:

- **Verbosity.** The same content is several times larger in ADF than in
  Markdown — more to read, more to emit, and far harder to diff or review.
- **Easy loss.** Structural details the author isn't even thinking about —
  panel types, layout columns, status lozenges, and especially **inline
  review-comment anchors** — live in the tree and must be reproduced exactly or
  they are silently dropped on the next write.

With JFM, the human or model edits a Markdown document, and a deterministic
converter builds the ADF.

## The advantages

### 1. A converter builds the ADF, not the model

jiraiya reads a page as JFM, you (or an agent) edit the Markdown, and the
converter rebuilds the ADF. What you did not mean to change goes through code
that is the same every time and can be tested, instead of being retyped as
JSON.

### 2. Smaller

Take a short page with a heading, a panel, a table with status lozenges, two
lists, a task list and a code block. The ADF that `jiraiya convert to-adf
--compact` makes of it is about five times the size of the JFM in bytes, and
indented ADF is more than ten times the size. The ratio depends on the content.
Tokens were not counted.

### 3. Human- and model-readable

JFM is mostly ordinary Markdown, so a change to it can be reviewed as a diff.
What ADF has and Markdown lacks is written as directives and `{key=value}`
annotations, which other Markdown viewers show as literal text.

### 4. Offline conversion, no credentials

`jiraiya convert to-adf` / `from-adf` (and the
`atlassian_convert` MCP tool) convert in either direction with no network
and no Atlassian credentials — useful for authoring, testing, and CI.

## What is guaranteed, and what is not

### What jiraiya does

- **ADF read as JFM and converted back keeps its content.** This is tested, not
  proven. `tests/jfm_schema_round_trip_test.rs` builds documents from the
  vendored `@atlaskit/adf-schema`, covering every node type and every parent and
  child pair the schema allows, and each must come back with the same content.
  It has no known exceptions. "The same content" is what an
  [unchanged write](specs/jfm.md#unchanged-writes) compares: an empty
  `localId`, an empty `attrs` or `marks`, the order of marks and where text is
  split into text nodes are among what does not count.
- **What JFM has no syntax for is kept as JSON.** It is written as
  `adf-unsupported`, which reads back but is not readable Markdown. This covers
  node types the converter does not recognise, and attributes and fields it
  does not model, which the same test adds to every node and mark type (see
  [Nodes JFM Cannot Hold](specs/jfm.md#nodes-jfm-cannot-hold)). Two shapes of
  `taskList` that the schema allows are kept this way too.
- **A Confluence write checks inline comments.** Comment anchors are written as
  `[anchored text]{annotation-id="…" annotation-type=inlineComment}`, so they
  travel with the text. A write, edit, section edit or version restore that
  would drop the anchor of an open comment is refused unless you allow it to
  detach, and one that moves a highlight to other words warns (see
  [Inline Comments](specs/jfm.md#inline-comments)).
- **A section edit does not convert the rest of the body.** The `patch`
  commands and tools convert only the new content, and send what is outside the
  edit as the ADF that was read. A missing task or decision `localId` is still
  filled in (see [Section Edits](specs/jfm.md#section-edits)), and
  [media Confluence cannot find](specs/jfm.md#media-confluence-cannot-find) is
  rebuilt or refused.
- **A body is checked before it is sent.** jiraiya checks which nodes are inside
  which, how many, and their attributes and marks, against its copy of the ADF
  schema, and refuses a body that breaks it (see
  [ADR-0003](adrs/adr-0003.md) and [ADR-0005](adrs/adr-0005.md)).

### What it does not guarantee

- **Every possible document.** The test generates a sample, not every
  combination of attributes and marks, and it leaves out documents that lack
  attributes Atlassian requires and jiraiya's schema relaxes. Some invalid ADF
  is not kept, such as a string where a number belongs.
- **That what was read can be written.** A mark type that jiraiya's schema does
  not know is kept in the JSON, but a write refuses to send it.
- **The same bytes.** Content is what is compared, not the JSON text.
- **Markdown to ADF and back.** The schema test starts from ADF. Markdown that
  you write by hand may come back spelt differently, and some of what ADF has
  no place for is dropped, with a
  [conversion warning](specs/jfm.md#conversion-warnings) for what that section
  lists.
- **That your edit removed only what you meant.** A write of a whole document
  replaces the body with what the document says. If you delete a `localId`, a
  panel fence or an `adf-unsupported` block, it is gone. jiraiya checks for some
  losses, such as inline comments, but does not merge your document with the
  stored one. `--dry-run` shows what would be sent, without sending it.
- **Every comment, at every moment.** Resolved comments are not reported, and a
  comment added after the check and before the update is still detached.
- **What the server does.** The check before sending is jiraiya's, not
  Atlassian's: it lets node types it does not know through, and the server can
  still refuse a body it passes, or rewrite a body as it saves it. The schema
  test runs offline and does not cover that.

### On real pages

`tests/jfm_corpus_round_trip_test.rs` runs the round trip on a directory of
real ADF bodies (`JIRAIYA_ROUND_TRIP_CORPUS`; ignored without it, since bodies
from a live site can hold account IDs). Run by hand on 2026-12-13 on 190 pages
and blog posts saved from the project's Confluence test site on 2026-12-09, 186
came back identical, four differed only in what an unchanged write sets aside,
none changed in content, and two held a node (a `mediaGroup`, and code-marked
text containing a line break) only as `adf-unsupported` JSON. Most of those
pages are jiraiya's own test pages, so this is server-stored ADF, not a sample
of what people write.

## What JFM is *not* claiming

JFM's value is **not** that language models cannot write ADF. It is that the
document to edit is smaller and reviewable, and that the structure of the ADF
comes from a tested converter.

## See also

- [JFM specification](specs/jfm.md) — the syntax and the full ADF node
  coverage.
- [ADR-0001](adrs/adr-0001.md) — JFM as a Markdown dialect for bidirectional
  ADF interchange.
- [ADR-0008](adrs/adr-0008.md) — the JFM ↔ ADF converter strategy.
- [User guide](user-guide.md) — the commands that read and write JFM.
