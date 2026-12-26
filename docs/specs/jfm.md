# JFM (JIRA-Flavored Markdown) Specification

## Overview

JFM provides bidirectional conversion between Markdown and Atlassian Document
Format (ADF), enabling JIRA Cloud issues and Confluence Cloud pages to be
read, edited, and updated as local markdown files.

For *why* this layer exists — its advantages over editing raw ADF JSON
directly — see [Why JFM?](../why-jfm.md). This document covers the syntax
itself.

## JFM Document Format

A JFM document consists of YAML frontmatter followed by a markdown body,
separated by `---` delimiters. The `type` field in the frontmatter
discriminates between JIRA and Confluence content.

### JIRA Issue

```markdown
---
type: jira
instance: https://myorg.atlassian.net
key: PROJ-123
summary: Issue title here
status: In Progress
issue_type: Story
assignee: Alice Smith
assignee_account_id: 123456:00000000-0000-0000-0000-00000000000a
reporter: Bob Jones
reporter_account_id: 123456:00000000-0000-0000-0000-00000000000b
priority: High
labels:
  - backend
  - auth
digest:
  - issue=https://myorg.atlassian.net/browse/PROJ-123
  - labels=sha256:0123456789abcdef
  - summary=sha256:fedcba9876543210
---

Markdown body content describing the issue.
```

### Confluence Page

```markdown
---
type: confluence
instance: https://myorg.atlassian.net
page_id: "12345"
title: Architecture Overview
space_key: ENG
status: current
version: 7
---

Page body content here.
```

### Confluence Blog Post

A blog post's document is a Confluence document that says
`content_type: blogpost`. It has no `parent_id`, as a blog post has no parent
page, and its `page_id` holds the blog post's ID.

```markdown
---
type: confluence
content_type: blogpost
instance: https://myorg.atlassian.net
page_id: "67890"
title: Release notes
space_key: ENG
status: current
version: 2
---

Blog post body here.
```

### Rendered Views

A rendered view (`confluence read --rendered`, `confluence blog read
--rendered`, or `rendered: true` on the MCP read tools) is a page or blog post
as it shows, with its macros expanded by Confluence. It is **not** a JFM
document and is never written back: its body is readable markdown converted from
Confluence's rendered HTML, not a form of the page's ADF. It may also hold text
that jiraiya generated for what Confluence leaves to the browser (a Jira
issue's summary and status, the pages of a page tree), which says so.

```text
---
type: confluence-rendered
read_only: true
instance: https://myorg.atlassian.net
page_id: '12345'
title: Architecture Overview
space_key: ENG
status: current
version: 7
---

<!-- jiraiya:rendered-read-only: a rendered view, ... -->

Page text, with what its macros show.
```

Everything that takes a body (a write, create, section edit, comment,
description or conversion) refuses a rendered view: input whose frontmatter has
`type: confluence-rendered`, or which has a line starting
`<!-- jiraiya:rendered-read-only` outside its code blocks. To edit the page,
read it without the rendered option.

### JIRA Frontmatter Fields

| Field                 | Required | Description                                                               |
|-----------------------|----------|---------------------------------------------------------------------------|
| `type`                | Yes      | Always `"jira"`                                                           |
| `instance`            | Yes      | Atlassian Cloud instance URL (informational; see note below)              |
| `key`                 | No       | JIRA issue key (e.g., `PROJ-123`). Absent when creating a new issue.      |
| `project`             | No       | Project key (e.g., `PROJ`). Used for issue creation when `key` is absent. |
| `summary`             | Yes      | Issue title/summary                                                       |
| `status`              | No       | Issue status (read-only; change it with a transition)                     |
| `issue_type`          | No       | Issue type (Bug, Story, Task, etc.)                                       |
| `parent`              | No       | Key of the parent issue: a story's epic, or a sub-task's parent           |
| `assignee`            | No       | Assigned user display name                                                |
| `assignee_account_id` | No       | Assigned user's Atlassian account ID                                      |
| `reporter`            | No       | Reporter display name (not looked up on write or create)                  |
| `reporter_account_id` | No       | Reporter's Atlassian account ID                                           |
| `priority`            | No       | Issue priority level                                                      |
| `labels`              | No       | List of issue labels                                                      |
| `digest`              | No       | What each writable field held when read ([below](#stale-documents))       |

Every field above but `type` and `instance`, and each label, reads as it is
written, unquoted too, even where YAML would read a number or a boolean:
`summary: 2024` is `2024`, `labels: [2024, 0x10]` is `2024` and `0x10`, and
`priority: 1.10` is `1.10`.

`jira read` writes each person as a display name followed by their account ID,
which is what `jira write --assignee`, the watcher commands and `jira user get`
take (`jira_write`'s `assignee`, the watcher tools and `jira_user_get` over
MCP). A key is left out when there is no such person, as for an unassigned
issue. A user-valued custom field under `custom_fields:` (a user picker) is a
mapping of the person's `name` and `account_id`; see
[Reading Custom Fields](#reading-custom-fields). It is set by its `account_id`;
see [Setting User Fields](#setting-user-fields).

An account ID given in a document (`assignee_account_id`,
`reporter_account_id`, a user field's `account_id`) is checked before anything
is sent. It must have one of the forms Atlassian accounts use: a number, a
colon and a UUID (`123456:00000000-0000-0000-0000-000000000000`); 24
hexadecimal digits (`0123456789abcdef01234567`); or `qm:` followed by a Jira
Service Management customer's ID (parts of letters, digits and `-`, separated
by `:`). Anything else, such as a display name, is refused with that
description.

### Confluence Frontmatter Fields

| Field          | Required | Description                                                                         |
|----------------|----------|-------------------------------------------------------------------------------------|
| `type`         | Yes      | Always `"confluence"`                                                               |
| `content_type` | No       | `"blogpost"` for a blog post's document; omitted (or `"page"`) for a page           |
| `instance`     | No       | Atlassian instance URL (informational; see note)                                    |
| `page_id`      | No       | Page or blog post ID, a string or an integer. Absent when creating new content      |
| `title`        | No       | Page title. A create needs it here or from `--title` (`title`)                      |
| `space_key`    | No       | Space key (e.g., `ENG`). A create needs it here or from `--space` (`space_key`)     |
| `status`       | No       | Page status (`"current"` or `"draft"`)                                              |
| `version`      | No       | Version the page was read at (for optimistic locking), a number or a numeric string |
| `parent_id`    | No       | Parent page or folder ID, a string or an integer. A blog post has none              |
| `digest`       | No       | A [live doc](#live-docs) only: a fingerprint of its title and body as read          |
| `comment_markers` | No    | Written by `read`: the inline-comment marks the body had (see [Inline Comments](#inline-comments)) |

`read` writes every key that applies, but a Confluence document needs only `type`. A create
takes the space and title from `--space` and `--title` (the `space_key` and
`title` parameters over MCP) when the document leaves them out, and a write does
not check a key that is omitted (see below). IDs may be written unquoted
(`page_id: 12345`), and `version` quoted (`version: '14'`). A `title` or
`space_key` reads as it is written, unquoted too, even where YAML would read a
number or a boolean: `title: 2024` is `2024`, and `title: 1.10` is `1.10`.

A key not in this table is rejected, by a create (dry run included) as by a
write, before anything is sent, and the error suggests the known key it most
likely means: `parent: 42` fails with
``parent (did you mean `parent_id`?)`` rather than creating the page at the
space root.

> **Note on `instance`:** This field records the Atlassian instance URL but is
> **not** used to route requests — the target instance is resolved from
> `--instance <URL>` or `JIRAIYA_INSTANCE` (when given), otherwise from the
> `ATLASSIAN_INSTANCE_URL` environment variable / `settings.json` (see
> [Authentication](#authentication)). A write
> refuses a document that names an issue or page on another site. A create
> refuses a document from another site when it would use the document's parent
> (a Confluence `parent_id`, a JIRA `parent`), and otherwise creates it with a
> warning. A JIRA
> document carries it in the canonical format above (the read → edit → write
> round-trip, and `read` populates it); a Confluence document may leave it out.
> **`jira create` is lenient**: it treats every frontmatter field — `instance`
> included — as optional, filling any gaps from CLI flags, and even accepts a
> body with no frontmatter block at all. `confluence create` and
> `confluence blog create` are lenient the same way.

### Writing a Confluence Document Back

`confluence write`, `confluence edit` and the `confluence_write` MCP tool write
a document's body and title to the page they target; `confluence blog write` and
`confluence_blog_write` do the same for a blog post. The page is read first, and
the rest of the frontmatter is checked against it, so that nothing is dropped
silently.

| Frontmatter    | On write                                                                              |
|----------------|---------------------------------------------------------------------------------------|
| body           | Replaces the page body                                                                |
| `title`        | Applied. An empty one is reported and the current title kept; an omitted one keeps it |
| `page_id`      | Must name the target page, or be removed                                              |
| `instance`     | Must name the target site when the document has a `page_id`; otherwise a warning      |
| `type`         | Must be `confluence`                                                                  |
| `content_type` | Must match the target: `blogpost` only for a blog post (see below)                    |
| `space_key`    | Must be the page's space. Move a page to another space with `confluence move`         |
| `parent_id`    | Must be the page's parent. Move a page with `confluence move`                         |
| `status`       | Must be the page's status (see [Drafts and Trashed Pages](#drafts-and-trashed-pages)) |
| `version`      | Must be the page's current version (see below)                                        |
| `digest`       | Must be that of the title and body the live doc has now (see [Live Docs](#live-docs)) |
| `comment_markers` | Not written; says which missing comment spans to keep (see [Inline Comments](#inline-comments)) |
| any other      | Rejected                                                                              |

A key that is **omitted** is not checked. `instance` is compared by host and
path, so a different scheme, letter case in the host, a trailing slash or a
trailing `/wiki` does not matter.

A document that describes another page, site or content type (`page_id`,
`instance`, `type` or `content_type` differs) is refused. A document with
`content_type: blogpost` is a blog post's; one without it that has a `page_id`
is a page's, so a page's document is not written to a blog post, nor a blog
post's to a page. A document with neither a `page_id` nor a `content_type` may
be written to either. To copy its title and body onto the target anyway, pass
`--allow-mismatch` (`allow_mismatch: true` over MCP). Only
the title and body are then applied, with a warning; if the body carries
`annotation` marks not present on the target, or stored attachment media whose
`collection` does not name `contentId-<targetId>` (or any stored attachment
media from another site), jiraiya warns of those borrowed references as well.
`confluence edit` has no
such override. That does not help when the target's ID is of another kind of
content: `confluence write` given a blog post's ID refuses a blog post's document
by saying the ID is a blog post's and to use `confluence blog write`
(`confluence_blog_write`), and `blog write` does the same for a page's ID, so
the override is offered only for an ID of the kind the command writes. Confluence requires titles to be unique within a space, so change
the `title` when copying a page within one.

#### Page Titles

Confluence refuses two kinds of title, and its error for a long one does not
mention the title, so jiraiya checks both first:

- **Length.** A title may have at most 255 characters, counted in UTF-16 code
  units as Confluence counts them: an emoji counts twice, and spaces at either
  end count. A longer title is rejected before anything is read or sent, by
  `confluence create`, `write`, `edit` and `copy`, the blog post commands, and
  their MCP tools. The limit is the same for a blog post.
- **Uniqueness.** A space holds one page per title among its current and
  archived pages, compared without letter case or surrounding space. Drafts and
  trashed pages hold none. A create of a published page, and a write that
  changes a published page's title, look the title up in the space first and
  name the page that holds it. A draft may take any title, and a page may
  change the case of its own title. A copy is not checked: Confluence numbers
  a copy whose title is taken. Pages and blog posts do not share titles.
- **Publishing and restoring.** Since a draft or a trashed page holds no
  title, another page can take its title in the meantime, and Confluence then
  refuses to make it current: publishing the draft fails, and restoring the
  trashed page fails with an error that does not mention the title.
  `confluence publish` and `confluence restore` (without `--version`), and
  their MCP tools, look the title up first, dry run included, and name the
  page that holds it. Rename the draft, or the page that took the title, first.
  Restoring an old version with its title (`confluence restore --version N
  --restore-title`, MCP `restore_title: true`) can bring back a title another
  page has taken since. Confluence does not refuse that: it restores the
  title, leaving two pages of the space with the same title, a state its other
  writes refuse to reach. jiraiya reads the title the version had and, when it
  differs from the current one, looks it up first in the same way, dry run
  included. Rename the page that took the title first, or restore the version
  without its title.
- **Blog posts, one title a day.** A space holds one blog post per title on
  each publication date, among its current blog posts, compared without letter
  case or surrounding space. A blog post may take the title of one published
  on another date. Drafts and trashed blog posts hold none. The date is the
  day the post was first published in the site's time zone, which its web
  link shows (`/spaces/ENG/blog/2026/11/30/...`), and a rename keeps it. The
  creating user's own time zone plays no part: a user whose profile zone gave
  another date than the site's, before and after the site's midnight, got the
  site's date each time. A write that renames a published blog post looks
  the title up among the blog posts of the post's own date. A create of a
  published blog post dates it today in the site's time zone (`defaultTimeZone`
  of `/wiki/rest/api/settings/systemInfo`) and looks the title up among the
  blog posts of that date. As a date that might be wrong would refuse a post
  Confluence accepts, the create does not check the title when the date is
  uncertain: the site's time zone cannot be read or is not known, or it is
  within 5 minutes of midnight there. The create, and its dry run, then warn
  that the title was not checked, and why.
  Publishing a draft blog post (`confluence blog publish`, MCP
  `confluence_blog_publish`) dates it the same way, on the day it is
  published, and looks the title up among the blog posts of that date, with
  the same rule for an uncertain date; Confluence refuses to publish a draft
  whose title is taken on that date. A trashed blog post keeps its date, so
  restoring it (`confluence blog restore`, MCP `confluence_blog_restore`)
  looks the title up among the blog posts of its own date, and so does
  `--restore-title` (MCP `restore_title: true`) when the version's title
  differs from the current one. jiraiya refuses either restore first, dry run
  included, naming the blog post that holds the title. Confluence refuses a
  restore from the trash onto a taken title with HTTP 409, without naming the
  title (it has also been seen to accept one), and does not refuse
  `--restore-title`: it leaves two blog posts with one title on a date, a
  state a create refuses to reach. A blog post whose link carries no date is
  restored without the check, with a warning. A 409 to a restore from the
  trash, of a page or a blog post, is reported with what it usually means.

#### Drafts and Trashed Pages

A draft is updated as a draft: a write never publishes it. Publish it with
`confluence publish` (`confluence_publish` over MCP), or a draft blog post
with `confluence blog publish` (`confluence_blog_publish`). A draft has only
version 1 until it is published, so its version does not show a change someone
else made to it, and a write made after that change replaces it. A change made
while a command waits is seen by reading the draft again (see
[version conflicts](#version-conflicts)).

A trashed or archived page is not written, and the command fails. Confluence
would answer an update of a trashed page by restoring it and discarding the new
title and body. Restore a trashed page with `confluence restore`
(`confluence_restore` over MCP) first, or a trashed blog post with
`confluence blog restore` (`confluence_blog_restore`), then read it again. A
restored page comes back under the space's home page, wherever it was before.
So if the `parent_id` of a document read before the page was trashed names
another parent, a write of it is refused until the page is moved back
(`confluence move`, MCP `confluence_move`).

#### The Confluence Editor's Draft

Besides its published versions, a published page or blog post has a draft in
the Confluence editor, which holds the changes nobody has published yet. jiraiya
reads and writes only the published content, but Confluence also changes that
draft when content is changed through the API, and unpublished edits can be
lost. On a Confluence Cloud site, with edits typed in the editor and not
published (Confluence documents none of this):

| Change through the API                                                                                   | The editor's draft afterwards                                                                            |
|----------------------------------------------------------------------------------------------------------|----------------------------------------------------------------------------------------------------------|
| First write after the edits                                                                              | The body edits are merged with the written body. The written title replaces an unpublished title change. |
| The next write, with nothing typed in between                                                            | The written title and body: **the edits are lost**.                                                      |
| Version restore, with or without its title                                                               | The restored body: **the body edits are lost**. The title is left as the draft had it.                   |
| Completing a task, adding an inline comment, moving the page, or moving it to the trash and restoring it | The edits are kept.                                                                                      |

So a title restore (`--restore-title`) leaves the old title in the draft, and
publishing from the editor would put it back. An editor session that was open
during the restore was seen to take up the restored title instead.

#### Changes Refused for the Editor's Draft

These changes, which publish a new version of a published page or blog post,
read its draft (`get-draft=true`) first. All but a change of status send a body
over it; what a change of status does to a draft with unpublished edits has not
been observed, so it is held to the same check:

| CLI                                                       | MCP                                                 |
|-----------------------------------------------------------|-----------------------------------------------------|
| `confluence write`, `blog write`                          | `confluence_write`, `confluence_blog_write`         |
| `confluence edit`, `blog edit`                            | none                                                |
| `confluence patch`, `blog patch`                          | `confluence_patch`, `confluence_blog_patch`         |
| `confluence comment reanchor`                             | `confluence_comment_reanchor`                       |
| `confluence restore --version`, `blog restore --version`  | `confluence_restore`, `confluence_blog_restore`     |
| `confluence status set`, `status clear`                   | `confluence_status_set`, `confluence_status_clear`  |
| `confluence set-owner`                                    | `confluence_set_owner`                              |

When the draft's title or body differs from the published one, it may hold
unpublished changes, and the change is refused, dry run included, naming what
differs. Publish or discard those changes in the editor first, or pass
`--overwrite-editor-draft` (`overwrite_editor_draft: true` over MCP) to make
the change anyway, with a warning. `--force` does not skip the check, and
`edit`, which has no such flag, keeps the document to be written with it. A
draft that cannot be read refuses the change too.

The check does not predict whether a particular write would merge the edits or
lose them: a write that merges them is followed by one that does not. For the
same reason, after a write that merged them the draft still differs, and the
next change is refused. A draft that is merely out of date, such as one with
the old title after a title restore, is refused as well, since it cannot be
told from an unpublished edit. A restore without the version's title leaves the
draft's title alone, so only a difference in the body refuses it.

Confluence and its editor change a draft in ways nobody typed, which the
comparison sets aside:

- every `localId`, and the `annotation` marks of inline comments, which a write
  that detaches a comment leaves in the draft;
- the `breakout` mark of the default width, which the editor adds to a page that
  is only opened;
- attributes whose names start `__`, a macro's `_parentId` and
  `_referencedContentId` and its placeholder image, and a `layout` of `default`
  on a table or macro;
- the order of a node's marks, empty `attrs` and `marks`, and the page's URL in
  front of a link to one of its anchors.

Any other difference counts, even one no one made on purpose. A page without a
draft (one published with `confluence publish` has none until it is edited) is
not checked, nor is a draft page or blog post, which a write updates itself, nor
a write skipped as [unchanged](#unchanged-writes).

`write`, `patch` and `restore --version`, and their `blog` forms, and
`set-owner`, read the draft
before asking to confirm, so that no question is asked about a change that is
already refused, and again after a `y`, so that an edit saved while the question
waited refuses the change too. The content is read again with it, so that
content published meanwhile refuses the change (see
[version conflicts](#version-conflicts)), and the
[inline comments](#inline-comments) are checked again. `--force` asks nothing,
so the draft is read once. `comment reanchor` and `edit` check the draft after
their last question. `status clear` reads the status and the draft before its
question and again after a `y`; `status set` asks nothing.
Confluence offers no update conditional on the draft, so an edit saved between
the last read and the update is still not seen.

A live doc is checked the same way, but refused with
[other advice](#live-docs).

After overriding the check, look at the page in the editor before publishing
from there. Confluence was also seen to merge a published change into a draft
that already held it, doubling the edited text.

`confluence publish` and `confluence blog publish` (`confluence_publish` and
`confluence_blog_publish` over MCP) publish only a draft that has never been
published, and refuse a published page or blog post. The API offers no reliable
way to publish a published item's draft:

- no endpoint publishes it, so a client would have to send the draft's title
  and body itself, and Confluence's own v1 "publish draft" request publishes
  the draft's title over the old body;
- the draft cannot be shown to be current. Its version number stays 1, its
  `ncsStepVersion` was seen equal to the page's when the draft was stale and
  higher when it was untouched, and its `createdAt` follows every change. A
  draft that differs from the page looks the same whether it holds real edits
  or a stale title.

#### Live Docs

A live doc (`subtype` `live` in the API) has no Publish or Update button:
Confluence publishes what is typed in its editor by itself. jiraiya reads and
writes one as it does a page. On a Confluence Cloud site (Confluence documents
none of this):

- Published content caught up with the draft about 30 seconds after an edit.
  Until then the two differ, and a change is
  [refused](#changes-refused-for-the-editors-draft), saying to wait, as there is
  nothing to publish or discard by hand.
- Publishing those edits often made no new version: a live doc edited for some
  minutes stayed at version 1, the only entry in its history. The first
  publication after a version made through the API (a copy is made so) did make
  one, with the message `Autosaved`, which later publications changed in place.
  So [the version check](#version-conflicts) cannot be relied on to see edits
  made in a live doc's editor, and jiraiya compares what the live doc holds
  (below). After the refusal above, `edit` accepts nothing more: run it again,
  and copy your changes from the document it kept.
- A write through the API made a new version, as for a page.
- After `restore --version --restore-title`, the draft kept the newer title and
  still differed minutes later: waiting does not clear such a draft.
  `--overwrite-editor-draft` writes over it.
- The check sees typed text only once the editor has saved it in the draft,
  which follows late, whatever the editor's "Saved" says. After a pause the
  draft usually had it within ten seconds, once not yet after 13; during half a
  minute of typing without a pause (scripted into the editor, a few characters
  every half second) it was not saved at all. Once, for three to four minutes, the editor showed a table cell's text and "Saved" while the
  draft and the published body both held only its first letter, and a write dry
  run passed; the draft got the rest with the next edit. Ten later bursts typed
  into table cells all reached it.

##### Changes While a Live Doc Is Edited

What happened to text typed in the editor and not yet published when a change
was sent through jiraiya, on the same site, each seen once to a few times:

| Change sent                                                             | The unpublished text                                         |
|-------------------------------------------------------------------------|--------------------------------------------------------------|
| A write before the draft had the text, which the check passes           | Kept: the editor merged it, in a rewritten paragraph too     |
| A write with `--overwrite-editor-draft`, the text in the draft          | Kept: merged                                                 |
| A second such write, seconds after the first                            | **Lost**: gone from the editor, and in no version            |
| `restore --version` before the draft had the text, which passes         | **Lost** at once: gone from the editor, and in no version    |
| `restore --version --overwrite-editor-draft`, the text in the draft     | **Lost** at once: gone from the editor, and in no version    |
| `delete` (to the trash), then `restore` from the trash                  | Kept: it was published while the doc was in the trash        |

Without the override, the check refused a change once the draft had the text,
and so refused a second write after a first one had merged it. No check can
refuse a restore sent while someone types, as the draft then still matches the
published body. So every `restore --version` of a live doc warns, dry run
included, as does `confluence_restore`: make sure nobody is typing in it. So
does every change of a live doc's owner (`confluence set-owner`,
`confluence_set_owner`), which sends its body back.

Closing the doc soon after typing:

- About ten seconds after, the tab closed without asking, and the text was still
  published about half a minute after it was typed.
- Two to three seconds after, the editor asked to confirm leaving. What leaving
  then does was not tried.
- Within about a second, the tab closed without asking and the text was lost:
  half an hour later neither the published body nor the draft held it, and the
  reopened editor did not show it.

Since no version tells that a live doc was edited, a change is also held to what
it held when it was read:

- A read of a live doc gives a `digest` in its frontmatter, taken over the title
  and the ADF body as read. A write of such a document (`write`,
  `confluence_write`, dry run included) is refused when
  the live doc has another title or body now, although at the `version` read.
  Read it again and reapply the change, or overwrite what it holds with
  `--ignore-version` (`ignore_version: true`); `--force` does not. A document
  with a `version` but no `digest`, as an earlier version of jiraiya read it or
  with the line removed, cannot be checked: it is written with a warning. The
  `digest` is not meant to be written by hand, and other content has none.
- A [section read](#section-reads) of a live doc gives a `digest` of the
  section's body, and a replace of the section with it is refused when the
  section holds something else now. A read of an
  [older version](#older-versions), of the whole doc or of a section, gives no
  `digest`.
- After a `y`, `write` and `patch` read the live doc again and refuse when its
  title or body has changed since the question. `edit` does the same after the
  editor, for the title or body the edit replaces, and accepting again cannot
  succeed.
- `restore --version` does the same for the body, and for the title when
  `--restore-title` brings one back. `delete --purge` refuses when the body has
  changed since the question, as well as the title.

Bodies are compared as the [editor-draft check](#changes-refused-for-the-editors-draft)
compares them, so what Confluence and its editor change by themselves, and the
highlight of an inline comment, are no edit; inline comments keep their own
check. A difference of any other kind refuses the change, even one nobody typed.

This sees what Confluence has published by the time of the last read before the
change. It is no conditional update: edits published between that read and the
request are still replaced. Edits not yet published are for the editor-draft
check, which does not see them at once (see
[changes while a live doc is edited](#changes-while-a-live-doc-is-edited)). With
`--force`, and over MCP, nothing is asked, so only a `digest` ties a change to
an earlier reading: a document written as markdown without frontmatter or as ADF
has none, and neither does a restore.
Avoid changing a live doc that someone is editing.

After text typed in the editor was published at the same version, a write of the
document read before it was refused for its `digest`, dry run and `--force`
included; sent with `--ignore-version`, it replaced the text, which restoring
the version before that write brought back. `write`, `patch`,
`restore --version` and `edit` refused the same way when the text was published
while their question or editor was open. That `delete --purge` does has not been
tried with an edit made in the editor.

#### Unchanged Writes

Confluence can store an update whose body and title are the page's own as a new
version, and tell the page's watchers about it. So a write of a document with
the page's (or blog post's) current title and body sends no update: `confluence
write` and `confluence blog write` print `No changes detected` and exit
successfully, and the `confluence_write` and `confluence_blog_write` MCP tools
return the same message. A dry run reports it in place of the request; over MCP
that is YAML with `outcome: no changes`, `changed: false` and the message under
`detail`.
`--allow-unchanged` (`allow_unchanged: true` over MCP) sends the update anyway,
and so does a version message (`--message`, `version_message`), which needs a
version to go in, except on a draft. A skipped write omits warnings about
changes it did not make (such as overwriting a newer version or live-doc edits,
applying a mismatched document, rewriting body features, or unlinking media
under `--unlink-media`; see
[Media Confluence Cannot Find](#media-confluence-cannot-find)), while still
warning about an empty title, a mismatched `instance` without a `page_id`, or a
version message on a draft.

The document's frontmatter is checked first, so a document that describes
another page, or asks for a change a write cannot make, is still refused. The
body is compared as ADF with the page's stored body, so a document read and
written back counts as unchanged however its markdown is spelt. The comparison
sets aside only what Confluence keeps for itself and JFM does not carry, on
each node and mark: attributes whose names start `__`, a macro's `_parentId`, a
`localId` that is empty, `null` or all zeros (and any other `null` attribute),
an empty `attrs` or `marks`, and the order of a node's marks. Any other
difference is a change and is written, a real `localId` included; attribute
values such as a macro's `parameters` are compared exactly, as JFM carries
them word for word.

`confluence edit` and `blog edit` do the same with an accepted document, and
print `No changes detected`. A body also counts as unchanged there when it
converts to the same ADF as the markdown the editor was given, whether or not
that markdown converts back to the stored body: respelling it writes nothing,
and with a new title the stored body is sent as it was read. When there is
nothing to write, none of the checks of a write apply, so the edit is not
refused for the editor's draft, for media Confluence cannot find or for a
version published while the editor was open. The frontmatter is still checked.

An edit is not done with while part of it is not applied, as the document is
then the only copy of that part. Part of it is not applied when:

- its body converts with a warning that the markdown the editor was given does
  not (an image title added, say);
- its body has a link that Confluence will change, or a link title it will not
  store (see [Links](#links)), a [table cell border](#cell-borders) or an
  [inline file border](#border-mark-on-media) it will not store, or
  [media](#mediainline) it will rewrite, and the markdown the editor was given
  has no such warning. A
  [relative address of a space, page or blog
  post](#relative-addresses-of-spaces-pages-and-blog-posts) that is stored in
  full and goes where it did is warned of, but applied;
- its title was emptied, which keeps the current one.

When there is then nothing to write, the edit reports that nothing was written
and keeps the document. When the rest is written, the edit reports the update,
keeps the document, ends without returning to the menu and exits with an error
that says what is missing: run `edit` again and copy it from the document. An
edit also keeps the document when Confluence accepts its update without making
a new version (see the end of this section).

An edit has no `--allow-unchanged`. To send an unchanged body anyway, write it
back as ADF, which does not convert it through JFM: `confluence read ID --format
adf --out-file body.json`, then `confluence write ID body.json --format adf
--allow-unchanged` (`blog read` and `blog write` for a blog post).

Sending an update does not promise a version. Confluence may accept one that
changes nothing it stores and keep the version it has: seen with pages and blog
posts of headings and paragraphs, while a page with a panel, a task list and an
expand got new versions. A draft stays at version 1 either way. When
Confluence's answer to a write, `edit` or [section edit](#section-edits) names
the version that was there before, jiraiya says that no new version was made
and which one the page or blog post is still at, in place of reporting an
update; the `*_patch` tools then reply `updated: false` with that `version` and
a warning.

#### Older Versions

A document read with `confluence read --version` says `status: historical`.
That describes the version it was read from, so a write ignores it and leaves
the version check to refuse the document. Add `--ignore-version` to write the
older body and title back. `confluence restore --version` restores an older
version on the server instead, keeping its body exactly rather than converting
it to JFM and back.

#### Version Conflicts

`version` is an optimistic lock. A document read at version 3 is written only
while the page is still at version 3; once someone else has changed the page,
the write fails with a version conflict and nothing is sent. Read the page
again and reapply the change, or overwrite the newer version with
`--ignore-version` (`ignore_version: true` over MCP). `--force` only skips the
confirmation prompt and does not override a conflict.

An edit made in the editor of a [live doc](#live-docs) can be published without
a new version, so no version conflict shows it. A live doc is told apart
by its title and body instead, as described there.

A write that creates a new version leaves the document behind it, so it has to be
read again before it can be written a second time. A write that makes none (see
[Unchanged Writes](#unchanged-writes)) leaves the document current.

The update is also conditional on the version the write was planned against, so
a version published between the check and the update (while a confirmation
prompt or the `edit` editor is open, for instance) is rejected too. `confluence
comment reanchor` applies the same condition to the page or blog post it read.
Without a `version` line, and for markdown or ADF input, only this last
condition applies: the write replaces whatever version is current.

A draft stays at version 1 however often it is saved, and publishing it leaves
it there, so its version shows neither. After a `y`, `write`, `patch` and
`publish`, and their `blog` forms, read a draft again, and refuse when it has
been published or its title or body has changed since the question. `edit` and
`blog edit` do the same after the editor, for the title or body the edit
replaces. No flag sends the change anyway: look at the draft, and make the
change again. `publish` also looks its title up again, and a `restore` from the
trash checks after its `y` that the content is still in the trash and its title
still free. Confluence offers no update conditional on a draft, so a save
between that read and the update is still replaced. With `--force`, and over
MCP, nothing is asked and nothing is read again.

`confluence restore --version` and `confluence blog restore --version` send no
version, so Confluence would restore over content published since. After a `y`
jiraiya reads the page or blog post again, and refuses the restore when it is
no longer at the version the question named, or when the title that
`--restore-title` brings back has been taken meanwhile. No flag restores
anyway: run the restore again, and the question names the new version. With
`--force`, and over MCP, nothing is asked, and the restore applies to whatever
version is current when Confluence receives it.

Markdown without frontmatter (MCP only) and ADF input carry no metadata: only
the body is written. A dry run reads the page, and the space's titles when the
title changes, and reports the same errors as the write; without credentials it
only checks the input.

#### Media Confluence Cannot Find

When Confluence cannot find the attachment an image or an inline file names
(the attachment is in the trash, has been deleted, or is on a page the reader
cannot view), it reads the media as `id=UNKNOWN_MEDIA_ID` with an empty
`collection`:

```markdown
See :media-inline[]{id=UNKNOWN_MEDIA_ID collection=} here.

![](){type=file id=UNKNOWN_MEDIA_ID collection=}
```

Nothing in that says which attachment it was, and writing it back as ADF makes
Confluence store the media as `<ri:attachment ri:filename="UNKNOWN_ATTACHMENT">`:
the reference is lost, so restoring the attachment no longer brings the media
back.

On an update of an existing page or blog post (`confluence write`, `confluence
blog write`, `confluence edit`, `confluence blog edit`, `confluence patch`,
`confluence blog patch`, `confluence comment reanchor`, and their MCP tools),
jiraiya therefore reads the content's XHTML storage format
(`?body-format=storage`) when the body to be written holds `id=UNKNOWN_MEDIA_ID`,
pairs the current ADF's stored-file media in document order with the
`<ri:attachment>` elements in storage (verifying `__fileName` where present),
and matches the written body's `id=UNKNOWN_MEDIA_ID` nodes as a unique
order-preserving subsequence of the content's unresolved media. When every
unknown node matches, an unchanged write is skipped as usual, an online dry run
validates the match without writing, and a write that sends converts the new ADF
to storage format (`POST /wiki/rest/api/contentbody/convert/async/storage`),
splices each original `<ri:attachment>` back in — same-page and cross-page
(`<ri:page>`, `<ri:blog-post>`, `<ri:content-entity>`) alike — and updates the
page or blog post as `storage`, so restoring the attachment later brings the
media back.

Any `id=UNKNOWN_MEDIA_ID` node that cannot be matched this way — one copied from
another page, duplicated, edited in its media attributes or `__fileName`, paired
with a stored `UNKNOWN_ATTACHMENT`, kept as an ambiguous subset of two or more
unresolved media that read alike in JFM while naming different attachments in
storage, or checked in an offline `--dry-run` without credentials — is refused,
dry run included, naming the media. Restore the attachment (from the space's
trash) and read the page again, or remove the media from the document.
`--unlink-media` (`unlink_media: true` over MCP) writes the ADF body anyway,
with a warning, storing unmatched media as `UNKNOWN_ATTACHMENT`. `confluence
edit` has no such flag: quit, and write the kept document with `confluence write
--unlink-media`. Publishing a draft (`confluence publish`, `confluence blog
publish` and their MCP tools), which sends the draft's body as read, and
`confluence set-owner` (`confluence_set_owner`), which sends a page's body back,
still refuse unknown media, with no flag to send it anyway: restore the
attachment, or write the draft or page with the media removed from the document,
which keeps a draft a draft. Writing it with `--unlink-media` does not help: the
draft or page still reads as unknown media, so it would still be refused, and
the write loses the reference that restoring the attachment needs. A draft
created with `--unlink-media` from another page's media instead shows it once
files of those names are uploaded to the draft (see
[Media on a New Page or Blog Post](#media-on-a-new-page-or-blog-post)).

A create is checked too (`confluence create`, `confluence blog create` and their
MCP tools, dry runs included), since Confluence stores such media in the new
page or blog post the same way, as a broken reference that restoring the
attachment does not repair. Remove the media from the document; a file the new
page should show can be uploaded to it once it exists, and added with a write.
`--unlink-media` (`unlink_media: true` over MCP) creates it anyway, with a
warning. A create from a template (`create --template`, `template_id`) checks the
template body once it is read, before anything is created. A create also refuses
media that reads healthy elsewhere: see
[Media on a New Page or Blog Post](#media-on-a-new-page-or-blog-post).

A comment body is checked too (`confluence comment add`, `add-inline`, `reply`
and `edit`, and their MCP tools), before any request, since Confluence stores
such media in a comment the same way. A new comment or reply would hold a broken
reference: restore the attachment, if it is one of the page commented on, and
read the body again, or remove the media. An edit would lose the reference the
comment has: restore the attachment and read the comment again (`comment list`,
or `comment replies` for a reply), or remove the media. `--unlink-media`
(`unlink_media: true` over MCP) sends the body anyway, with a warning. `confluence comment resolve` and `reopen` change only the status
and send no body, so a comment's media stay as they are.

A raw ADF body (`--format adf`) is checked the same way: on a write to an
existing page or blog post, each `id=UNKNOWN_MEDIA_ID` node's `__fileName` (when
present) must match its paired `<ri:attachment>` in storage format, and the
original `<ri:attachment>` is rebuilt on send. When `--unlink-media` sends a raw
ADF node that carries `__fileName` directly as ADF instead, Confluence keeps
that name by itself as an attachment of the page written or created (for a
comment, the page commented on) — dropping any cross-page `<ri:page>` or
`<ri:blog-post>` target and creating an empty (0-byte) attachment of that name
on the page (`attachment upload` then refuses the taken name, while `attachment
update` on that empty attachment replaces its binary). A `__fileName` of
`UNKNOWN_ATTACHMENT`, which a comment can read back once the reference is lost,
names no file, and the refusal does not give it as a name.

#### Media on a New Page or Blog Post

An image or inline file that shows a stored file names it by file ID, and the
page it is attached to in `collection`:

```markdown
![](){type=file id=UUID collection=contentId-12345678}
```

A page or blog post that is being created has no attachments yet, and Confluence
Cloud keeps such media on a create by file name alone, as an attachment of the
new content, whatever the `collection` says. So a create from another page's read
would leave every one of them reading as `id=UNKNOWN_MEDIA_ID`. `confluence
create`, `confluence blog create` and their MCP tools, dry runs and creates from
a template included, therefore refuse any `media` of type `file` or `link`, and
any `mediaInline` but an `external` one, naming each and the content its
`collection` names. External media (`![alt](https://…)`) is sent as it is.

There are two ways to keep the media:

- Remove them from the document, create it, and add them with `confluence write`.
  A write to a page that exists keeps a link to the attachment where it is (the
  new page has no copy, so the media is lost if that attachment goes, and shows
  only to those who can view its page).
- Create with `--unlink-media` (`unlink_media: true` over MCP), then upload to
  the new page a file of the same name as each. The media then show, as the new
  page's own attachments. `confluence attachment list` on the page they came
  from, with `-o yaml`, gives the name for each `file_id`. A downloaded file
  can be named otherwise (on Windows, for one), so then give the name with
  `--filename` (`filename` over MCP). A page holds one attachment per name, so
  two files of one name would both show the one uploaded. This works for a draft
  too.

Only a Confluence attachment can be linked or listed so. For another file, such
as a Jira attachment's media, upload it to the new page once that exists, and
write the media of that upload.

A write, and a comment, keep such a link, so neither is refused.

#### Inline Comments

An inline comment is anchored to the text that bears its `annotation` mark,
written in JFM as an `annotation-id` span (see
[Annotation](#annotation-inline-comments)). A write replaces the whole body, so
a body without a comment's span detaches the comment. Confluence keeps it open,
but it highlights nothing on the page, and nobody is told. This happens both
when the commented text is deleted and when only the span is left out, as in a
hand-written body. A span kept around reworded text keeps its comment attached,
and Confluence takes the new words as the comment's highlight.

So before a write, jiraiya compares the `annotation` marks of the page's
current body with those of the new body:

- When the new body drops the mark of an open (or reopened) inline comment, the
  write is refused, dry run included. The refusal names each comment and the
  text it highlights. `--detach-comments` (`detach_comments: true` over MCP)
  writes it anyway, with a warning naming the comments it detaches.
  `--force` only skips the confirmation prompt and does not detach comments.
  `confluence edit` has no such flag: quit, and write the kept document with
  `confluence write --detach-comments`.
- When a kept mark covers different text, the write warns which comment will
  highlight which words.

A span can also outlast its comment. Cloud keeps the mark in the body when an
inline comment is deleted: page view no longer highlights the text, but a read
still shows the span. Writing the body without its `annotation-id` removes the
mark and is not refused.

##### Comments made after a read

An inline comment adds its mark to the current version without making a new
version, so a document read before the comment lacks its span, and nothing
about the `version` says so. `read` therefore lists in `comment_markers` the
`annotation-id`s of the body it returned, including an empty list when there
were none:

```yaml
comment_markers:
- 1a2b3c4d-0000-4000-8000-000000000000
```

A write, `push` and `edit` then tell two missing spans apart:

- A mark **in** the list was in the document and has been removed from it. The
  write is refused, as above.
- A mark **not** in the list was added to the page after the read. It is put
  back on the same text, and the write says so, only where that is certain.
  Otherwise the write is refused, as above.

"Certain" means all of this, for each paragraph, heading or other line of text
bearing the mark:

- it reads the same in the new body as on the page, and is the only line that
  reads so in either;
- it is inside the same kinds of block, under the same headings, and in the same
  list item, task, expand (by title) and panel (by type);
- in a table, its whole row and the table's first row read the same;
- "reads the same" covers more than the words: where a link leads, a status
  colour, the file of an image, and what a mention, date, card or macro refers
  to (a macro's parameters, not what Confluence records about it);
- the lines before it and after it read the same, going each way up to the
  nearest line that is the only one of its kind. An empty or repeated line does
  not say where the text is, so the comparison goes on past it. The start and
  end of the document match only each other.

A mark in a code block, or on anything but text, such as an image, is never put
back. So rewording the line, or a line next to it, means reading the page again.

The refusal of a new comment says to read the page again. Do that rather than
adding the span by hand: a span added by hand is not in `comment_markers`, so
removing it later puts it back instead of being refused.

Formatting changes, and changes further off, do not stop a mark being put
back. A write whose only difference from the page is a span that is put back
changes nothing, and is skipped as unchanged.

The list is used only for the page or blog post the document was read from: its
`page_id` must name the target, and its `instance`, when present, the target's
site. Without a list (a document written by hand, raw markdown, raw ADF, or one
read by an earlier jiraiya) every missing mark is treated as removed. Do not
edit the list: an ID taken out of it has its span put back. An earlier jiraiya
refuses a document holding the key; remove the line to write the document with
one.

`patch` edits the page's current body, which has the marks, and reads no list:
new section content, including a section read before the comment, that lacks a
span is refused. `push` does not read the page again after its confirmation
prompt, so a comment added while it waits is still detached.

Resolved comments, and comments the current body already lacks a mark for,
are not reported. The page's inline comments are listed only when a mark is
dropped or covers other text, so a write that keeps every span costs no extra
request. A detached comment can be attached again: write its span back, or move
it with `confluence comment reanchor`.

Restoring an earlier version (`confluence restore --version N`,
`confluence_restore` with `version` over MCP) detaches comments in the same way:
Confluence puts back the version's body as it stored it, and a comment whose
span that body lacks is left open and attached to no text, even when the
version has the commented words. An inline comment adds its span to the stored
body of the version that is current when it is made, without making a new
version, so restoring that version, or a later one that kept the span, keeps
the comment attached. jiraiya compares the current body's marks with those of
the version to restore, and refuses, warns and lists as for a write;
`--detach-comments` (`detach_comments: true`) restores anyway. The version's
body is read only when the current body has an `annotation` mark.

As an inline comment makes no new version, no version conflict shows one added
after the check. So `write`, `patch` and `restore --version`, and their `blog`
forms, compare the marks again after a `y`, with the body as it is then, and a
comment added while the question waited refuses the change too, unless
`--detach-comments` was given or `write` can put its mark back; a warning not
shown before the question is shown then. `confluence edit` compares them when it applies your document, with the
body as it is then rather than as the editor was given it; an edit of the title
alone sends that body, and so keeps the comment. Confluence offers no
update conditional on comments, so one added between that read and the update
is still detached.

### Reading Custom Fields

`jira read --fields "Due date,customfield_10016"` adds the listed fields to the
document, and `--all-fields` adds every field that has a value. Rich-text values
become sections after the description; the rest go in `custom_fields:`, keyed by
field name, or by ID when several fields share a name: two the issue holds, or a
custom field whose name the site gives another field in the same place (another
field of the whole site, or of the same team-managed project), whether or not
the issue holds it. Keyed by name, a create from the document could put the
value into that other field. To tell, such a read also reads the site's field
list; when it cannot, it warns and keys by name. An option reads as its
value (a cascading select with a child as `{value, child}`), a user as their
display name and account ID (below), an issue (an
issue-link field) as its key, and each component or version in a list as its
name (below). The parent is always read, as the `parent` frontmatter key, and
never appears in `custom_fields:`.

Components, Fix versions, Affects versions and multi-version pickers read as
lists of names. An archived version keeps its ID beside its name, since the
screen that is written to may leave it out. A name of digits only reads as
`{name: ...}`, so that it is not taken for an ID:

```yaml
custom_fields:
  Components:
  - Backend
  - name: '2024'
  Fix versions:
  - name: '0.9'              # archived
    id: '10100'
  - '1.0'
```

A document read before these lists gave names holds each whole object (`self`,
`id`, `name`, ...). It is still taken on a write and a create.

A user picker reads as a mapping of the person's display name (`name`) and
account ID (`account_id`), and a multi-user picker as a list of them:

```yaml
custom_fields:
  Reviewer:
    name: Alice Example
    account_id: 123456:00000000-0000-0000-0000-00000000000a
  Approvers:
  - name: Bob Example
    account_id: 123456:00000000-0000-0000-0000-00000000000b
```

A user Jira gives no account ID for (a Server or Data Center user) reads as the
display name alone. A document read before account IDs were given has display
names only, and still writes back unchanged.

A name is matched against the site's field names, exactly before ignoring case.
A name that matches several fields, or none, is an error; pass the ID instead.

The document can be written back as it is: values that have not changed are not
sent, including those of read-only fields such as comments. A components or
versions list is unchanged when it names what the issue holds: in another order,
by IDs, or as an older read wrote it. A user value with an
`account_id` is compared by that ID alone, and its `name` is ignored, so a display
name that changed in Jira since the read is not a change. Text alone (see
[Setting User Fields](#setting-user-fields)) matches the account ID or the
display name, and a mapping without an `account_id` is compared by display
name. Keep a read's quotes around an all-digit `account_id`. A user value that
does change is set by its account ID; see below.

### Quoting Numbers in Field Values

YAML and JSON read an unquoted decimal as a number, not as the text written:
`2.10` becomes `2.1`, which may name another version. So where a custom field
takes text or a name, a decimal is refused before anything is sent, with a
request to quote it:

- components, versions and version pickers: a name, an ID, or a mapping's
  `name` or `id`;
- options, cascading selects, radio buttons, labels and other lists of strings;
- text fields and time tracking estimates;
- the `key` or `id` of a parent or issue-link mapping.

This holds in a document's `custom_fields:`, in the MCP field maps
(`jira_edit`'s `fields`, and the `custom_fields` of `jira_create`,
`jira_transition` and `jira_clone`), and in a list or mapping written as text,
as in `--set-field "Fix versions=[2.10]"`. Write `'2.10'`, or `"2.10"` in JSON.
Text outside brackets and braces (`--set-field "Fix versions=2.10"`) is already
text. A number field takes a decimal as a number. The other frontmatter keys,
`labels:` among them, read as written
([above](#jira-frontmatter-fields)).

A whole number stands for its digits wherever text or a name is taken: a text
field is sent `Code: 2024` as `"2024"` (Jira refuses a number there), and an
issue that holds the text `2024` is not written to. The same holds for unquoted
`true` and `false` in single-line text fields, options, labels and other lists
of strings. A rich-text field takes neither a number nor a boolean.

In `custom_fields:`, and in a list or mapping written as text, a whole number or
boolean that YAML would read as something else than what is written is kept as
written: `0x10` is the text `0x10`, not 16, and so are `0o17`, `0b11`, `+5`,
`-0`, `True` and `FALSE`. A component, version, option or label is looked for,
or sent, under that name. A number field takes `+5` as 5, and refuses `0x10`, as
it does for `--set-field "Story Points=0x10"`. A raw ADF document is read as
YAML throughout.

A component or version, or a mapping's `name` or `id`, refuses unquoted `true`
and `false`. Quote them there, and in rich text, where those words are meant.

### Naming Each Field Once

A field can be given by its display name or by its ID, but only once. Two
entries, or an entry and a body section, that name one field are refused before
anything is sent, with both named: in a document, in `--set-field` values and in
the MCP field maps. So is one name given to `--set-field` twice, whatever the
values. On a write this includes an entry that matches the issue,
since the other would be sent in its place. An explicit value (below) replaces
every document value of its field, and two document values that both match the
issue send nothing.

### Setting User Fields

A user-valued custom field is set by account ID, in a document written back
(`jira write`, `jira_write`) or created from (`jira create`, `jira_create`), and
with `--set-field` or the MCP field maps (`jira_edit`'s `fields`, `jira_create`'s
and `jira_transition`'s `custom_fields`). A user picker is sent as
`{"accountId": ...}`, and a multi-user picker as a list of those. The ID comes
from any of these:

- the `account_id` of a mapping, as a read writes it (its `name` is ignored), or
  Jira's own `accountId`;
- the ID alone: `Reviewer: 123456:00000000-0000-0000-0000-00000000000a`, or
  `--set-field "Reviewer=123456:00000000-0000-0000-0000-00000000000a"`;
- for a multi-user picker, a list of either, or IDs separated by commas
  (`--set-field "Approvers=<id>,<id>"`). A single user is a list of one.

```yaml
custom_fields:
  Reviewer:
    name: Bob Example        # ignored; the account ID decides
    account_id: 123456:00000000-0000-0000-0000-00000000000b
  Approvers:
  - 123456:00000000-0000-0000-0000-00000000000a
  - 123456:00000000-0000-0000-0000-00000000000b
```

Find an account ID with `jira user search` (MCP: `jira_user_search`). An ID is
checked before anything is sent, as `assignee_account_id` is (see
[JIRA Frontmatter Fields](#jira-frontmatter-fields) for the forms), and a
number is never one. A user is never looked up by display name. A value that gives no account ID (a display name, or a mapping with a
`name` and no `account_id`) is refused. From `--set-field` or an MCP field map
that is an error. From a document it is skipped with a warning, so a document
read before account IDs were given, whose names went stale, still writes the
rest. `null` or an empty value clears the field (an empty list for a
multi-user picker).

The assignee and reporter are not set this way: use `assignee_account_id`,
`--assignee` and `--reporter`.

With a personal access token (Jira Server or Data Center), which names users by
user name, documents cannot be written yet. `jira transition execute
--set-field` (MCP: `jira_transition` `custom_fields`) sets these fields there by
user name, sent as `{"name": ...}`: give the name, or a mapping with `name`, and
for a multi-user picker a list, or names separated by commas. A name that holds
a comma goes in a list, quoted. A user name has no shape to check, so Jira
decides whether there is such a user.

### Setting Version Pickers

A single version picker custom field is set by a version's name or ID, in a
document written back or created from, and with `--set-field` or the MCP field
maps. The value is looked up among the versions the screen (edit, create or
transition) offers: by ID, then by exact name, then by name in any case. It is
sent as `{"id": ...}`. The value can be:

- a name or an ID: `Target version: '2.0'`, or
  `--set-field "Target version=10201"`;
- a mapping with an `id` or a `name`. A read gives the whole version (`self`,
  `id`, `name`, `released`, ...). Its `name` decides when the screen lists that
  name, so editing the name changes the version, and a document read in another
  project names the version of the same name. Otherwise its `id` decides, as
  for a version renamed since the read. A mapping with a `name` alone is looked
  up by name only.

```yaml
custom_fields:
  Target version: '2.0'      # quoted: an unquoted decimal is refused
  Found in:
    id: '10200'
```

A name the screen does not list is refused before anything is sent, with the
versions it does list. Two versions of the same name need the ID. A screen can
leave out archived versions, so an all-digit ID it does not list (as text, a
number or an `id`) is looked for among all the project's versions, and sent as
written for Jira to judge when it is one of them. One that is not, such as
another project's, is refused before the write, in a dry run too, since Jira
refuses it. If the project's versions cannot be read, the ID is sent as written,
with a warning.

Jira takes an archived version in a version picker, on a create, an edit and a
bulk edit, and the create and edit screens seen (Cloud) list it for one, so its
name works too. Fix versions and Affects versions are
[different](#archived-versions).

`null` or an empty value clears the field. A multi-version picker takes a list of
versions, as the Fix versions field does
([below](#setting-components-and-versions)).

### Setting Components and Versions

Components, Fix versions, Affects versions and multi-version pickers are lists,
in a document written back or created from, and with `--set-field` or the MCP
field maps. Each element is looked up on its own as a
[version picker](#setting-version-pickers)'s value is, among the components or
versions the screen offers, and the list is sent as `[{"id": ...}, ...]`. An
element can be a name, an ID, or a mapping with an `id` or a `name`, such as an
archived version as a read gives it, or the whole object from an older read.

```yaml
custom_fields:
  Components: [Backend, '10002']
```

```bash
jiraiya jira write PROJ-123 --no-content --set-field "Fix versions=1.0,2.0"
```

The list replaces the field's values; `[]`, `null` or an empty value empties it.
A name the screen does not list is refused before anything is sent, unless an
edit names an [archived version](#archived-versions) the issue holds there. For Fix
versions and Affects versions, the refusal of an archived version's name says
that it is archived. A
name two of them share is refused too, as is an empty element. When the screen
lists none at all, only IDs are taken. An ID the screen does not list is checked
against all the project's components or versions, as a
[version picker](#setting-version-pickers)'s is.

A document created in another project names that project's components and
versions of the same names; remove the ones it lacks. An element with an `id`
beside a name the screen does not list (an archived version, or an older read)
goes by that ID, which is refused before the create if it is none of the
project's, or is [archived](#archived-versions) in Fix versions or Affects
versions.
`jira clone --project` gives names alone, so it refuses such a clone before
creating anything.

#### Archived Versions

Jira's screens list no archived version for Fix versions or Affects versions. An
edit can name one the issue already holds in the field: when the screen refuses a
value there, the issue is read and the archived versions it holds are looked up
by name too. Otherwise one is given by its ID, which a read gives beside the name
(a name made of digits is read as an ID, so give that one as a `{name: ...}`
mapping). Naming any other archived version there, on a create, a clone or an
edit, is refused, and the project's versions are read so that the refusal can say
it is archived. What can be done with an archived version, as seen on Jira Cloud:

| Write                                       | Jira                              | jiraiya, in a dry run too     |
|---------------------------------------------|-----------------------------------|-------------------------------|
| A new issue (create, clone) holding one     | Refuses it                        | Refuses it before the create  |
| An edit that adds one                       | Refuses it                        | Refuses it before the write   |
| An edit whose list keeps one the field has  | Takes it, with the other changes  | Sends it                      |
| An edit whose list leaves out one it has    | Reports success, and keeps it     | Sends it, with a warning      |

So a document read from an issue that holds one writes back, but a create from
it, or a clone, needs the field without that version
(`--set-field "Fix versions=..."`). To add or remove one, restore it first with
`jira version unarchive` (MCP: `jira_version_unarchive`). To tell what an edit
does, the issue is read whenever it sets either field; if it cannot be read, the
list is sent as written, with a warning. What Jira does with an archived version
on a transition screen or in a multi-version picker has not been seen: it is
sent as written, as are the raw `fields` of MCP `jira_write`. A bulk edit
refuses an archived version named for either field, even to remove it. One
written as Jira's `editedFieldsInput` (`--edits`, MCP `edits`) is refused an
archived version it sets or adds, or removes from issues of which none holds it,
and some component and version
[IDs that are not the project's](../user-guide.md#ids-in-raw-bulk-edits), once
the first issue's project and its versions or components are read, and the
issues for a removal; if they cannot be, it is sent as written, with a
warning. On a single version picker it is also refused a `REMOVE`, and a
`REMOVE_ALL` that lists a version, which Jira does
[not carry out as a removal](../user-guide.md#removals-from-a-single-version-picker).
A bulk edit that sets, clears
or removes either field warns of the archived versions the issues
[keep](../user-guide.md#moving-issues-and-bulk-changes).

### Writing a JIRA Document Back

`jira write`, `jira edit` and the `jira_write` MCP tool apply a whole document,
not only its body. The issue is read, and each frontmatter value that differs
from it is sent in the same request as the description.

| Frontmatter                       | On write                                                                                 |
|-----------------------------------|------------------------------------------------------------------------------------------|
| body                              | Becomes the description, sent only when its content differs (below)                     |
| `summary`                         | Applied. An empty summary is reported and the current one kept                           |
| `labels`                          | Applied; order is ignored. `labels: []` (or a bare `labels:`) removes all                |
| `priority`, `issue_type`          | Applied by name. They cannot be cleared; Jira may refuse an issue type                   |
| `parent`                          | Applied by key when on the edit screen (moves the issue); `''` removes it                |
| `assignee`                        | A display name or email matching exactly one user who can be assigned it; `''` unassigns |
| `assignee_account_id`             | When changed, sent as the assignee with no lookup (below)                                |
| `reporter_account_id`             | When changed, sent as the reporter with no lookup (below)                                |
| `reporter`                        | Not looked up: a changed or emptied name alone produces a warning                        |
| `custom_fields`, body sections    | Changed values are resolved against the edit screen; `null` clears a field               |
| `status`, `project`               | Read-only: a changed or emptied value produces a warning                                 |
| `key`                             | Must name the target issue, or be removed; another issue's key is rejected               |
| `instance`                        | Must name the target site when the document has a `key`; otherwise a warning             |
| `type`                            | Must be `jira`                                                                           |
| any other key                     | Rejected; put other fields under `custom_fields:`                                        |

A key that is **omitted** leaves the field alone, so deleting a line never
clears anything.

The body is sent only when it says something other than the description: it
is converted to ADF and compared with the issue's description, ignoring what
carries no content (attributes the server fills in, such as keys starting with
`__`, an empty `localId` and a hard break's `text`; `null` or empty attributes,
marks and content; the order of marks; and how text is split into text nodes).
Writing back an unchanged read, or one that changes only `labels`, so leaves
the description out of the request, and the issue's history records no
description change. An issue with no description (or one holding only empty
paragraphs) keeps it when the body is empty; an emptied body clears a description that has content. The dry run and
the confirmation say `Description: (unchanged)`, `(will overwrite)` or
`(will clear)`, and `jira_write` lists a sent description among its `changes`
(`description: (rich text) -> (rewritten from the body)`). When neither the
description nor any field changes, nothing is sent. `jira edit` first checks
whether the body's text changed. A changed body is left out too when it
converts to the same ADF as the markdown the editor was given, even one that
does not convert back to the description; otherwise it is compared the same way.

A description written without a document is compared the same way: a raw ADF
body (`jira write --format adf`, or `jira_write` with `format: adf`) and
`jira_write` content with no frontmatter. The issue is read for it, and an
equal body is not sent; any other fields given with it still are. Should that
read fail, the body is sent without being compared, with a warning. A
description given as a field (`--set-field description=...` without a
document, `description` in `jira_write`'s `fields`, or in `jira_edit`'s) is
compared likewise, and an ADF document or `null` equal to the description is
not sent. `jira_edit` lists it under `unchanged_fields`, and when it was the
only field, `updated_fields` is empty. Other explicit values are sent as given.

A rich-text custom field, given in `custom_fields:` or as a body section, is
sent only when its value changes the field: not when it converts to what the
field holds, nor when all that was edited is something the conversion drops,
with a warning (an image title added, say), so that the rest converts as the
field's current value, as read, does. Removing something a read shows is still
sent.

`jira edit` keeps its document while part of the edit is not applied: a value
reported as skipped, read-only or kept (an emptied `summary` or `reporter`, a
changed or emptied `status`, a field that is not on the edit screen), or text
that the conversion drops, whether in the body (an image title added, say; a
warning that the markdown the editor was given does not give) or in a custom
field value or section (a warning that the field's current value, as read,
does not give). A warning that only informs, such as of an `assignee` not
looked up because `assignee_account_id` changed with it, does not count. When
there is then nothing to send, it reports that nothing was written. When the
rest is written, it reports the update, ends without returning to the menu and
exits with an error that says what is missing: run `jira edit` again and copy
it from the document.

The assignee has two keys. When `assignee_account_id` differs from the issue's
assignee, it decides: the issue is assigned to that account ID, without looking
up `assignee`. A changed `assignee` alongside it is not looked up, with a
warning. When `assignee_account_id` is unchanged, emptied or omitted, a changed
`assignee` is looked up by name as before, so editing only the name of a
document `jira read` wrote still works; `assignee: ''` unassigns the issue. A
value that cannot be an account ID (it has a space, or no digit, as a display
name usually does) is rejected before anything is sent.

A looked-up `assignee` must match a user's display name or email in full,
ignoring case. An email only matches where Jira shows it to you: a user's
profile visibility can hide it, and a search for a hidden address may still
return its user, but is not taken as a match. Jira's search also matches the
start of an address or name, so nothing in such an answer shows that the user
has the address asked for. Give the account ID in `assignee_account_id`
instead (`jira user search`, MCP `jira_user_search`, finds it).

On Jira Server and Data Center, `assignee` is looked up by user name and
`assignee_account_id` is refused; see the
[user guide](../user-guide.md#jira-server-and-data-center).

The reporter is set by account ID only. When `reporter_account_id` differs
from the issue's reporter, the reporter is set to that account ID; a changed
`reporter` alongside it is not looked up, with a warning. A changed `reporter`
name with an unchanged, emptied or omitted `reporter_account_id` is not looked
up either: the reporter need not be a user who can be assigned the issue, so
there is no search to scope the name to, and a warning says to give the account
ID instead. An emptied `reporter_account_id` is taken as absent, and an emptied
`reporter` name only produces a warning, so a document cannot clear the
reporter (`jira write --reporter ""` can, where the project allows an issue
without one). The account ID is checked as the assignee's is.

Jira lets a user change the reporter only with the **Modify Reporter** project
permission, and only when the Reporter field is on the issue's screen. A
changed `reporter_account_id` is therefore checked against the edit screen,
which lists the field only when it can be set, and refused before anything is
sent when it is not there, so a dry run fails too. When Jira itself refuses a
reporter (`Field 'reporter' cannot be set. It is not on the appropriate screen,
or unknown.`, which names neither cause), the error names both and quotes
Jira's message. That also applies to `--reporter` and the `reporter` parameter.

An emptied `parent` (`parent: ''`, or a bare `parent:`) removes the parent,
taking a story out of its epic, as `jira link parent --remove` does; the dry run
lists it as `parent: "PROJ-37" -> (none)`. A sub-task must keep its
parent: when the edit screen marks the field required, the removal is reported
and the parent kept. An explicit removal (`--set-field parent=`, or a `null`
parent in `jira_write`'s `fields` or `jira_edit`) is refused instead. A parent
is given as an issue key: a URL or an issue ID, in a document or a field value,
is refused. In `jira_write`'s `fields` the parent is an object,
`{"key": "PROJ-1"}` (or `{"id": "..."}`); plain text is refused, as Jira refuses
it. A dry run with credentials also reads a new parent, and refuses one that
does not exist or cannot hold the issue: the issue itself; a sub-task; for a
sub-task, anything but a standard issue of its own project; for another type, an
issue that is not one level above it in the hierarchy (the type being the one
the same request changes it to, if it does); and for a standard issue of a
company-managed project, an epic of a team-managed one, which Jira refuses
(`Issues with this Issue Type must be created in the same project as the
parent`). Other epics of another project are left to Jira. A parent the issue
already has is not checked. The write itself leaves this to Jira, which refuses
it without changing anything.
`instance` is compared as for a
[Confluence write](#writing-a-confluence-document-back).

A write does not put a custom field's value into another field that shares its
name or ID:

- A body section whose tagged field is not on the edit screen is not written to
  the screen's field of that name: when the issue holds a value under the tagged
  ID, and also when it holds none (the field was cleared since the read, or the
  section was added by hand) if the two are both fields of the whole site or
  both of one team-managed project.
- A `custom_fields:` entry keyed by name is not written to the screen's field of
  that name when the issue holds the name's value only in a field the screen
  lacks. Key the entry by the screen field's ID to set that one.
- In a document without a `key` whose `instance` is another site, custom field
  IDs are read as on a [create](#creating-from-frontmatter): a value given only
  by an ID is not written.

Each is reported with a warning. A changed
`custom_fields` value for a field that is not on the edit screen, or whose type a
document cannot express (comments, worklogs, attachments, issue links, the
assignee or reporter under `custom_fields:`, and similar), is
skipped with a warning. An unknown field name is
an error. Time tracking estimates (`{originalEstimate, remainingEstimate}`, or
snake_case), cascading selects (a parent value, `{value, child}`,
`{value, child: {value}}`, or option IDs), the Sprint field (a positive
numeric sprint ID, or a read sprint list holding an active or future sprint;
`null` or `[]` clears it) and the Team field (a team's ID or whole name, or the
mapping a read gives, whose `id` decides over its `name`; in a document of
another site an ID is skipped with a warning) can all be set from a document,
`--set-field` and MCP field maps. On a create or clone, a time tracking entry with only read-only
`timeSpent` is omitted, and a sprint list holding only closed sprints is skipped
with a warning.

Values are checked before anything is sent, so a dry run fails where the write
would. A label must not be empty or contain whitespace. A changed `priority`
must be one of the project's priorities, and a changed `issue_type` one the edit
screen offers; each is matched ignoring case and sent as the site spells it,
since Jira matches these names exactly (and ignores an unknown issue type
without an error). An `issue_type` the edit screen does not have is skipped
with a warning. Jira does not change a sub-task into a standard issue, or back,
by an edit, though a sub-task's edit screen offers the standard types, so such a
change is refused, naming `jira move` (MCP: `jira_move`), which makes it. A date field takes `YYYY-MM-DD`, and a date-time field a date
and time with a UTC offset, which is sent in Jira's form
(`2026-12-24T10:00:00.000+1100`). A create checks `labels` and `priority` the
same way.

Explicit values (`--assignee`, `--reporter`, `--set-field`, or the
`assignee`, `reporter` and `fields` parameters) take precedence over the
document, with a warning. The description is the exception: the body already
supplies it, so a `--set-field` value for it, or a `description` in `fields`
alongside `content`, is rejected, as are a `custom_fields` entry and a body
section for it. A dry run lists the field changes and warnings. When
the CLI has no credentials, `jira write --dry-run` only validates the document
and prints its values. Without a document, `jira write --set-field ... --dry-run`
checks each value against the issue's edit screen and shows what would be sent;
without credentials it says that the values were not validated.

`jira write` compares with the issue as it is now; `jira edit` compares with
what the editor was given.

#### Stale Documents

A document holds every writable field, so writing one read before someone else
edited the issue would put their fields back. `jira read` records in `digest:`
which issue was read and a fingerprint of the value of each field a write can
change: the description, `summary`, `issue_type`, `priority`, the assignee, the
reporter, `labels`, `parent`, and each other field the read asked for that had a
value. The list above shows it shortened. It is not written by hand.

`jira write` and `jira_write` compare it with the issue for the fields they are
about to send, and no others. When one of those no longer holds what was read,
the write is refused, naming each such field, and nothing is sent. A dry run is
refused in the same way. So:

- a new comment, a transition, a worklog, or a change to a field the write does
  not send does not stop it;
- a field that someone else changed and you did not is also a refusal, since the
  write would undo their change;
- a field that already holds what the document says is not sent, so it is not
  compared;
- a value given by `--assignee`, `--reporter` or `--set-field` (`assignee`,
  `reporter` or `fields`) was asked for by name, and is not compared.

To go on, read the issue again and redo the edit on the new document. (A
frontmatter field other than `summary` is also left alone when its line is
removed.) To replace what changed
anyway, pass `--overwrite-changed-fields` (MCP: `overwrite_changed_fields:
true`), which warns of the fields written over. Your own write changes the issue
too: read it again before editing the document further.

A write warns, naming them, of the fields it sends that were not compared:
those the read recorded nothing for, and those of a `digest` entry that could
not be read. A read of every field (`--all-fields`, `all_fields`) records that
it was one, so a field that was empty then is compared as empty.

A document with no `digest` (written by hand, or by an earlier version of
jiraiya), or with one of another issue (its `key` or `instance` was changed to
apply it elsewhere), cannot be checked. It is written as before, with a warning.
A document without a `key` is not tied to an issue, and is not checked or warned
about. Neither is a raw ADF or wiki body, or a
body with no frontmatter, which carry none.

When `jira write` asks before writing, it reads the fields it will send again
after a `y`, and refuses if one changed while the question was open (with
`--overwrite-changed-fields` it warns instead). `jira edit`
reads them again before writing and compares them with what the editor was
given. The editor shows the standard fields alone, so a custom field added
there is compared with its value when the editor closed, with a warning; `--overwrite-changed-fields` turns that off.

Jira has no conditional update: a change made between the last of these reads
and the update is still not seen.

### Creating from Frontmatter

The create surfaces resolve their target from the document frontmatter, so the
*read → edit → create* round-trip works: read an existing issue/page, edit the
body and/or frontmatter, and send the whole document back as a create.

- **CLI:** `jiraiya {jira,confluence} create <file>` reads the
  frontmatter directly. For JIRA the project is taken from `project:`, or
  derived from the prefix of `key:` (e.g. `PROJ` from `PROJ-123`).
- **MCP:** the `jira_create` / `confluence_create` tools take an optional
  **`document`** parameter holding the full JFM document (the output of
  `jira_read` / `confluence_read`). Its body becomes the description/page body,
  and the fields in the table below (JIRA) or `space_key`/`title`/`parent_id`
  (Confluence) come from its frontmatter. Passing both `document` and
  `description`/`content` is an error.

A JIRA create takes the same frontmatter keys as a write, and does with each
what it can for a new issue:

| Frontmatter                       | On create                                                                                   |
|-----------------------------------|---------------------------------------------------------------------------------------------|
| body                              | Becomes the description                                                                     |
| `project`, `summary`              | Applied. Without `project`, the prefix of `key` is used                                     |
| `issue_type`                      | Applied; `Task` when absent                                                                 |
| `parent`                          | Applied by key when on the create screen (a sub-task must have one)                         |
| `priority`                        | Applied by name                                                                             |
| `assignee`                        | A display name or email matching exactly one user who can be assigned issues in the project |
| `assignee_account_id`             | Sent as the assignee with no lookup; `assignee` is then ignored                             |
| `reporter_account_id`             | Sent as the reporter when the create screen has the Reporter field, else a warning          |
| `reporter`                        | Not looked up; ignored beside `reporter_account_id`, otherwise not applied, with a warning  |
| `labels`                          | Applied                                                                                     |
| `custom_fields`, body sections    | Resolved against the create screen (see below)                                              |
| `key`, `status`                   | Not applied, with a warning: a new issue has its own key and its first status               |
| `instance`                        | Not sent. From another site, a `parent` is refused; otherwise a warning                     |
| `type`                            | Not sent; when present, must be `jira`                                                      |
| any other key                     | Rejected; put other fields under `custom_fields:`                                           |

A create looks `assignee` up as a write does, so an email Jira hides does not
match there either; give that user's account ID in `assignee_account_id`.

A document `jira read` wrote has both `assignee` and `assignee_account_id`;
the create sends the account ID and ignores the name, without looking it up. A
value that cannot be an account ID is rejected, as on a write.

The same document has `reporter_account_id`, which the create sends as the
reporter when the project's create screen has the Reporter field. So a new
issue created from a document read from another issue gets that issue's
reporter, not you; remove or empty `reporter_account_id` to keep Jira's default.
When the screen lacks the field, as it does for a user without the Modify
Reporter permission, or cannot be read, the create goes ahead with a warning
and Jira gives the new issue its default reporter. A `reporter` name is never
looked up.

An empty value is the same as an absent one. A document read with
`--all-fields` carries many fields a new issue cannot be given. A
`custom_fields` entry or body section whose field is not on the create screen, or
whose type a document cannot express (attachments, comments and similar), or a
user named without an account ID, is skipped with a warning, as is a `parent` the create screen does not have. A
name that is no field's is an error, as are two values for one field
([above](#naming-each-field-once)); an empty `custom_fields` entry is no value
on a create.

A body section is for the field whose ID its tag gives. When the create screen
lacks that field but has another of the tag's name, and the two are both fields
of the whole site or both of one team-managed project, the section is skipped
with a warning rather than put into the other. The name alone finds the field
when the tag's ID is no field of the site, and between a team-managed project's
field and one outside that project, as when an issue is copied into another
team-managed project.

A custom field ID names a field of one site only. In a document whose
`instance` is another site, a section's tagged ID counts only when the screen's
field of that ID has the tag's name; otherwise the name alone finds the field. A
`custom_fields:` entry keyed only by a custom field ID, or a section with no
name but the ID, is skipped with a warning: remove the `instance` line if the
IDs are this site's. A system field such as `duedate` has the same ID
everywhere. A document without an `instance` is taken as this site's.

`jira clone` also knows which field each `custom_fields:` entry was read from,
though its name is the key. It copies the value into that field when the create
screen has it, and applies the rule for sections above when it does not.

`--set-field` values (and the `custom_fields` parameter without a document) are
explicit: they must apply, and take precedence over the document, as on a write.
Each document value one replaces (a `custom_fields` entry, body section or
frontmatter key for the same field, unless empty) is named in a warning, whether
the two give the field's name or its ID. Without credentials, a dry run cannot tell that a
name and an ID are one field: it warns only where they are spelled alike (a
frontmatter key in any letter case). The
description is the exception: the body supplies it, so a `--set-field` value for
it is rejected unless the body is empty, as is a `Description` entry in
`custom_fields` alongside the `description` parameter.
A create dry run (`--dry-run`, or `dry_run: true`) with credentials also refuses
what Jira would refuse for the issue's type or parent: a type the project does
not have; a sub-task without a parent; a parent that does not exist or is a
sub-task; a sub-task under anything but a standard issue of its own project;
another type under an issue that is not one level above it in the hierarchy (a
task or story goes under an epic); and a standard issue of a company-managed
project under an epic of a team-managed one. A parent given as a URL or an issue
ID is refused by the dry run and the create alike, without credentials too for a
`parent:` or a `--set-field parent=`.
Such a dry run also refuses a create that leaves empty a field the create screen
requires, naming each one. A field Jira gives a value of its own when none is
sent (as it does the priority) is not counted, nor are the project, the type,
the reporter and the assignee. A create of one issue leaves this to Jira, which
refuses it without making anything. The issue type is named in any case
(`sub-task` for `Sub-task`).
A `--set-field` value for the summary (a `Summary` entry in `custom_fields`
without a document) gives the summary on its own and overrides the frontmatter
`summary:` with a warning, but is rejected together with an explicit summary
(`--summary`, or the `summary` parameter). An explicit summary overrides a
`Summary` entry under the document's `custom_fields` too, with a warning.

The MCP `jira_create` tool rejects `custom_fields` together with `document`, so
only its `project`, `summary` and `issue_type` parameters override a document.
`jira clone` (`jira_clone`) warns of none of this: replacing a value it would
copy is what its `--set-field` (`custom_fields`) is for.

A Confluence create takes `space_key`, `title` and `parent_id` from the
frontmatter, and `--space`, `--title` and `--parent` (the `space_key`, `title`
and `parent_id` parameters) override them or supply them when the document
leaves them out. The space and the title must come from one or the other; a
create that has neither names the missing value. The document may also be a
body with no frontmatter at all, but not ADF JSON, which takes `--format adf`.
Input that opens with a `---` line is read as frontmatter, which must say
`type: confluence`; start a body with `***` for a horizontal rule. `instance`,
`page_id` and `version` are not sent, and a key the
[Confluence frontmatter fields](#confluence-frontmatter-fields) do not list is
rejected before any request.

A Confluence page is published unless the frontmatter says `status: draft`,
which creates a draft (`confluence publish` publishes it later). The
`historical` status of an older version publishes too. Any other status, such
as `trashed`, is an error. `--live` (`live: true`) creates a live doc, which
cannot be a draft: with `status: draft` it is refused, as Confluence would
publish it. `--root-level` (`root_level: true`) creates a page with no parent:
it does not apply a document's `parent_id`, with a warning.

A blog post is created the same way with `jiraiya confluence blog create` or the
`confluence_blog_create` tool. As on a write, a blog post's document
(`content_type: blogpost`) does not make a page, and a page's document (one with
a `page_id` and no `content_type: blogpost`) does not make a blog post; remove
the line that differs to create one from the other. A blog post has no parent
page, so a document with a `parent_id` does not make one either.

A create dry run (`--dry-run`, or `dry_run: true`) checks what the create would
check before writing: a JIRA assignee is looked up and custom fields are resolved
against the create screen. For a Confluence page, the space is looked up, the
title is checked against the space (see [Page Titles](#page-titles)), and the
parent is read: it must exist, must not be trashed or archived (a draft, a
folder, a whiteboard or a database will do), and must be in the same space, as
the page is created in its parent's space. For a published blog post, the
space is looked up and the title is checked against the blog posts of the day
(see [Page Titles](#page-titles)). Without credentials it says that these were
not checked; the title's length is checked either way.

**Precedence:** an explicit flag (`--project`, `--space`, …) or MCP parameter
(`project`, `space_key`, …) **overrides** the matching frontmatter field. When an
override shadows a value that was present in the frontmatter, a `warning:` is
emitted — on **stderr** for the CLI, and **in-band** in the tool result for the
MCP tools (whose callers cannot see stderr; see
[Warnings](../mcp.md#warnings)) — so the agent knows its frontmatter value was
ignored.

### Issue Keys

An issue key is a project key, a hyphen and a number (`PROJ-123`). jiraiya
does not check the shape of a key itself. A command that takes an issue key as
an argument or parameter (`jira read PROJ-123`, the `key` of an MCP tool)
passes it to Jira as written, so whatever Jira accepts works there, including a
key in any letter case (`proj-123`) and the issue's numeric ID (`123456`). The
`key` that `jira read` writes into the frontmatter is the issue's key as Jira
reports it; when `jira create` has no `project`, it takes the project from the
part of the frontmatter `key` before the first hyphen.

### Parsing Rules

- Frontmatter opens with a `---` line. A byte-order mark and blank lines may
  come before it
- Frontmatter ends at the next `---` on its own line
- Lines may end in LF or CRLF
- The body may safely contain `---` (only the first occurrence after the
  opening delimiter closes the frontmatter)
- Empty body is valid
- Trailing newlines are preserved
- Optional fields omitted from YAML when `None` or empty

### Surfaces That Take a Body Alone

Comments, `description` and `content` parameters, `--comment` on a transition,
and `convert to-adf` (the `atlassian_convert` tool) take Markdown without
frontmatter. A whole document, as `read` produces it, can be given to any of
them: its frontmatter is dropped and only the body is converted.

Frontmatter is recognised by a `type: jira` or `type: confluence` line, or an
`instance:` URL. Any other input that starts with `---` is Markdown that starts
with a horizontal rule. Recognised frontmatter with no closing `---`, or that is
not a YAML mapping, is an error, so that it is never sent as text.

The `jira_write` and `confluence_write` MCP tools are stricter: JFM `content`
that opens with a `---` line is a whole document and is checked as one (see
below). To write Markdown that starts with a horizontal rule, use `***`.

The content of a section edit (below) takes Markdown alone too, but refuses a
whole document rather than drop its frontmatter, since a document is a whole
body, not a section's. The one document it takes is a
[section read](#section-reads).

### Section Reads

`confluence read --section`, `confluence blog read --section`,
`jira read --section` (with optional `--field` for a rich-text field) and
`jira comment read --section` (the `section` parameter of `confluence_read`,
`confluence_blog_read`, `jira_read`, their `*_to_file` tools, and
`jira_comment_read`) output one
[section](#section-edits) of a body: its heading and its body, which are the
blocks a section replace of the same heading keeps and replaces. The heading is
named, and picked by level or occurrence, as for a section edit, and a missing
or ambiguous one is refused in the same words. Only JFM is output, since the
ADF of a section would be a whole document to a write. Jira section reads cover
the issue description, rich-text custom fields and `Environment`, and comment
bodies, on Jira Cloud.

```text
---
type: confluence-section
instance: https://myorg.atlassian.net
page_id: '12345'
version: 7
section: '## Install'
---

<!-- jiraiya:section-only: one section, not the whole body. ... -->

## Install

Run the installer.
```

| Field          | Meaning                                                                                                      |
|----------------|--------------------------------------------------------------------------------------------------------------|
| `type`         | `confluence-section` (a page or blog post) or `jira-section`.                                                |
| `content_type` | `blogpost` for a blog post; omitted for a page.                                                              |
| `instance`     | The site read from.                                                                                          |
| `page_id`      | The page or blog post ID.                                                                                    |
| `key`          | The issue key.                                                                                               |
| `field`        | Canonical field ID (e.g. `customfield_10088`, `environment`) for a Jira rich-text field; omitted otherwise.  |
| `comment_id`   | Comment ID for a Jira comment section; omitted otherwise.                                                    |
| `version`      | The version of the page or blog post read. Jira content has none.                                            |
| `section`      | The heading, as `--section` (`section`) takes it.                                                            |
| `occurrence`   | Which of the headings `section` matches this is, for `--occurrence` (`occurrence`); only when more than one. |
| `occurrences`  | How many headings `section` matched; only with `occurrence`.                                                 |
| `digest`       | A fingerprint of the section's body as read; for Jira (description, field or comment), and for a live doc.   |

A section read is not the document, and writing it as one would delete the rest.
So everything that takes a whole body (a write, create, comment, description or
conversion) refuses it: input whose frontmatter has `type: confluence-section`
or `type: jira-section`, or which has a line starting
`<!-- jiraiya:section-only` outside its code blocks. A line of a page's own
text that starts so is escaped when read. Markdown from which both marks have
been removed cannot be told from a body, and a write of it replaces everything
with that section.

A [section edit](#section-edits) takes a section read back as its new content.
The frontmatter and the marker line are dropped, as is the heading, which the
edit keeps. With the frontmatter, the edit is also held to the read:

- It is refused for another page, blog post, issue, rich-text field, comment or
  site than the one read.
- A replace is refused unless `--section` and `--occurrence` name the section
  `section` and `occurrence` say was read, and refused when the number of
  headings of that name has changed since, since which one was read can then
  not be told.
- A replace is refused unless the content still starts with the heading of the
  section being replaced, of the same level, text and formatting, since an edit
  cannot change a heading.
- An append is refused, since it would repeat the section.
- A Confluence edit is refused, as a version conflict, unless the page is still
  at `version`. After one edit of a page, read its other sections again, or
  give the version to edit with `--version` (`version`), which takes the place
  of the document's.
- A [live doc](#live-docs) can be edited without a new version, so a replace of its
  section is also refused unless the body of the section still has the `digest`
  read; read it again and redo the edit. No flag replaces it anyway. A read with
  no `digest` cannot be checked: it replaces the section as it is then, with a
  warning.
- A Jira description, rich-text field or comment has no version, so a replace is
  refused unless the body of the section still has the `digest` read, that is,
  holds the same content. `--overwrite-changed-section`
  (`overwrite_changed_section`) replaces it anyway, with a warning; the diff
  shows what is discarded. Changes elsewhere in the body do not matter, and an
  edit that would leave the body as it is sends nothing and is not refused.
  After putting a section back, read it again before editing it further. A read
  with no `digest`, as made by an earlier version of jiraiya or with the line
  removed, cannot be checked: it replaces the section as it is then, with a
  warning.

The `digest` is `sha256:` and 64 hex digits, taken over the ADF of the blocks
below the heading, compared as for [Unchanged Writes](#unchanged-writes), so
attributes that carry no content do not change it. No `localId` of a node or
mark does either, since an editor may assign one to what nobody has changed.
For a live doc, what the [editor-draft check](#changes-refused-for-the-editors-draft)
sets aside does not either. It is not meant to be written by hand.

Markdown with the marker line but no frontmatter is still refused for an append
and for a replace of a section with another heading. On Jira, a replace with it
is warned of as one with no `digest`. To use the markdown of a
section somewhere else, remove the frontmatter and the marker line.

### Section Edits

`confluence patch`, `confluence blog patch`, `jira patch` (for the description
or `--field`) and `jira comment patch` (the `confluence_patch`,
`confluence_blog_patch`, `jira_patch` and `jira_comment_patch` MCP tools) change
one part of a body in place. The edit is made on the ADF the page, issue field
or comment has now: only the new content is converted from JFM, and every node
outside the edited part is written back as it was read. Inline-comment
`annotation` marks, extensions and macros, `localId`s, and nodes JFM cannot hold
keep their exact ADF, which a read, edit and write of the whole document cannot
promise.

An edit that leaves the body as it is sends nothing. The edited body is compared
with the one read as ADF, as for [Unchanged Writes](#unchanged-writes), and none
of the checks of what a write would lose are made. The CLI prints `No changes
detected`; the MCP tools reply `updated: false` and `unchanged: true`.
`--version` (`version`) and the refusal of trashed content still apply.

A **section** is a heading and the blocks that follow it in the same container,
up to the next heading of the same or a higher level there, or the end of the
container. The container is the body itself, a layout column, an expand, a
panel or a table cell; a section never runs out of the one it starts in.
Subsections belong to the section.

A heading is named by its text as `read` renders it, without the `#`s, or as
plain text: marks dropped, and the text of inline code, emoji, mentions and
statuses kept. Whitespace is collapsed and case matters. A leading `##` and a
space give the level, so a heading line copied from `read` works. A name that
matches no heading, or more than one, is refused, listing the candidates; a
level or an occurrence (counted from 1 in document order) picks one.

| Edit             | What changes                                                                                                                                                                |
|------------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Replace          | The section's body. The heading node is kept, so its anchor and links to it stay valid.                                                                                     |
| Append           | Blocks added at the end of the section, after any subsections.                                                                                                              |
| Find and replace | Literal, case-sensitive text in text nodes (code included; link targets, alt text, macro parameters, mentions and emoji excluded), in the whole body or one section's body. |

A find must match exactly once, unless every match or one numbered match is
asked for, and a match must lie within one text node: one that runs across a
change of formatting (bold, a link, an inline-comment highlight) refuses the
edit. The new text keeps the marks of the text it replaces, so an inline comment
on it stays attached, highlighting the new words. A match replaced with nothing
removes a text node left empty. Text replaced in a heading renames the heading,
which changes its anchor, so the edit warns of it.

The new content of a replace or append is Markdown without frontmatter, a
[section read](#section-reads), or an ADF document whose blocks are the
content. A copy of the section's heading at
its top is dropped, and content that is then empty is refused rather than taken
as a wish to delete the section's body. It is converted alone, which loses
nothing: JFM has no reference-style links or footnotes that would need the rest
of the page. It is refused when it carries a `localId` or `annotation-id` that
the rest of the body still holds, or holds twice, since two nodes with one id
confuse the editors, and one comment would highlight two runs of text. The ids
of the blocks being replaced may come back.

The edited body is validated and checked as a write's body is: on Confluence,
for the links Confluence would change, for open inline comments whose highlight
it drops (refused unless detaching is allowed; see
[Inline Comments](#inline-comments)) and against
[the editor's draft](#changes-refused-for-the-editors-draft). As every write does, it gives a task or
decision whose `localId` is null the id `""`. A Confluence edit is sent on
condition that the page is still at the version it was read at (see
[Version Conflicts](#version-conflicts)). Jira has no such condition, so the target body (description, rich-text field or
comment) is read again just before the update and the edit refused if it has
changed. Only that field or comment body is sent, and a comment patch keeps the
comment's visibility restriction untouched (and refuses an edit that leaves the
comment blank). A change made between an earlier
[section read](#section-reads) and the edit is told by the read's `digest`.

## Atlassian Document Format (ADF)

ADF is JIRA's native rich-text format. JFM converts between markdown and
ADF v1.

### ADF Structure

```json
{
  "version": 1,
  "type": "doc",
  "content": [
    {
      "type": "paragraph",
      "content": [
        { "type": "text", "text": "Hello " },
        { "type": "text", "text": "world", "marks": [{ "type": "strong" }] }
      ]
    }
  ]
}
```

### Supported Block Nodes

| ADF Node Type     | Markdown Equivalent                                          |
|-------------------|--------------------------------------------------------------|
| `heading`         | `# H1` through `###### H6`                                   |
| `paragraph`       | Plain text, or `::paragraph` (see [Paragraphs](#paragraphs)) |
| `codeBlock`       | Fenced code blocks (see [Code Blocks](#code-blocks))         |
| `bulletList`      | `- item`, `* item` or `+ item`                               |
| `orderedList`     | `1. item` (not `1) item`)                                    |
| `taskList`        | `- [ ] todo` / `- [x] done`                                  |
| `blockquote`      | `> text`                                                     |
| `rule`            | `---`, `***`, or `___`                                       |
| `table`           | Pipe tables or `::::table` directive (see below)             |
| `mediaSingle`     | `![alt](url){attrs}` with optional `:::caption` block        |
| `mediaInline`     | `:media-inline[]{attrs}` inline directive                    |
| `blockCard`       | `::card[url]{attrs}` leaf directive                          |
| `embedCard`       | `::embed[url]{attrs}` leaf directive                         |
| `panel`           | `:::panel{type=info}` container directive                    |
| `expand`          | `:::expand{title=...}` container directive                   |
| `nestedExpand`    | `:::nested-expand{title=...}` container directive            |
| `layoutSection`   | `::::layout` with `:::column` children                       |
| `decisionList`    | `:::decisions` with `- <> item` children                     |
| `extension`       | `::extension{attrs}` leaf directive                          |
| `bodiedExtension` | `:::extension{attrs}` container directive                    |

### Supported Inline Nodes

| ADF Type          | Markdown Equivalent                                   |
|-------------------|-------------------------------------------------------|
| `text`            | Plain text (with marks applied)                       |
| `hardBreak`       | `\` + newline (see [Hard breaks](#hard-breaks))       |
| `emoji`           | `:name:{shortName=... id=... text=...}`               |
| `status`          | `:status[text]{color=... style=... localId=...}`      |
| `date`            | `:date[YYYY-MM-DD]{timestamp=EPOCHMS}`                |
| `mention`         | `:mention[Name]{id=... userType=... accessLevel=...}` |
| `inlineCard`      | `:card[url]{localId=...}`                             |
| `placeholder`     | `:placeholder[text]{localId=...}`                     |
| `mediaInline`     | `:media-inline[]{type=... id=... collection=...}`     |
| `inlineExtension` | `:extension[text]{type=... key=... params=...}`       |

### Supported Marks

| Mark Type         | Markdown Equivalent                                     |
|-------------------|---------------------------------------------------------|
| `strong`          | `**bold**`                                              |
| `em`              | `*italic*`                                              |
| `code`            | `` `code` ``                                            |
| `strike`          | `~~strikethrough~~`                                     |
| `link`            | `[text](url)` (see [Links](#links))                     |
| `underline`       | `[text]{underline}`                                     |
| `textColor`       | `:span[text]{color=#rrggbb}`                            |
| `backgroundColor` | `:span[text]{bg=#rrggbb}`                               |
| `subsup`          | `:span[text]{sub}` or `:span[text]{sup}`                |
| `annotation`      | `[text]{annotation-id=... annotation-type=...}`         |
| `alignment`       | Trailing block attr: `{align=center}`                   |
| `indentation`     | Trailing block attr: `{indent=N}`                       |
| `breakout`        | Trailing block attr: `{breakout=wide breakoutWidth=N}`  |
| `border`          | `border-color`, `border-size`: [cells](#cell-borders)   |

> **Colours.** A `color` or `bg` is `#rrggbb`, six hex digits
> (`^#[0-9a-fA-F]{6}$`, the pinned schema's pattern). The converter writes it
> in lowercase, as Confluence stores it, and writes `#rgb` out as `#rrggbb`.
> Any other form, such as `red`, `#ff000080` or `rgb(255, 0, 0)`, is refused
> before any request, in JFM and in ADF input: Confluence drops the mark for
> most of them, saying the write succeeded, or stores a colour it read itself,
> and Jira refuses all of them with an opaque 400. Both only ever store
> `#rrggbb`, so a colour read back from either always writes back.
>
> **One mark of each type.** A text run, inline node or block carries at most
> one mark of each type, except `annotation` (inline comments overlap). Given
> two that differ, Confluence keeps the last and Jira the first, so
> `:span[x]{sub sup}` is refused. Two equal marks are stored once and pass,
> except two `alignment` or two `indentation` marks, which make Confluence
> answer 500.

> **Inline `code` in headings.** Heading text takes the same marks as
> paragraph text, `code` included: `` ### `GET /api/services/example` `` is a
> heading whose text `GET /api/services/example` carries the `code` mark, and
> it is read back the same way. Confluence and Jira both store it. The mark
> combination rules below apply as in a paragraph, so `` # **a `x` b** `` is
> bold `a `, monospace `x` and bold ` b`.

> **Marks on inline nodes other than text.** Each inline node takes only its
> own marks, wherever it is:
>
> | Inline node                                                                    | Marks it takes                                 |
> |--------------------------------------------------------------------------------|------------------------------------------------|
> | `text`                                                                         | those of its parent (none in a `codeBlock`)    |
> | `inlineExtension`                                                              | `annotation`, `dataConsumer`, `fragment`       |
> | `mediaInline`                                                                  | `annotation`, `border`, `dataConsumer`, `link` |
> | `date`, `emoji`, `hardBreak`, `inlineCard`, `mention`, `placeholder`, `status` | `annotation`                                   |
>
> Confluence does not keep a `border` on every `mediaInline` (see
> [Border Mark on Media](#border-mark-on-media)).
>
> `annotation` (an inline comment) is accepted on all of them because
> Confluence accepts it, although the ADF schema lists it only for text and
> `mediaInline`, and Jira refuses it on the rest.
> Emphasis, strikethrough, links and spans around such a node leave their
> mark off it: in `**a :mention[X]{id=abc} b**` the text is bold and the
> mention is not, and a hard break inside bold text carries no mark.
> Confluence drops these marks when it saves the page and Jira refuses the
> whole document, so nothing that would be stored is lost; a link left off
> such a node gives a [warning](#conversion-warnings). A node read as
> `:adf-unsupported[]` keeps its own marks unchanged; one that carries a mark
> it does not take fails validation (`'strong' mark is not permitted on
> 'mention'`).

> **Repeated marks.** Emphasis inside emphasis of the same kind adds nothing:
> `_*text*_` is italic and `**__text__**` bold, each carrying its mark once.
> Written back, they are `*text*` and `**text**`. Strikethrough is the same:
> `~~a ~~b~~ c~~` is `a b c`, struck once. Unlike `**`, a closing run of four
> tildes does not end two strikethroughs: `~~a ~~b~~~~` is text.

> **Mark combinations.** ADF models inline text marks as two
> mutually-exclusive groups: a *monospace* run (`code`, optionally with
> `link`/`annotation`) and a *styled* run (`strong`, `em`, `strike`,
> `underline`, `subsup`, `textColor`, `backgroundColor`, optionally with
> `link`/`annotation`). Marks from the two groups cannot apply to the same
> text — most commonly, `code` cannot combine with `strong`, `em`,
> `textColor`, etc. So `` **`text`** `` (bold + monospace) is invalid ADF,
> even though each mark is individually legal. The groups are transcribed
> from the `code_inline_node` / `formatted_text_inline_node` variants in
> the pinned `@atlaskit/adf-schema`.
>
> Emphasis syntax around inline code — `` **`text`** ``, `` *`text`* ``,
> `` ~~`text`~~ `` — is nonetheless accepted: JFM→ADF conversion silently
> drops the `strong`/`em`/`strike` mark from the code-marked run, splitting
> the phrase into adjacent legal runs (issue #1391, option 1 of #1087).
> The rendered output is unchanged — inline code always parses into its own
> run, so `` **foo `bar` baz** `` becomes bold `foo `, monospace `bar`,
> bold ` baz`, and the code font dominates inside the bold sentence exactly
> as it would have with the (illegal) combined marks. A `link` on the code
> run is kept (`code`+`link` is legal). The transform is conversion-time
> only and silent: nothing is lost.
>
> Explicit span-syntax combinations — `` [`text`]{underline} ``,
> `` :span[`text`]{color=#rrggbb} ``, etc. — are *not* rewritten: the
> converter preserves the requested marks byte-faithfully (issue #554), and
> the mark validator rejects the document at write time (and under
> `--dry-run`) with a `cannot be combined with` message naming the two
> conflicting marks (issue #1047). Without that validator the API would
> reject such a document as an opaque `INVALID_INPUT`.

### Bold, italic and strikethrough

`**bold**` and `__bold__` are bold, `*italic*` and `_italic_` italic, and
`~~struck~~` struck through. Which runs of `*`, `_` and `~~` open and close
them is decided by CommonMark's rules, with GFM's strikethrough, so they nest
and share runs as they do there:

| JFM             | Reads as                      |
|-----------------|-------------------------------|
| `***both***`    | `both`, bold and italic       |
| `**a *b***`     | bold `a `, bold italic `b`    |
| `*a **b***`     | italic `a `, bold italic `b`  |
| `***a** b*`     | bold italic `a`, italic ` b`  |
| `***a* b**`     | bold italic `a`, bold ` b`    |
| `*foo**bar**`   | `*foo`, bold `bar`            |
| `** a **`       | the text `** a **`            |
| `a ~~ b ~~ c`   | the text `a ~~ b ~~ c`        |
| `**a ~~b** c~~` | bold `a ~~b`, the text ` c~~` |

- A run opens emphasis only where what follows it is not a space, and closes it
  only where what precedes it is not a space. A run with punctuation on its
  inner side also needs a space, punctuation or the end of the text on its
  outer side: `**Note:** text` is bold, `**Note:**text` is not.
- `_` does not open or close inside a word: `snake_case_name` is text.
- A closing run pairs with the nearest run that can open it, two delimiters
  from each for bold and one for italic. Where either run can both open and
  close, two whose lengths add to a multiple of 3 do not pair unless both
  lengths are multiples of 3 (`*foo**bar*` is italic `foo**bar`).
- Only a run of two tildes opens or closes strikethrough. One tilde is text,
  although GFM strikes with it, and so are three or more.
- Pairs do not cross: of `*a ~~b* c~~`, only the italic is made.
- Code spans, links, bracketed spans, directives and autolinks are read first:
  emphasis does not open inside one and close outside it, or the other way
  round.
- A delimiter left without a partner is text. `\*`, `\_` and `\~` are always
  text.

Delimiters that make no emphasis are not an error, so a space left inside them
(`**Note: **`, `*Note: *text`) leaves the asterisks on the page. Put the space
outside (`**Note:** `), or escape it to keep it bold (`**Note:\ **`). Where
they look meant as formatting, the conversion gives a
[warning](#delimiters-left-as-text).

JFM departs from CommonMark in these ways:

- An escaped character, a link, span, code span, directive or other syntax, and
  a run of another delimiter character, beside a run count as neither a space
  nor punctuation on that side, and let an `_` run open or close there. So a
  [backslash escape](#backslash-escapes), of a space included, lets the run
  beside it open or close: `**a\ **b` is bold `a `, and `x*__a__*y` is `a`,
  italic and bold.
- Where bold and italic open and close at the same two runs, as in
  `***both***`, the marks are bold then italic.
- A run of four tildes with other than a space or the end of the text on both
  sides ends one strikethrough and starts another, so `~~a~~~~b~~` is two
  struck texts, side by side. GFM leaves the four as text.
- A bare URL ends before a `*` or `_` run at its end, or a `**` or `~~` within
  it, that closes emphasis still open before it, so `**https://example.com**`
  is the URL in bold, as text rather than a [smart link
  card](#smart-link-cards). With no such emphasis open, the URL keeps them.
- Emphasis inside emphasis of the same kind adds nothing (see **Repeated
  marks** above).

ADF to JFM conversion writes bold as `**`, italic as `*` and strikethrough as
`~~`, and neighbouring text that shares a mark under one pair (`**a *b***`).

The order of a text's `strong`, `em` and `link` marks carries no meaning, and
Confluence stores them in an order of its own, so the conversion chooses it
where they are next to each other in the ADF:

- where it puts more text under one pair of delimiters, the mark that the most
  neighbouring text shares goes outermost, so bold `a `
  then italic and bold `b` is `**a *b***`, and a link inside bold is
  `**see [docs](url) now**`;
- otherwise bold goes outside italic, so that bold italic is `***both***`; and
- otherwise the marks keep their order: `**[a](url)**` and `[**a**](url)` each
  stay as written.

Reading the JFM back can so give these three marks in another order than the
ADF had, which a comparison with the stored document ignores. No mark changes
places with one of any other type. Where the chosen order has no delimiters
that read back, or needs the empty span described below more often than the
order the ADF has, the ADF's order is written.

So that what it writes reads back with the same marks, the conversion also:

- escapes a space or punctuation character at the edge of the text
  (`**Note:\ **text`);
- writes a pair with `_` instead, where a `*` pair would run into the one
  before it (`**a**__b__`) or would pair wrongly, and, where the ADF's order is
  written, one of the two for italic holding only bold (`_**a**_`, or `*__a__*`
  beside a letter); and
- where nothing else will do, writes the empty span `[]{underline}`, which adds
  nothing, beside a delimiter. A letter or digit has no escape, so this takes
  an `_` pair that must open or close next to one, as formatting that changes
  several times inside one word can need; and
- where it finds no delimiters at all that read back, as it may for a long
  stretch of formatting that changes every character or two, writes the text
  beside those that would not as [`:adf-unsupported[]`](#nodes-jfm-cannot-hold),
  which holds it exactly.

### Hard breaks

A `\` at the end of a line is a `hardBreak` when more of the same block follows
it; two trailing spaces before a further line make one too. In a heading, list
item or paragraph the lines after it are indented two spaces:

```markdown
Roses are red,\
  violets are blue.
```

As in CommonMark, a `\` that ends a block is text, so a path such as `C:\` at
the end of a paragraph, heading, list item or table cell is kept as written.
Two trailing spaces that end a block make no `hardBreak` either, and are kept
as text: a blank line after them ends the paragraph. (Spaces at the end of a
[pipe-table cell](#pipe-tables-gfm) are padding.) A [bare
URL](#smart-link-cards) ends before a `\` that makes a `hardBreak`, so
`https://example.com/\` with a further line after it is a card and a break.

A `hardBreak` that ends a block therefore needs something after it. ADF to JFM
conversion writes a line holding the empty span `[]{underline}`, which adds
nothing:

```markdown
This paragraph ends in a line break.\
  []{underline}
```

A line holding only the two-space indent does the same, but an editor that
trims trailing spaces removes it. Such a line is not a blank one: after a
`hardBreak` it continues the block, and a paragraph also takes in an unindented
line of text directly after it.

Earlier versions wrote such a `hardBreak` as the `\` alone. Two of their forms
differ from anything else, and are still read as a `hardBreak`, with a
[warning](#conversion-warnings):

- in a paragraph, heading or caption, the `\` followed by an empty line and
  then by a second empty line, by a block attributes line such as
  `{align=center}`, or by the end of the text or of the enclosing block; and
- in a list, task or decision item, the `\` followed by a space and the item's
  `{localId=…}` block.

So to keep the backslash in one of these forms, write `\\`. Other text saved by
an earlier version with a `hardBreak` at the end of a block, such as a list item
without a `localId`, now reads as ending in a backslash: read the page or issue
again rather than writing such a file.

### Links

`[text](url)` is a link. A title may follow the URL, in double or single
quotes or in parentheses: `[text](url "title")`, `[text](url 'title')` and
`[text](url (title))` set the link mark's `title`. A quote of the title's own
kind is written `\"` or `\'`, a parenthesis in a parenthesised title `\(` or
`\)`, and an empty title is none. In a URL that holds a space followed by a
quote or a `(`, write it as `\"` or `\(` (and the `)` as `\)`), or it opens a
title; ADF to JFM conversion does this. A link has one title at most: in
`[text](a "b" (c))` all of `a "b" (c)` is the URL.

`<scheme:...>` is an autolink, as in CommonMark: `<https://example.com/a>` is
the text `https://example.com/a`, linked to it. The scheme is an ASCII letter
followed by 1 to 31 letters, digits, `+`, `.` or `-` (`mailto:`, `tel:` and any
other scheme count), and the URI holds no space, `<`, `>` or control
character. A backslash inside it is part of the URI. Unlike a bare
`https://...` URL, which is a smart link card (see [Smart Link
Cards](#smart-link-cards)), an autolink is a link. JFM does not read CommonMark's
email autolinks: write `<user@example.com>` as
`[user@example.com](mailto:user@example.com)`. Text that starts like an autolink
is written `\<scheme:` so that it stays text, as is a `<` at the end of a text
node when what follows could finish one (`a \<`, `x \<ab`). Since any scheme
counts, `Map<id:int>` outside a code span is a link too: write it in
backticks, or as `Map\<id:int>`.

A link with no text shows its URL: `[](url)` is the text `url`, linked to it.
`[]()` names nothing, and stays as written.

The URL is the link mark's `href`, which the ADF schema types as a plain
string, so any URL is accepted: an absolute URL, a fragment such as
`[top](#section)`, or a relative reference such as `[x](/browse/ENG-1)`. Jira
stores any `href` as written. Confluence stores most fragments and relative
references as written, but replaces an `href` it cannot keep (such as
`javascript:` links, `tel:+15551234567`, or a bare path with a space) with `#`,
and a relative reference to a space, page or blog post that exists on the site,
such as `[x](/wiki/spaces/ENG/overview)`, with [its full
address](#relative-addresses-of-spaces-pages-and-blog-posts).

A page write, a create and a comment on Confluence warn, naming the link's text,
when Confluence will or may change an `href`, and still send it as written, so a
page as Confluence stored it writes back. Confluence replaces these with `#`, as
observed on Confluence Cloud (for a bare fragment, see below):

- an empty `href`, or one holding a line break, a tab, U+007F, a C1 control
  character such as U+0085, the separator U+2028 or U+2029, or `<`, `>`, `|`
  or a backtick. Confluence first trims spaces, tabs and line breaks from both
  ends of an absolute URL and keeps it as written, so `\thttps://example.com/`
  and `tel:1\n` are kept (a carriage return, alone or before a line feed, is
  stored as a line feed, which is not reported). It trims nothing else, and
  nothing from a relative reference: `\t/wiki/x`, `a\t` and a U+007F at
  either end make it `#`, and so does a character before the scheme that no
  address keeps, such as U+00A0 or U+3000 (in `\u{a0}https://example.com/`)
  or U+200B. The warning names that character and says to remove it
  (rust-works/jiraiya#314);
- a scheme other than `http`, `https`, `mailto`, `tel`, `callto`, `ftp`,
  `ftps`, `file`, `news`, `nntp`, `irc`, `irc6`, `smb`, `ssh`, `git`, `svn`,
  `cvs`, `feed`, `itms`, `skype`, `notes`, `facetime`, `urn` and `mvn` (so
  `javascript:`, `data:`, `sms:`, `sftp:` and `ws:` among others, whatever
  follows: `foo:1` and `localhost:8080` too), or nothing after the scheme
  (`mailto:`);
- any of those schemes but the four below followed by anything but a letter
  or a number (of any script) or `/` (rust-works/jiraiya#303). So
  `tel:5551234567`, `tel:1/x`, `tel:/+1`, `mailto:é1` and `ssh://+h/x` are
  kept, while `tel:+15551234567`, `tel:(555)1234`, `tel:%2B1`, `tel: 1`,
  `mailto:+1@example.com` and `mailto:?subject=Hello` become `#`. Percent-encoding
  the character does not help, since `%` is not kept there either;
- an `http`, `https`, `ftp` or `ftps` URL without `//` and a host, or whose
  host is an IP address in brackets (`http://[::1]/`) or starts with anything
  but a letter or a number (of any script) or `/` (`http://-/`,
  `https://_a.com/`, `https://+a.com/`);
- an absolute URL with a backslash;
- a character outside ASCII other than a letter, a number or a space
  (rust-works/jiraiya#278). So an invisible format character
  (the soft hyphen U+00AD, U+200B to U+200F, the bidi controls U+202A to U+202E
  and U+2066 to U+2069, U+2060, U+FEFF, and the rest of Unicode category Cf),
  a noncharacter (U+FDD0 to U+FDEF, U+FFFE, U+FFFF and the last two code
  points of every plane), a combining mark (`cafe` followed by U+0301, or a
  Devanagari vowel sign), punctuation such as `–`, `—`, `’` or `・`, a symbol
  such as `€`, `©` or an emoji, a private-use character, or an unassigned
  code point. The warning names each such character and its percent-encoding
  (`%E2%80%8B` for U+200B), which Confluence keeps, or, when one is in the
  host, says to remove it. A precomposed letter such
  as `é`, a letter or digit of any script and, in an absolute URL, a space
  such as U+00A0 are kept. Confluence's Unicode tables are 15.0's, so it also
  replaces an
  `href` holding a letter or number added in Unicode 15.1 or 16.0; jiraiya's
  tables are 16.0's, so it does not warn about one;
- a relative path or query with whitespace (`a b`, `/wiki/x#a b`), a
  parenthesis (`a(b)`) or a colon (`/wiki/a:b`, `?q=a:b`,
  `//example.com:80/x`). An absolute URL may hold any of these, and a relative
  one `%20` (or another space percent-encoded, such as `%C2%A0` for U+00A0),
  `%28`, `%29` and `%3A`.

A link to a bare fragment (an `href` that starts with `#` and holds no other
`#`) is changed according to the request that sends it
(rust-works/jiraiya#292):

- **Creating a page or blog post** treats it as any relative address, so
  everything above applies: `#a b`, `#a(b)`, `#a:b`, `#a|b`, `#a\tb` and
  `#a—b` become `#`, while `#section`, `#a"b` and `#café` are kept.
- **Updating a page or blog post** keeps it as written, even `#a b`, `#a<b`,
  `#a(b)`, `#a—b` and a format character, with two exceptions. Confluence
  drops U+FFFE and U+FFFF from it (`#a` U+FFFE `b` becomes `#ab`), which gets
  its own warning, naming the characters, the address that is left and their
  percent-encodings (`%EF%BF%BE`, `%EF%BF%BF`), which are kept. When nothing is
  left, the link points to the page itself. It also stores a carriage return
  in one as a line feed, which is not reported.
- **A comment** (added, replied to or edited, footer or inline) replaces it
  with the comment's own address, so `[top](#top)` no longer points to `#top`.
  Write the page's full address before the `#` instead
  (`[top](https://example.atlassian.net/wiki/spaces/ENG/pages/123#top)`),
  which a comment keeps pointing there.

On an update and in a comment, a fragment that is only whitespace (`# `,
`#\t`, `#` U+3000, or another character Java counts as whitespace, which
leaves out U+00A0, U+2007, U+202F and U+0085) becomes `#`. A bare `#` itself is
kept, or on a create becomes the page's own address, and is not reported. An
`href` with a second `#` (`#a#b`) is an ordinary relative address on every
request.

An `href` holding any other control character, one of U+0000 to U+001F except a
tab, a line feed and a carriage return, makes Confluence refuse the whole page
or comment with an HTTP 400 that names nothing, so jiraiya refuses it before
any request, naming the link's text and the character. Percent-encode it
(`%01` for U+0001) or remove it. See
[Control characters on Confluence](#control-characters-on-confluence).

A link cannot hold another link. As in CommonMark, the inner one is the link and
the outer brackets and destination are text: `[a [b](https://example.com/in) c](https://example.com/out)`
is the text `[a `, `b` linked to `https://example.com/in`, and
` c](https://example.com/out)`.

A link cannot hold an image shown from an address, so one in a link's text is
replaced by its alt text, or without any by its URL (a
[file image](#an-image-among-other-text) is inline media, which takes the
link): `see [![logo](https://example.com/a.png)](https://example.com) now`
is the text `logo` linked to `https://example.com`, and the image's address is
dropped, with a warning. Put a linked image on a line of its own to keep both
(see [Images](#links-and-comments-on-media)).

#### Relative addresses of spaces, pages and blog posts

On a create, an update and a comment alike, Confluence replaces a relative
address that names a space, page or blog post with that content's full address,
when it exists on the site (rust-works/jiraiya#503). What comes before
`/spaces/` makes no difference: `/wiki/spaces/…`, `/spaces/…`,
`wiki/spaces/…`, `../spaces/…` and even `//example.com/spaces/…` are all taken
for the site's own, though an address that starts `spaces/…` is kept.
Below, `site` stands for the site's own address.

| Written                          | Stored                                             |
|----------------------------------|----------------------------------------------------|
| `/wiki/spaces/ENG`               | `https://site/wiki/spaces/ENG`                     |
| `/wiki/spaces/eng/overview`      | `https://site/wiki/spaces/ENG`                     |
| `/wiki/spaces/ENG/overview?x=1`  | `https://site/wiki/spaces/ENG`                     |
| `/wiki/spaces/OLD/pages/123`     | `https://site/wiki/spaces/ENG/pages/123`           |
| `/wiki/spaces/ENG/pages/123/a/b` | `https://site/wiki/spaces/ENG/pages/123`           |
| `/wiki/spaces/ENG/pages/123#top` | `https://site/wiki/spaces/ENG/pages/123/Title#top` |
| `/wiki/spaces/ENG/blog/456`      | `https://site/wiki/spaces/ENG/blog/2026/01/02/456` |

- A space's address is replaced when it ends at the key, with or without `/`,
  or at `/overview`. A query or fragment straight after the key keeps it as
  written, as do `/overview#top` and `/overview/?x=1`.
- A page's address (`/spaces/…/pages/ID`) is replaced whatever its space key and
  whatever follows the ID, under the key of the page's own space. A fragment is
  kept, after the page's title. A query (`?x=1`) keeps the address as written.
- A blog post's (`/spaces/…/blog/ID`, or with `YYYY/MM/DD/` before the ID) is
  replaced likewise, under the post's own date. A query keeps it as written, as
  does a fragment straight after the ID.
- An address of something that does not exist is kept, as are other paths, such
  as `/wiki/x/AbCd` short links, `/wiki/display/ENG`,
  `/wiki/pages/viewpage.action?pageId=123`, `/browse/ENG-1` and attachment
  download paths.

An edit keeps your document, as for any part that is not applied, when the
stored address would not go where yours did: one that names another host
(`//example.com/spaces/…`), or a space's with a query.

jiraiya looks nothing up, so it warns of every address in a form that is
replaced, saying that it will be if the site has that content. Confluence
rewrites an absolute address on its own site in the same way (dropping
`/overview` or a page's title), which jiraiya does not report: the link goes
where it did. To keep a document unchanged by a write, link with the full
address as Confluence stores it, which is what a read gives.

### Nodes JFM Cannot Hold

A node with an attribute or mark that its JFM syntax cannot express is written
as JSON in an `adf-unsupported` block, or `:adf-unsupported[]{json="..."}`
inline, so that nothing of it is lost. This covers blocks, images and text with
other marks (such as `dataConsumer` and `fragment`), tables, panels, code blocks
and layouts with attributes JFM does not know, media of type `link`, a link mark
with more than an `href` on text or an image, an inline node that is not text
with a link, border or data mark, and a line break with a comment on it or a
`localId`.

So is a node, mark or text that has an attribute, or a field beside its
attributes, that jiraiya does not model, on any node or mark type: a paragraph
with `{"attrs": {"futureAttr": "x"}}` or with a `futureKey` of its own, a status
with an extra attribute, bold with attributes. That is what a field Atlassian
adds to ADF later looks like to the converter. A top-level `localId` or
`parameters` on a node other than an expand is such a field too. A node that has
only the attributes Atlassian's schema lists is not written this way.

The JSON is of the node that has the field, and the content around it is written
as JFM as before, except where the node is written as part of something else:

- A list item, a task item or a decision item is part of its list, so the whole
  list is JSON. So it is for a block inside a task or decision item that has
  such a field (valid ADF puts no block there).
- A nested task list can make the list around it JSON, as
  [described below](#unsupported-node-handling).

A paragraph that would be written unwrapped, as a table cell of a pipe table or
as the first paragraph of a list item, is written as a block of its own instead,
and that is the JSON.

Attributes whose names start `__`, which Atlassian's editors add for
their own use, are not carried. Confluence adds some of them, such as
`__confluenceMetadata` on a link and `__fileName` on an image, to the body it
returns for an older version, so `confluence compare` follows the same rule and
does not count them as changes.

So is formatted text for which no [bold, italic or strikethrough
delimiters](#bold-italic-and-strikethrough) can be found that read back.

What is still not kept is not valid ADF: a string where a known attribute takes
a number (a heading `level: "2"` is read back as level 1), a `localId` that is a
number, unknown fields on the document root, formatting marks on a `status` or
an `emoji`, `text` or `content` on a node that has none, such as a `rule`, and
an integer above the range of an unsigned 64-bit one, which becomes a float.

A block node not listed under [Supported Block Nodes](#supported-block-nodes)
is always written this way, whatever it holds. The one readers meet most is
`mediaGroup`, a row of files shown as cards, which Confluence stores for a
`view-file` macro and for a link to an attached file; `multiBodiedExtension` is
another. The JSON block writes back unchanged, so a page holding one can still
be edited around it.

Jira stores the `title`, `id`, `collection` and `occurrenceKey` of a link, so
text with one of these is written as JSON, including a title written as
`[text](url "title")` or `[text](url (title))`. Confluence discards a link's title, and a page write,
create or comment whose body has one warns that it will not be stored.

### Unsupported Node Handling

ADF nodes that cannot be represented in markdown are serialized as fenced
code blocks with language `adf-unsupported`:

````markdown
```adf-unsupported
{"type":"unknownNode","attrs":{"key":"value"}}
```
````

On conversion back to ADF, these blocks are deserialized and restored to
their original ADF structure, so unsupported content survives a round trip.
A restored node whose type the ADF schema does not know is accepted
under any parent when the document is validated (see
[Forward-compatibility notes](#forward-compatibility-notes)), so a page holding
one can be written back unchanged.

A `taskList` that JFM cannot spell is preserved the same way, whole, so the
fence holds the list and all its items: one that holds a `blockTaskItem` (an
item of blocks rather than of one line of text), and one whose first child is
another `taskList` (a nested list is written under the item before it).

A nested `taskList` that is JSON, for one of these reasons or because it or one
of its items has something JFM does not write, is a block under the item before
it, and the list around it stays JFM.

A `codeBlock` that a fence cannot hold exactly is preserved the same way:
one whose code contains a carriage return, or whose language has surrounding
whitespace or a line break, or is literally `""` or `adf-unsupported`.

## Code Blocks

Code fences follow CommonMark:

- A fence is three or more backticks (`` ``` ``) or tildes (`~~~`), indented
  at most three spaces (relative to the list item it is in).
- It is closed by a fence of the same character, at least as long, with nothing
  after it. A block that is never closed runs to the end of the document, or of
  the container around it.
- The text after the opening fence is the language. A backtick fence cannot have
  a backtick in it, so a line such as ```` ```inline``` ```` is an inline code
  span. An empty language attribute is written ```` ```"" ````.
- A fence's own indentation is removed from each line of the code.

Directive fences (`:::`) inside a code block are code: they neither open nor
close a container. This holds at any list depth. An item's lines, code
included, start two columns past the column its marker starts at, whatever the
marker's width (`1. ` included), so the code under `` - - - ``` `` is indented six
spaces. A non-blank line indented less ends the item and its code block.

ADF to JFM conversion writes three backticks, or a longer fence when the code
itself contains a run of three or more, so that nothing in the code can close
it. It uses tildes when the language contains a backtick.

````markdown
~~~markdown
```shell
echo hi
```
~~~
````

A code block's other attributes follow it on a line of their own:

````markdown
```rust
fn main() {}
```
{wrap=true hideLineNumbers=true}
````

## Content Model Constraints

ADF uses a strict content model: each container node permits only a specific
set of child node types, and each parent's content sequence is constrained by
quantifiers (`?`, `*`, `+`, `{n}`, `{m,n}`). Atlassian's APIs reject
documents that violate the model, often as an opaque HTTP 500 with no
indication of which nesting was at fault. JFM directives parse permissively —
`:::expand` inside `:::panel` produces well-formed ADF, but the API will
refuse it.

### Source of truth

The full content model for every container node is encoded in
[`src/atlassian/adf_schema.rs`](../../src/atlassian/adf_schema.rs),
transcribed faithfully from the upstream `@atlaskit/adf-schema` npm package
per [ADR-0003](../adrs/adr-0003.md). The pinned upstream version is recorded
in the `SCHEMA_VERSION` and `UPSTREAM_TARBALL_SHA256` constants in that
module. Treat the module as authoritative; the prose below is illustrative.

Public helpers expose the model:

- `adf_schema::allowed_children(parent)` — returns the union of allowed
  direct children for a parent node type, or `None` for leaf / unknown
  types.
- `adf_schema::content_model(parent)` — returns the full sequence of
  quantified content terms for a parent (preserves ordering and arity).
- `adf_schema::permits_child(parent, child)` — `true` if `child` is permitted
  as a direct child of `parent`. Permissive on unknown parents and on
  unknown children (returns `true`) so that future Atlassian node types do
  not break round-trips.
- `adf_schema::validate_document(&doc)` — depth-first walker that returns
  every nesting **and** arity violation in document order, with
  `parent_type`, `child_type` (or quantifier diagnostic), and an index path
  from the document root.

### Enforcement on writes

The validator is wired into every JFM-driven write path so violations abort
locally with a clear diagnosis instead of producing an opaque HTTP 500:

- `adf_validated::ValidatedAdfDocument::try_new` is the only constructor for
  the `ValidatedAdfDocument` newtype that the Confluence and JIRA write APIs
  accept, making "I forgot to validate" a compile error.
- `jiraiya confluence write` and `jiraiya confluence create` (and their
  MCP tool equivalents) print every violation via the dry-run helper before
  any network call.
- On HTTP 500 from a Confluence write that did pass local validation, the
  client re-runs `validate_document` against the submitted body and attaches
  the first violation (with a hint from `adf_hints::hint_for`) to the error
  via `AtlassianError::ApiRequestFailedWithDiagnosis`.
- A `taskList`, `taskItem`, `decisionList` or `decisionItem` may lack a
  `localId`, or carry `null`: Confluence returns a task written in storage
  format without a task id that way, and assigns an id to one it is sent
  without. Jira refuses such a node, so `ValidatedAdfDocument::try_new` gives
  each one `""`, the placeholder JFM writes, which both accept.

### Common pitfalls

These illustrate the kinds of constraint the schema encodes; they are not an
exhaustive list. Consult the schema module for the full set.

- **`panel`** does not permit `expand`, `nestedExpand`, `panel`,
  `bodiedExtension`, `blockquote`, `layoutSection`, or `table`. Its content
  is paragraphs, headings, lists (bullet, ordered, decision, task), code
  blocks, media, rules, extensions, and block cards.
- **`expand`** does not permit another `expand`, but **does** permit
  `nestedExpand` as a child. It also does not permit `bodiedExtension` or
  `layoutSection`.
- **`nestedExpand`** has a tighter content model than `expand`: it does not
  permit `expand`, `nestedExpand`, `table`, `blockCard`, `embedCard`, or
  `bodiedExtension`. It **does** permit `panel` and `blockquote`.
- **`tableCell`** and **`tableHeader`** permit `nestedExpand` but **not**
  `expand`. They also do not permit nested `table` or `layoutSection`. Use
  `:::nested-expand` instead of `:::expand` inside table cells.
- **`blockquote`** is restrictive: it permits paragraphs, lists (bullet,
  ordered), code blocks, media, and extensions only. It does not permit
  headings, tables, panels, expands, decision lists, task lists, or further
  blockquotes.
- **`listItem`** permits paragraphs, code blocks, media, extensions, and
  nested lists (bullet, ordered, task). It does not permit headings,
  blockquotes, panels, expands, decision lists, tables, or layout sections.
- **`layoutSection`** permits only `layoutColumn` children — layout sections
  cannot be nested directly. Use multiple `:::column`s within a single
  `::::layout` instead. A layout takes one or more columns: Confluence stores
  any number (its editor offers one to five), although the published schema
  says two or three.
- **`multiBodiedExtension`** (a multi-body macro, such as tabs) is permitted
  only at the top level of a document, and holds only `extensionFrame`s, each
  of one or more blocks. Confluence stores one placed anywhere else as a plain
  `extension`, or fails the write. JFM has no syntax for it; it is read and
  written as an `adf-unsupported` block.
- **`decisionItem`** and **`taskItem`** are inline-only — they cannot
  contain block content.

### Workarounds

When the desired nesting is rejected, common rewrites are:

- **`expand` inside `panel`**: invert the nesting (place the panel inside
  the expand), or render the two as siblings.
- **`expand` inside a table cell**: use `:::nested-expand` instead.
- **List, decision, or task list inside `> blockquote`**: render the quoted
  text as a paragraph and place the list as a sibling block.
- **Nested layout sections**: collapse to a single `::::layout` with
  multiple `:::column` children.
- **Rich blocks (expand, panel, layout) inside a table cell**: keep them as
  siblings of the table rather than embedding them.

### Forward-compatibility notes

- `unsupportedBlock` and `unsupportedInline` (the runtime preservation
  wrappers behind the `adf-unsupported` fenced block) are accepted under any
  parent by the validator, regardless of the parent's allowed-children set,
  and count toward the parent's arity. This preserves the round-trip
  guarantee from [ADR-0001](../adrs/adr-0001.md) for nodes the snapshot
  does not yet model.
- Unknown node types are treated permissively: a node whose type the schema
  does not know is accepted under any parent and counts toward the parent's
  arity, and its subtree is not walked. A node restored from an
  `adf-unsupported` block, or a future Atlassian node type, therefore does
  not become a validation failure until its content model is added to the
  schema. A known node type in the wrong place is still reported.
- `multiBodiedExtension` and `extensionFrame`, which Confluence uses but the
  pinned `full.json` does not model, are taken from the same package's
  `stage-0.json`. The drift check compares only the `full.json`
  transcription.

### Coverage and limits

For the pinned schema (the version in `SCHEMA_VERSION`, see
[Source of truth](#source-of-truth)), the validator covers:

- Allowed-children sets for every container node type.
- Per-term quantifiers and content-term sequences (e.g. empty `bulletList`,
  two-`media` `mediaSingle`, or a `layoutSection` with no columns are all
  reported as `AdfSchemaViolation::Arity`).
- Mark allow-lists (which marks may apply to which nodes — e.g. no mark on
  `codeBlock` text, and only `annotation` on a `mention`) and per-mark
  attribute schemas, reported as `AdfSchemaViolation::DisallowedMark` /
  `InvalidMarkAttr`. Text is checked against its parent's list; every other
  node against its own.
- Node attribute-value schemas (allowed values for `panel.panelType`,
  `status.color`, `heading.level`, etc.), reported as
  `AdfSchemaViolation::MissingAttr` / `InvalidAttr`.

Status badge `color` accepts `neutral`, `purple`, `blue`, `red`, `yellow`,
`green`, or a six-digit hex color such as `#aB12Cd`.

### Control characters on Confluence

Confluence converts a body to its XML storage format, and XML 1.0 has no place
for the control characters U+0000 to U+0008, U+000B, U+000C and U+000E to
U+001F. Observed on Confluence Cloud:

- **In an attribute**, such as a link's `href` or `title`, an `inlineCard` or
  `blockCard` `url`, a `codeBlock` `language` or an `emoji` `shortName`, one of
  them makes Confluence refuse the whole page or comment with an HTTP 400
  (`Error converting ADF to storage format`, or `Could not create content with
  type comment`). A few attributes, such as a `status` `text` or an `expand`
  `title`, are stored without the character instead.
- **In text**, Confluence drops them, keeping tabs and line feeds and turning a
  carriage return into a line feed. A page read back from Confluence never
  holds one.

So a Confluence page write, create or comment (CLI and MCP) refuses a body
that holds one of them in any attribute of a node or mark (its name or value),
at any depth, before any request. The message names each attribute: a link by
its text, any other node or mark by its type. Text is not checked, but a bare
URL in text becomes a smart link (see [Smart Link Cards](#smart-link-cards)),
so a control character inside one is refused as the smart link's `url`. Jira stores all of these as
written, in text and in attributes, so a Jira write is not checked.

### Dates on Confluence

Confluence reads a date's `timestamp` as a whole number of milliseconds, an
optional sign and digits that fit in 64 bits, and answers anything else, such
as `2026-01-15`, `1.5` or a leading space, with an HTTP 400
(`java.lang.NumberFormatException`). A Confluence page write, create or comment
(CLI and MCP, dry runs included) refuses such a date before any request,
naming each timestamp. Jira stores any non-empty string there, so a Jira write
is not checked, and a Jira date that holds one still writes back. An empty
`timestamp` is refused for both: Confluence drops the date and Jira answers
400.

### Nesting depth limit

JFM → ADF conversion caps nesting at **64 levels** (issue #1130):

- **Block containers** (blockquotes, lists, panels, expands, layout columns,
  directive-table cells) past the cap fail the conversion with a clean
  "maximum depth" error.
- **Inline nesting** (emphasis, strikethrough, link text, bracketed spans,
  `:span` directives) past the cap degrades gracefully: the remaining run is
  emitted as literal text.

The opposite ADF → JFM direction is independently bounded by serde_json's
128-level recursion limit when the ADF JSON is parsed. Realistic documents
nest well under 20 levels; the cap exists to stop pathological input from
overflowing the stack.

## Generic Directive System

JFM uses the CommonMark Generic Directives proposal to represent ADF-specific
constructs that have no native markdown equivalent. Three directive levels
are supported:

### Inline Directives

Syntax: `:name[content]{attrs}`

Used for inline semantic elements within text:

```markdown
The status is :status[In Progress]{color=blue} and assigned to
:mention[Alice]{id=abc123}.

The deadline is :date[2026-04-15].

Click the :placeholder[Type something...] field to begin.

See :media-inline[]{type=file id=UUID collection=NAME} for details.
```

- Content in `[...]` is **required**
- Attributes in `{...}` are optional
- Name must be alphabetic characters and hyphens
- Brackets in the content are counted; one that is escaped, or inside a code
  span, is text
- A mention with no `text` is written `:mention[]{id=...}`, and one whose `text`
  is empty `:mention[]{id=... text=""}`. Confluence and JIRA fill in the name of
  either
- The content of `:status`, `:mention`, `:placeholder`, `:date` and
  `:extension` is text, not markdown. In it a backslash before `\`, `[`, `]` or
  a backtick stands for that character, `\n` for a line break, and any other
  backslash is itself. Brackets that pair up need no escape:
  `:status[[A] B]{color=green}`, but `:status[A\] B]{color=green}`
- An emoji whose short name is not a `:name:` shortcode is written
  `:emoji:{shortName="..."}`
- A `:name:` shortcode (the name being letters, digits, `_`, `+` and `-`) is
  an emoji when nothing glues it to the text around it: the character before
  its opening `:` and the one after its closing `:` are not an ASCII letter or
  digit, or a `:`. So `Nice :smile:!`, `(:smile:)` and `谢谢:pray:` hold an
  emoji, while `std::string::String`, `a::b::c`, `a:smile:b` and
  `Hello:smile:` are text. Syntax after it does not glue, though it starts
  with a letter or a colon: `:fire:https://example.com`,
  `:fire::status[Done]`. Shortcodes written back to back, `:fire::smile:`,
  form one run, which is bounded as a whole and gives an emoji for each
- A shortcode, or a run of them, followed by attributes with a `shortName` is
  an emoji wherever it stands. That is how emoji are written, so one written
  right after a word reads back: `Hello:smile:{shortName=":smile:"}`
- The content of `:span` is markdown, and may hold several runs:
  `:span[red and **bold**]{color=#ff0000}`
- `:date[YYYY-MM-DD]` is midnight UTC on that date, and `:date[DIGITS]` is that
  many milliseconds since 1970. Without a `timestamp`, any other content is a
  conversion error. The renderer always writes the stored `timestamp`, which
  is kept as written
- A mention's `id` must not be empty: Confluence stores a mention with an
  empty `id` as `Unlicensed user` and Jira as `unknown`
- An image (`media`) of type `file` or `link`, and inline media of any type but
  `external`, needs an `id`, which must not be empty, and a `collection`, which
  may be (Jira's is). Without them Confluence stores the media as
  `UNKNOWN_MEDIA_ID` and Jira refuses the write. Media read as
  `id=UNKNOWN_MEDIA_ID` name an attachment Confluence cannot find: on an update
  of an existing page or blog post, unchanged nodes keep their original
  `ri:attachment` from storage format, while any unmatchable node — and any
  such node in a create or comment — is refused (see
  [Media Confluence Cannot Find](#media-confluence-cannot-find)). A create also
  refuses media of a stored file (see
  [Media on a New Page or Blog Post](#media-on-a-new-page-or-blog-post))
- A card URL that the brackets cannot hold, one with an unmatched bracket, a
  backslash or a backtick, goes in an attribute: `:card[]{url="..."}`

#### Inline Macros

An `inlineExtension` is `:extension[text]{type=... key=...}`:

```markdown
See :extension[]{type=com.atlassian.confluence.macro.core key=anchor params='{"macroParams":{"":{"value":"top"}}}'} here.
```

- `type` and `key` are its `extensionType` and `extensionKey`, and are required
- The bracketed content is its `text` attribute, and may be empty
- `params` holds its `parameters` as JSON, single- or double-quoted. A value
  that is not a JSON object is rejected when the document is validated
- `localId` is optional
- It can be written anywhere inline content can, including a table cell, a task
  item and a decision item

### Block Macros

`::extension{type=... key=...}` is an `extension`, and `:::extension{...}` a
`bodiedExtension`. `params` holds their `parameters` as JSON. Text that is not
JSON is an error, and a value that is not a JSON object is rejected when the
document is validated.

### Link Destinations

The destination of a link or image runs to the `)` that matches its `(`, so
paired parentheses need no escape: `[wiki](https://example.com/A_(b))`. As in
CommonMark, a backslash before ASCII punctuation stands for that character:
`[x](https://example.com/a\)b)`. A destination may also be written in angle
brackets, `[x](<https://example.com/p>)`, which are not part of the URL. ADF to
JFM conversion adds a backslash only where the character would otherwise end
the destination or the formatting around the link, before a `<` that starts
the URL, and before a quote or the parentheses that a space would make a title
(`[x](https://example.com/a \(b\))`).

### Leaf Block Directives

Syntax: `::name[content]{attrs}`

Used for standalone block-level elements:

```markdown
::card[https://example.com/page]{layout=wide}
```

- Exactly two colons (not three)
- Content in `[...]` is optional; brackets inside it are counted, and `\]` or a
  bracket in a code span does not end it
- Must occupy its own line

#### Paragraphs

`::paragraph` is a paragraph that a plain line cannot write:

- `::paragraph` alone is an empty paragraph, such as an empty line in the
  Confluence editor. With a `localId` it is `::paragraph{localId=...}`.
- `::paragraph[ text]` holds text that starts with a space or a tab, or is only
  whitespace (such as a lone no-break space), which a plain line would lose. Its
  content is markdown.

ADF to JFM conversion writes these forms, including for an empty paragraph in a
`:::td` or `:::th` cell. In a pipe table, an empty paragraph is an empty cell.
`\::paragraph` at the start of a line is the text `::paragraph`.

### Container Directives

Syntax: `:::name{attrs}` ... `:::`

Used for block-level containers wrapping other content:

```markdown
:::panel{type=info}
This is an informational panel with **rich** content.

- Item one
- Item two
:::
```

- Three or more colons to open
- Closed by matching colon count with no name
- Content between open/close is parsed as markdown
- Attributes are optional
- `:::tr`, `:::th` and `:::td` are read only inside `:::table`, `:::column`
  only inside `:::layout`, and `:::caption` only directly after an image or
  inside `:::table`. One of these anywhere else, or a name JFM does not have, is
  an error: write `\:::name` to keep such a line as text
- `:::layout` holds only `:::column`s, `:::table` only `:::tr` rows and a
  `:::caption`, and `:::tr` only `:::th` and `:::td` cells. Any other line there,
  besides a blank line or a closing fence, is an error

### Attribute Syntax

Attributes follow Pandoc-style `{key=value flag}` syntax:

```
{type=info}                          # simple key-value
{title="Release notes"}              # quoted value with spaces
{bg=#DEEBFF numbered}               # mixed key-value and flag
{title="What does \"done\" mean?"}   # quotes inside a quoted value
{params='{"jql":"project=PROJ"}'}   # single-quoted JSON value
{params='{"title":"John\'s page"}'}  # a single quote inside it
```

- Keys: alphanumeric, hyphens, underscores
- Values: unquoted or quoted (single/double). An unquoted value stops at
  whitespace or `}`; a quote starts a quoted value only right after the `=`.
- In a double-quoted value a backslash stands before the character it escapes
  (`\"`, `\\`, `\[`), and `\n` and `\r` are line breaks.
- In a single-quoted value, used for JSON, only `\'` and `\\` are escapes. Any
  other backslash is itself, so JSON escapes such as `\"` and `\n` pass
  through.
- Flags: bare words treated as boolean true
- Each directive reads only the attributes this specification gives it, and
  `:::layout` and `:::decisions` read none. An attribute it does not read, one
  written as a flag where it reads `key=value` or the other way round, a
  second value of one it reads once, or a value it cannot use, such as
  `:::column{width=half}`, is dropped with a
  [warning](#conversion-warnings)
- ADF to JFM conversion quotes and escapes any string value that needs it, so
  every value survives a round trip

## Markdown to ADF Conversion

The converter uses a line-oriented parser that processes blocks in order:

1. Headings (`# ` through `###### `)
2. Horizontal rules (`---`, `***`, `___`)
3. Container directives (`:::name{attrs}` ... `:::`)
4. Fenced code blocks (`` ``` `` or `~~~`)
5. Tables (pipe-delimited with separator row)
6. Blockquotes (`> `)
7. Lists (`- `, `* `, `+ `, `1. `, `- [ ] `, `- [x] `; see [List markers](#list-markers))
8. Leaf directives (`::name[content]{attrs}`)
9. Images (`![alt](url)`)
10. Paragraphs (default fallback)

A paragraph ends at a line that is a block of its own, with or without a blank
line before it: among others an image, a leaf directive, the header row of a pipe
table (a line starting `|` with a separator row such as `|---|` under it), or the
opening line of `:::panel`, `:::expand`, `:::nested-expand`, `:::layout`,
`:::decisions`, `:::table` or `:::extension`. A line indented two spaces after a
hard break is still the paragraph's text.

### List markers

A bullet item starts `- `, `* ` or `+ `, and an ordered item a number followed
by `. ` (`3. `). Two things differ from CommonMark:

- `1) ` is not a list marker, so `1) a` is a paragraph holding the text `1) a`.
  Write `1. a` for an ordered list.
- Bullets written with different markers are one list: `- a`, `+ b` and `* c`
  on consecutive lines are three items of one `bulletList`, where CommonMark
  would start a new list at each change of marker. Separate lists with an
  attributes line, such as `{list=separate}` (see [`list=separate`](#listseparate)).

A task item is a bullet with any of the three markers followed by `[ ] `
(`TODO`), or `[x] ` or `[X] ` (`DONE`). ADF to JFM conversion writes every
bullet as `- `, every task as `- [ ] ` or `- [x] `, and an ordered list from
the number it starts at.

A `taskList` nested in another is written indented under the item before it,
and ends in an attributes line when it has a `localId`. Task items indented
under an item are read as such a nested `taskList`, which follows the item in
the outer list, whether the item has text or not: `- [ ]` followed by
`  - [x] a` is an empty `taskItem` and then a `taskList` holding `a`. ADF has
no task item that holds task items (the schema refuses a `taskItem` inside a
`taskItem`, and so do Confluence and Jira), so a `taskItem` holding `taskItem`s,
when one is read, is written the same way and reads back as the valid list.

### Conversion warnings

What the conversion drops is reported as a warning, which does not stop the
conversion. So are [delimiters left as text](#delimiters-left-as-text) which
look meant as formatting:

- an image's title (`![alt](url "title")` or `![alt](url (title))`), which ADF
  has no place for;
- the address of a file image, one with `type=file` or an `id`, such as the
  `https://example.com/a.png` of `![a](https://example.com/a.png){id=…}`: ADF
  finds a file by its `id`, and has no place for an address;
- the address of an image inside a link, which keeps only its alt text;
- a link on an inline node that cannot carry one, such as a mention;
- a `:::tr` row with no cells, which Confluence refuses;
- a `\` ending a block that is read as a `hardBreak` because it is in a form
  earlier versions wrote (see [Hard breaks](#hard-breaks));
- an attribute that a span or a pipe-table cell's `{…}` prefix does not read,
  such as the `color` of `[x]{underline color=#ff0000}` or the `foo` of
  `| {foo=1} x |`, or a second value of a key it reads once
  (`:span[x]{color=#ff0000 color=#00ff00}`). Each one gets its own warning,
  which names it and quotes the span or cell, with long text shortened (see
  [Inline Attribute Marks](#inline-attribute-marks) and
  [Pipe Tables](#pipe-tables-gfm));
- an attribute that a directive does not read, such as the `foo` of
  `:::td{foo=1}`, `:::panel{type=info foo=1}` or `:status[x]{color=blue foo=1}`,
  or a second value of a key it reads once (`:::expand{title=A title=B}`);
- a value that a directive or a pipe-table cell reads but cannot use: a
  `colspan`, `rowspan`, `border-size` or `width` that is not a number, a
  `colwidth` with a width that is not one, a table's `numbered` with a value
  other than `false`, or a `fragmentName` without a `fragmentLocalId`. Such a
  value is read as if it were not written: `| {colspan=two} x |` is a cell
  with `{}` attributes, and the conversion warns that it ignored
  `colspan=two`;
- an attribute that a block image's `{…}` does not read, such as the `foo` of
  `![a](https://example.com/a.png){foo=1}`, or a value it cannot use, such as
  a size that is not a number (`imageWidth=abc`). A file image and an external
  image read different keys (see
  [`mediaSingle` with Image](#mediasingle-with-image)), and the warning for a
  key the other kind reads says which to write instead;
- an attribute that a block attribute line does not read under the block it
  follows, such as the `foo` of `{align=center foo=1}` under a paragraph or
  the `order` of `{order=2}` under a code block, or a value it cannot use: an
  `indent` or `order` that is not a whole number, a `breakoutWidth` that is
  not a number or has no `breakout`, a `wrap` or `hideLineNumbers` other than
  `true` or `false`, or a `list` other than `separate` (see
  [Block Attributes](#block-attributes)). A `{…}` line none of whose
  attributes can be read under its block is not an attribute line at all but
  text, so it loses nothing and gives no warning.

  As for spans, each one gets its own warning, which names the attribute and
  quotes the directive, cell, image or attribute line, with the text between
  its brackets, or an image's alt text, shortened (see
  [Attribute Syntax](#attribute-syntax)). A `:mention` or `:extension`
  with text between its brackets does not read a `text` attribute, which
  stands in for empty brackets, so the warning for it says to leave them
  empty. Every attribute ADF to JFM conversion writes is one its directive,
  image or attribute line reads, so converting a document to JFM and back
  gives none of these warnings.

The CLI prints each on stderr as a `warning: …` line. The MCP tools return
them with their result, so that a caller that cannot see the server's stderr
still learns what was lost: as one more text content block after the tool's
output, a YAML list under `warnings:` of double-quoted strings, which also
follows the error text of a failed call (see [Warnings](../mcp.md#warnings)).
This includes dry runs and `atlassian_convert`. A Confluence create's or comment's warnings
about link titles and `href`s (see [Links](#links)) and about [table cell
borders](#cell-borders) are given the same way; a
page write gives them with its other warnings, which an MCP write tool lists
under `warnings` in a dry run's YAML and puts at the start of a write's result
as `warning:` lines.

An image, or a linked image, is a block when its line holds nothing but it and
its `{attrs}`. A line with other text beside the image is a paragraph, in which the
image is read as a link: `see ![logo](https://example.com/a.png)` is the text
`see ` and a link `logo`, and an image with no alt text is a link whose text is
its URL. An image with no URL, such as a file attachment, cannot be a link and
stays as written. Write `\![` for a `!` before a link.

#### Delimiters left as text

`*`, `_` and `~~` that pair with nothing stay on the page (see [Bold, italic
and strikethrough](#bold-italic-and-strikethrough)). The conversion warns of
the first such place in each paragraph, heading, cell or other stretch of text
where they look meant as formatting. The warning names the run, quotes the text
around it, says what can have left it over and gives the escape that keeps it
as text:

```text
Left `**` as text in `**Note: **text`, where it pairs with nothing, which a
space or punctuation just inside it can cause, so move those outside; read the
page again if an earlier version saved this file, or, if the `**` is meant as
text, write `\*\*` or use a code span
```

A warning is given when two or more delimiters are left

- inside bold, italic or strikethrough, even between spaces, as in
  `**a****b**` or `*b ** c*`;
- with another run of `**` (or `__`, or `~~`) that they look meant to pair
  with, the first having text after it or the second text before it, as in
  `**Note: **text`, `**Note:**text`, `costs ~~5 and ~~6` and
  `**see ****[docs](url)**`; or
- beside two single `*` which are left too (`*b **b *`), or at the start or
  end of a word where a `***` run made emphasis (`**a****a***a*`).

So are two `_` left as text, each beside a `**` (`**a **_**b**_`), as an earlier
version wrote italic around bold.

A single `*` or `_` is far more often ordinary text, so it takes two of the same
character: one that looks to open italic, with a space, a bracket, a quote or a
letter beyond ASCII (or nothing) before it and the start of a word after it,
and a later one left over that

- follows a space and comes before a word, where the text ahead of the space
  ends a phrase (as with `:` or `.`) or, for `*` only, a word other than `and`
  and `or`: `*Note: *text`, and `*b *a` as earlier versions wrote italic ending
  in a space;
- follows such a space at the end of the text, or stands between spaces after
  a phrase: `*Note *`, `*Note: * text`; or
- stands between punctuation ending a phrase, other than `.`, and a word:
  `*Note:*text`.

A run that comes before a digit closes nothing, as in the footnote marks
`*1 *2`. A warning is also given for a `*` or `_` with a space just inside it,
followed by one that ends the single word beyond that space: `a * note* b`.

No warning is given for a single stray run (`**kwargs`, `2**10`, `~~5`, `*args`),
for runs between spaces outside bold, italic and strikethrough (`a ** b ** c`,
`a ~~ b ~~ c`, `a * b * c`), for runs
touching a `/` (`**/*.md`, `src/*`), for `__` inside a word or beside a single `*`
(`*__*.py`), for an `_` beside a `*` (`log_*`), for globs (`*.md and *.rs`),
for names in a list (`*args and *kwargs`, `int *a, *b`), for footnote marks
(`price* and tax*`), or for escaped delimiters and code spans. The test is of
how the text looks, so two unrelated runs in one stretch of text can warn
(`**args and **kwargs`, `use *args with *kwargs`): escape them or use code
spans. It can also miss delimiters that only look meant as formatting, such as
italic ending in a comma and a space or `_word _word`, and cannot tell when
delimiters pair other than as intended. What ADF to JFM conversion writes gives
no such warning.

### Blocks in List Items

The text of a list item is its first paragraph, and lines indented two spaces
under it are further blocks of the item. When the marker line itself holds the
start of a block, that block is the item's first one, and the indented lines
belong to it:

````markdown
- ```rust
  fn main() {}
  ```
- ![alt](https://example.com/a.png)
  :::caption
  Caption text
  :::
- ::extension{type=com.example key=toc}
- - an item of a list inside the item
  - and another
````

This applies to code fences, images, leaf directives, the containers listed
above, and list markers (`- - x`, `- 1. x`). To start an item's text with one of
these, escape it: `- \- not a list`. ADF's content rules still apply, so a panel
or card in a list item is rejected when the document is validated. A marker line
holding only dashes or asterisks, such as `- - -`, is not a list. A task
item holds only text, so `- [ ] - x` is the text `- x`.

Inline content within paragraphs is parsed for:
- Bold, italic, code, strikethrough (see [Bold, italic and
  strikethrough](#bold-italic-and-strikethrough))
- Links and bare URLs
- Inline directives (status, date, mention, emoji)
- Bracketed spans for underline and inline comments (`[text]{underline}`,
  `[text]{annotation-id=...}`), and `:span` for colour, background and
  sub/superscript (`:span[text]{color=#rrggbb}`); see
  [Inline Attribute Marks](#inline-attribute-marks)

### ADF to Markdown

Block nodes are rendered to their markdown equivalents. Inline nodes
have marks applied (bold, italic, etc.) and semantic nodes render as
directives.

### Block Attributes

Block-level attributes can follow a block on a separate line:

```markdown
# Section Title
{align=center}
```

Supported attributes: `align`, `indent`, `breakout` (with `breakoutWidth`),
`fontSize`, `localId`, `order` (on `orderedList`), `wrap`, `hideLineNumbers`
and `uniqueId` (on a code block), and `list` (on any list).

`indent` and `order` are whole numbers, `breakoutWidth` a number, `wrap` and
`hideLineNumbers` `true` or `false`, and `list` only `separate`. An attribute
the line does not read under its block, or a value it cannot use, is dropped
with a [warning](#conversion-warnings). The line holds nothing but its `{…}`:
a line with text after it, such as `{align=center} more`, is text.

`align`, `indent`, `breakout` and `fontSize` are marks, and a block takes only
those in this table where it stands (a Jira write takes fewer, see "Marks Jira
refuses" below). Any other is refused before any request, in JFM and
in ADF input: Confluence drops it while saying the write succeeded (for a list
it also appends a junk
`__confluenceADFMigrationUnsupportedContentInternalExtension__` block to the
page), and Jira refuses the write with an opaque 400.

| Block                                                      | Where                                                                    | Marks it keeps                  |
|------------------------------------------------------------|--------------------------------------------------------------------------|---------------------------------|
| paragraph                                                  | top level, layout column                                                 | `align` or `indent`, `fontSize` |
| paragraph                                                  | table cell or header                                                     | `align`, `fontSize`             |
| paragraph                                                  | list item, panel, expand, nested expand, bodied macro                    | `fontSize`                      |
| paragraph                                                  | quote                                                                    | none                            |
| heading                                                    | top level, layout column, table cell or header                           | `align` or `indent`             |
| heading                                                    | panel, expand, bodied macro                                              | none                            |
| code block                                                 | top level, quote, panel                                                  | `breakout`                      |
| code block                                                 | list item, layout column, expand, table cell or header, bodied macro     | none                            |
| expand                                                     | top level                                                                | `breakout`                      |
| layout section                                             | anywhere                                                                 | `breakout`                      |
| panel                                                      | top level                                                                | `breakout`                      |
| panel                                                      | layout column, expand, nested expand, table cell or header, bodied macro | none                            |
| rule                                                       | top level, panel, bodied macro                                           | `breakout`                      |
| rule                                                       | layout column, expand, nested expand, table cell or header               | none                            |
| list, task list, decision list, quote, nested expand       | anywhere                                                                 | none                            |

A paragraph or heading takes `align` or `indent`, not both: Confluence answers
both with a 500. "Quote" in the paragraph row that takes none means a paragraph
directly in one: the paragraph of a list item in a quote is in a list item, and
keeps `fontSize`.

The Confluence editor puts `{breakout=wide breakoutWidth=760}` on every panel
and divider it inserts, so a panel and a rule take `breakout` where Confluence
keeps it although the pinned schema gives neither any marks: a page holding one
writes back as it was read.

```markdown
---
{breakout=wide breakoutWidth=760}
```

**Marks Jira refuses.** Some of these marks Jira answers with an HTTP 400 that
names neither the mark nor the node. A Jira description, comment, worklog
comment or rich-text field holding one is refused before it is sent, by the CLI
and the MCP tools, with an error that names both. This applies to a body copied
from a Confluence page, too. Dry runs refuse it as well, except for field values
that a dry run which cannot read the site leaves unchecked. A bulk create with
such a description creates nothing.

| Mark                        | Refused on, in Jira                         |
|-----------------------------|---------------------------------------------|
| `breakout`                  | any panel or rule                           |
| `breakout`                  | a code block directly in a quote or a panel |
| `fontSize`                  | a paragraph directly in a quote or a panel  |
| `border`, `backgroundColor` | a table cell or header                      |
| `annotation`                | an inline node other than text (see below)  |

Jira keeps `breakout` on a code block, an expand and a layout section at the
top level, and `fontSize` on a paragraph elsewhere, in a list in a quote or
panel included. A cell's `bg=` is its `background` attribute, not a mark, and
is kept. An inline comment's `annotation` is kept on text, and refused on a
`date`, `emoji`, `hardBreak`, `inlineCard`, `inlineExtension`, `mention`,
`placeholder` or `status`; remove the `[…]{annotation-id=…}` span around the
node. These refusals are for Jira writes only. A paragraph directly in a quote
takes no `fontSize` in a Confluence write either, as the table above says.

**An attrs line ends a list.** A list runs until a line that is not one of
its own items, and a trailing `{…}` line is such a line — so the attrs
belong to the list above it and a list that follows starts fresh:

```markdown
- a
{localId=list-1}
- b
```

is two `bulletList`s, the first with a `localId`.

#### `list=separate`

A CommonMark *loose* list — items separated by blank lines — is one list, so
JFM reads a blank line between two items as the author's spacing and keeps
parsing the same list. Two ADF lists that are genuinely separate siblings
would otherwise come back as one, so the renderer ends the first of the pair
with a `{list=separate}` marker:

```markdown
- first list
{list=separate}

- second list
```

The marker sits on the list that **ends**, not the one that starts, because
ending the list is what it does; it carries no ADF meaning of its own and
never appears in the resulting ADF. It composes onto the same attrs line as
the others, e.g. `{order=1 list=separate}` or `{localId=… list=separate}`,
and for a nested list it is indented with the list it belongs to.

It is emitted only where the parser would in fact have fused the two: a
bullet or task list followed by a bullet or task list (one list loop parses
both, and a checkbox marker would flip a `bulletList` into a `taskList`), or
an ordered list followed by an ordered list. A list that renders no items never
gets a marker.

Where no blank line comes between two lists, as inside a blockquote or a list
item, any two ordered lists fuse.

Across a blank line, two ordered lists fuse when the second continues the
first's numbering **or** restarts at `1.` — CommonMark treats `1.` as a "don't-care"
number, and `1. 1. 1.` is the idiomatic way to write a list numbered by
position. A restart at any other number — `1. a`, `2. b`, blank, `5. c` — is
read as authored and stays two lists so the `5` survives. That is a
deliberate deviation from CommonMark, which would fuse the two and renumber
the item to `3`, discarding the authored number.

### Inline Attribute Marks

Two kinds of span carry the text marks that have no markdown syntax, and each
reads its own attributes:

| Span                 | Attributes it reads                             | Marks                                    |
|----------------------|-------------------------------------------------|------------------------------------------|
| `[text]{attrs}`      | `underline`, `annotation-id`, `annotation-type` | `underline`, `annotation`                |
| `:span[text]{attrs}` | `color=#rrggbb`, `bg=#rrggbb`, `sub`, `sup`     | `textColor`, `backgroundColor`, `subsup` |

- The attributes a span reads can be combined in it:
  `:span[x]{color=#ff0000 bg=#ffff00}`, or `[x]{underline annotation-id=...}`.
- A span ignores any other attribute, so `[x]{underline color=#ff0000}` is
  underlined and has no colour. The conversion gives a
  [warning](#conversion-warnings) for each attribute a span ignores. It names
  the attribute and the span, and when the other kind of span reads the
  attribute, the warning says to nest one span in the other. A flag written
  as a key is not read either: `[x]{annotation-id=a1 underline=yes}` has a
  comment and no underline, and warns of `underline=yes`. Nor is a second
  value of a key (`color`, `bg`), or an `annotation-type` with no
  `annotation-id` for it. Text that is not a span (below) gives no warning,
  since it is kept as written.
- A bracketed span needs `underline` or `annotation-id` (`annotation-type`
  defaults to `inlineComment`), and a `:span` at least one of its four. Without
  them it is not a span, and stays as written: `[x]{color=#ff0000}`, `[x]{sub}`
  and `:span[x]{}` are text.
- A colour is `#rrggbb`, or `#rgb`, which is stored as `#rrggbb`; any other is
  refused when the document is validated (see the Colours note under
  [Supported Marks](#supported-marks)). In
  `:span[x]{underline}` only the bracketed part `[x]{underline}` is a span, so
  it reads as the text `:span` followed by an underlined `x`.
- To give text marks from both, put one span inside the other:
  `[:span[x]{color=#ff0000}]{underline}` is underlined red `x`, and is how ADF
  to JFM conversion writes it.
- The text of either span is markdown: `[**bold**]{underline}`.

#### Underline

```markdown
[underlined text]{underline}
```

#### Annotation (Inline Comments)

Confluence inline comments attach an `annotation` mark to highlighted text.
The mark links the text span to a comment thread stored in Confluence's
comment system. JFM preserves these marks for round-trip fidelity:

```markdown
[highlighted text]{annotation-id="abc123" annotation-type=inlineComment}
```

- `annotation-id`: the annotation identifier (required)
- `annotation-type`: the annotation type, typically `inlineComment` (written
  by ADF to JFM conversion; `inlineComment` when left out)
- Annotations can coexist with other marks (bold, italic, etc.):
  `[**bold comment**]{annotation-id="abc123" annotation-type=inlineComment}`
- A bracket of the highlighted text that has no partner is escaped, as in any
  bracketed or `:span` wrapper: `[item 12\] in the list]{annotation-id=...}`
- Keep the span when editing a page: a write whose body drops the span of an
  open comment is refused (see [Inline Comments](#inline-comments)). A span
  the document never had, as its `comment_markers` shows, is put back where
  that is certain.

## Panels and Layouts

- `:::panel` takes `type`, `icon`, `iconId`, `iconText` and `color` (the
  `panelType`, `panelIcon`, `panelIconId`, `panelIconText` and `panelColor`
  attributes).
- `type` is `info`, `note`, `tip`, `warning`, `success`, `error` or `custom`.
  JIRA keeps a `tip` panel as it is; Confluence stores it as `info`.
- `:::column` takes `width`, `valign` (`top`, `middle` or `bottom`) and
  `localId`.

## Decision Lists

```markdown
:::decisions
- <> Use PostgreSQL {localId=d-1}
- <> Which queue? {localId=d-2 state=UNDECIDED}
- <> Adopt the new API\
  from the next release {localId=d-3}
:::
{localId=list-1}
```

Each item is one `- <>` line holding inline content. The text after a hard break
goes on the next line, indented two spaces (see [Hard breaks](#hard-breaks) for
one that ends the item). A `{...}` block that the item's text
ends with holds its `localId` and its `state`, which is `DECIDED` when absent.
Braces that are text there are written `\{...}` when they could be taken for it.
Any other line inside `:::decisions` is an error.

## Smart Link Cards

| ADF Type     | Directive       | Attributes                                                              |
|--------------|-----------------|-------------------------------------------------------------------------|
| `inlineCard` | `:card[url]`    | `localId`, `data`                                                       |
| `blockCard`  | `::card[url]`   | `layout`, `width`, `data`, `datasource`; `localId` on the line below    |
| `embedCard`  | `::embed[url]`  | `layout`, `originalHeight`, `originalWidth`, `width`; `localId` likewise |

- `layout` is one of `center`, `wide`, `full-width`, `wrap-left`,
  `wrap-right`, `align-start` and `align-end`. An `::embed` that names none gets
  `center`, since Confluence and JIRA refuse an embed card without one.
- On a `::card`, `layout` and `width` belong to a datasource card: Confluence
  discards them from a card that has only a URL.
- `data` and `datasource` hold JSON.
- A card needs a URL, `data` or, for `::card`, a `datasource` (which needs
  `id`, `parameters` and `views`). A card with none of these is rejected when the
  document is validated.
- A JIRA issue table is a `::card` with a `datasource`:

```markdown
::card[https://example.atlassian.net/issues/?jql=project%20%3D%20ABC]{layout=center width=100.0 datasource='{"id":"...","parameters":{"cloudId":"...","jql":"project = ABC"},"views":[{"type":"table","properties":{"columns":[{"key":"key"},{"key":"summary"}]}}]}'}
```

A card with an attribute the directive does not have is preserved as
`adf-unsupported` JSON.

A bare `http://` or `https://` URL in text is an `inlineCard` too, except in the
text of a mark such as bold or a link. (ADF to JFM conversion writes a card as
`:card[url]`, and a URL that is text as `\https://...`.) A bare URL ends at white
space, `)`, `]` or `>`, or where [emphasis around
it](#bold-italic-and-strikethrough) closes, and leaves off any `.`, `,`, `;`,
`!` and `?` at its end. A backslash left at its end then belongs to what follows,
which it [escapes](#backslash-escapes): `https://example.com\ now` is a card and
the text ` now`, and `https://example.com\.` is a card and a `.`. Backslashes
pair up, so an even number of them stays in the URL, as does a backslash that
ends a block.

## Table Rendering Modes

Tables use one of two rendering modes depending on cell complexity:

### Pipe Tables (GFM)

Used when every cell holds one paragraph of inline content (no hard breaks, no
cell marks such as `border`, no paragraph `localId`), every cell of the first
row is a `tableHeader` and no other cell is, each paragraph's only mark is the
alignment of its column's header (none, `center` or `end`, which the separator
row gives), and the table has no caption and no row `localId`:

```markdown
| Header 1 | Header 2 |
| --- | --- |
| cell | cell |
```

As in GFM, the spaces and tabs around a cell's text are padding, so a table can
be aligned: `| a    |` holds `a`. They are padding in the separator row too. A
no-break space, or other white space, is text.

A `\|` is a pipe in a cell's text, not a separator. The `|` that closes a row may
be left out, so a row ending in `\|` has none: `| x | a\|` has the cells `x` and
`a|`, and the compact `|C:\|` holds `C:|`. At the end of a row, backslashes pair
up: after an even number of them the `|` closes the row, so `|C:\\|` holds `C:\`,
and after an odd number it is a pipe in the last cell. Between two cells a `|`
after a backslash is a pipe however many come before it, as code with a `\|` in
it needs, so put a space before a separator that follows a backslash:
`| C:\\ | x |`.

Text that starts or ends with a space or tab has it escaped, as ADF to JFM
conversion writes it:

```markdown
| \ indented | trailing\  |
| --- | --- |
```

The space before the closing `|` is padding even after a backslash, so in
`| C:\ |` the backslash is text. With more white space than that, the backslash
escapes the first of it: `| trailing\    |` is `trailing` and one space. A
table formatter that cuts that escaped space and pads with only one leaves the
backslash as text. In a cell, write a backslash that is text as `\\`, which no
padding changes.

A pipe-table cell can still carry attributes. They go in braces at the start of
the cell, and are the same as a directive cell's (`colspan`, `rowspan`, `bg`,
`colwidth`, `valign`, `localId`):

```markdown
| {colspan=1 rowspan=1} Header | Other |
| --- | --- |
| {bg=#ff0000 colwidth=120} red cell | {valign=top} cell |
```

- Confluence adds `colspan=1 rowspan=1` to a table's cells when an inline
  comment is placed in it, so most commented tables are read this way.
- `{}` is a cell whose `attrs` is an empty object, kept so that it writes back
  as it was read.
- A `{...}` at the start of a cell that reads as attributes always is the
  cell's attributes, so text that would read so is written `\{` (`| \{x} |`).
  An attribute the cell does not read is ignored with a
  [warning](#conversion-warnings) that names it: `| {foo=1} x |` is a cell
  with `{}` attributes, and the conversion warns that it ignored `foo=1`. So
  is a value the cell cannot use, such as `{colspan=two}`.
- An empty paragraph is an empty cell (`|  |`).

### Directive Tables

Used for any other table: when a cell holds more than one paragraph, a hard
break, a code block, a list or a `border` mark, a paragraph has a `localId`, an
indentation or an alignment other than its column header's, a row has a
`localId`, or the table has a caption:

```markdown
::::table{layout=default}
:::tr
:::th{colspan=2}
Header spanning two columns
:::
:::
:::tr
:::td{bg=#e6fcff valign=top}
Cell with attributes
:::
:::td
Simple cell
:::
:::
::::
```

A table's caption is a `:::caption` after its rows. It converts to ADF and
back, but Atlassian's published schema has no table caption and Confluence
Cloud refuses a page that has one, so validation rejects the document and it
cannot be written to a page.

Table-level attributes are `layout`, `width`, `numbered`/`numbered=false` (the
`isNumberColumnEnabled` attribute), `displayMode` and `localId`, and a
`fragment` mark is written `fragmentLocalId=... fragmentName=...`. They go on
the `::::table` line, or on the line after a pipe table.

Cells take `colspan`, `rowspan`, `bg`, `colwidth`, `valign` and `localId`, and
a directive cell `border-color` and `border-size` too. `colspan`, `rowspan`,
`border-size` and the table's `width` are numbers, `colwidth` is numbers
separated by commas, each of which must be one, and `numbered` is a flag or
`numbered=false`. A value that is not, or an attribute a table, row, cell or
caption does not take, is dropped with a [warning](#conversion-warnings), on
the `::::table` line and on the line after a pipe table alike.

A pipe table's first row is its header row, and its separator row gives every
cell of a column the alignment of its header. A table whose first row is not all
headers, in which some cell differs from its column, or whose rows have
`localId`s, is written in directive form.

### Cell Borders

Neither product stores a border on a table cell or header cell
(rust-works/jiraiya#502), although a directive cell takes `border-color` and
`border-size` and the conversion writes the `border` mark they give:

- Confluence drops the mark from a page, a blog post and a comment, saying the
  write succeeded, so the cell shows no border and reads back without one. A
  page write, a create and a comment warn that it will not be stored, and still
  send it.
- Jira refuses a description holding one with an HTTP 400 that says only that
  the document is not valid ADF, so a Jira write holding one is refused before
  it is sent, with the [other marks Jira refuses](#block-attributes).

The same goes for a `backgroundColor` mark on a cell, which only ADF input can
give: set the cell's `background` attribute (`bg=`) instead, which both keep. A
[border on an image](#border-mark-on-media) is stored by Confluence.

## Media Nodes

### `mediaSingle` with Image

File-hosted media:

```markdown
![alt](){type=file id=UUID collection=NAME width=800 height=600}
```

To embed an attachment uploaded to a Confluence page (or blog post):

1. Upload the file with `jiraiya confluence attachment upload <pageId> <file>`
   (or `confluence_attachment_upload` over MCP). On Cloud, the command prints
   the attachment's media `file_id` UUID (and MCP returns it as `file_id` in
   YAML); if needed, `jiraiya confluence attachment list <pageId> -o yaml`
   lists each attachment's `file_id`. Use that media UUID as `id`, not the
   attachment's `att...` ID.
2. Reference it with `collection=contentId-<pageId>`:

   ```markdown
   ![Diagram](){type=file id=UUID collection=contentId-12345678}
   ```

   For a non-image file (such as a PDF or text file), use `:media-inline`
   instead: `:media-inline[]{id=UUID collection=contentId-12345678}`.
3. Write the page with `jiraiya confluence write <pageId> page.md` (or
   `confluence_write`). `confluence push` automates this for local markdown
   image links when pushing a directory tree.

#### Embedding attachments by name

The `id` of a file image is the file's Media Services UUID, which neither
product shows as the attachment's ID:

| Product    | Media `id`                                                         | `collection`         |
|------------|--------------------------------------------------------------------|----------------------|
| Jira       | named only by the redirect of `GET /rest/api/3/attachment/content/{id}` | empty (`collection=`) |
| Confluence | the attachment's `fileId` (`file_id`)                              | `contentId-<pageId>` |

The write tools and commands that take one JFM body resolve it for you, as do
a section edit (`patch`) for its new content and an interactive `edit`. An
image whose target is `attachment:` followed by an attachment ID or an exact
filename names an attachment of the issue, page or blog post being written, and
is rewritten into the file image before the body is converted:

```text
![Step 1](attachment:dcs33220_01.png){width=400}

![Step 2](attachment:246725)
```

is sent as

```markdown
![Step 1](){type=file id=0f6c2a1e-1111-2222-3333-444455556666 collection= width=400}

![Step 2](){type=file id=7d3b9c4e-aaaa-bbbb-cccc-ddddeeeeffff collection=}
```

- An image that shares its line with other text is embedded as
  [inline media](#an-image-among-other-text), and one in a caption is not
  embedded at all.
- An ID is matched first, then an exact filename. Several Jira attachments of
  one name resolve to the newest (the highest ID), with a warning. Confluence
  holds one attachment per name on a page.
- A reference that matches no attachment fails the write, listing the
  attachments there, and nothing is sent.
- Attributes written after the image (`width`, `layout`, …) are kept;
  `type`, `id` and `collection` are replaced.
- Images in fenced code blocks, inline code and captions are left alone.
- Every other write (`create`, `confluence push`, an ADF body, a field value,
  a template body) embeds no `attachment:` reference and refuses one before writing anything, naming it: sent as it is,
  it would be a broken external image. So is a `jira clone` of an issue whose
  description or rich-text field holds one. The scheme is matched without
  regard to case. In a template body in storage format, only the `<ri:url>` of
  an `<ac:image>` is checked: other markup that names such a URL, such as an
  HTML `<img>`, is sent as it is.
  One among other text in a JFM body is a link rather than an image, and is
  [only warned of](#an-image-among-other-text).
- One such image that the content holds already, left there by an earlier
  write, may be written back, as many times as it is held and no more, by: a
  section edit (`patch`), an interactive `edit`, a `confluence push` of a page
  already pushed, an ADF body (of a description, page, blog post or comment
  being edited), a field value given to `jira write --set-field`, `jira_edit`
  or `jira_write` `fields`, a template update, and an inline comment
  re-anchor. So the rest of such content can still be edited, and the image
  removed or replaced. A bulk edit, a transition's fields and anything that
  creates content (a `create`, a new comment or reply, a page from a template,
  a clone) refuse it all the same. A JFM body given to a `write` or comment
  command has its references resolved as above, held or not.
- A `patch` and an interactive `edit` resolve them too, but leave one that
  matches no attachment as it is, with a warning, when the content holds it
  already (in a section edit, only when it replaces a section: an append adds
  what it names). One that now matches an attachment is embedded, so uploading
  the file and accepting the same text repairs the image. An interactive `edit`
  that leaves the body as it was embeds nothing and sends the body as it was
  read.
- An `attachment:` reference is matched as the link is read: its backslash
  escapes are resolved, so `attachment:shot \(1\).png` names `shot (1).png`,
  and a title on it is dropped, with a warning.
- Nothing is embedded in, or uploaded for, a part of a document that is not
  written: the body section of a field the edit screen lacks, or one that
  `--set-field` or `fields` replaces, in `jira write`, `jira_write` and
  `jira edit`, and in an interactive `jira edit` also a description or section
  left as it was.
- With `upload_images` (MCP) or `--upload-images` (CLI), an image whose target
  is a local path, `![shot](img/shot.png)`, is uploaded as an attachment and
  embedded the same way. The path is relative to the directory of the body
  file (`body_path`, `content_path` or the input file), and must stay inside
  it: an absolute path, a symbolic link, or a path that leads out of the
  directory (by `..` or through a linked directory) is refused, so an inline or
  stdin body embeds no local image. For an interactive `edit`, the body file is
  the document being edited, in a temporary directory that `edit` prints and
  deletes, with everything in it, when the session ends: copy an image there to
  name it. Only a file with an image extension (`png`,
  `jpg`, `jpeg`, `gif`, `webp`, `svg`, `bmp`, `tif`, `tiff`, `ico`, `avif`,
  `heic`) of at most 25 MiB is uploaded. A path with percent escapes, such as
  `my%20shot.png`, is read as follows. A relative path that as written has one
  of these extensions and names something there is taken as written. Otherwise
  it is decoded, once, and the decoded path is used when it is rooted (and so
  refused), or has one of these extensions and names something there; if not,
  the path is taken as written. A path that does not decode (a `%` before two
  characters that are not both hex digits, or bytes that are not UTF-8) is also
  taken as written. So `photo%2Epng`, which as written has no image extension,
  means `photo.png` when that exists, even beside a file literally named
  `photo%2Epng`.

  A `?` or `#` in a local image path can be part of a file's name, or start a
  query or fragment that is not part of it, as in `shot.png?v=2`. A path that,
  read as above, is relative, has an image extension and names something there
  is that file, so `shot#2.png` is the file `shot#2.png`. Otherwise the parts of
  the target before each `?` and `#` are read the same way, the longest first,
  and the first that names such a file is used, so `shot#2.png?v=2` is also
  `shot#2.png`. A path with a `..` after its first `?` or `#` is not picked over
  a shorter one, so `shot.png#/../other.png` is `shot.png`. When none names a
  file, the error is about the shortest part with an image extension
  (`gone.png?v=2` reports that `gone.png` does not exist), or about the whole
  path when no part has one. Only a `?` or `#` written as itself counts: `%3F`
  and `%23` are characters of a name. A target that starts with `#`, such as
  `#top`, is an anchor and is not uploaded unless it, or a part of it before a
  later `?` or `#`, has an image extension (`#1.png`); `confluence push` refuses
  an anchor used as an image. The rules above apply to whichever path is used.

  A file of the same name and size as an attachment already there reuses it,
  and a file named twice is uploaded once.
  A dry run uploads nothing and lists what it would upload. `jira write`,
  `confluence write` and `confluence blog write`, which ask before writing, first list the files and ask
  before uploading them, unless `--force`; their question before the write then
  says how many images were uploaded and will stay if the answer is no.
  Without the flag, local paths are sent as they are.
- What is uploaded is what was checked. Each image is read from a file opened
  where its path was checked to lead: a link put at the path, or in place of
  one of its directories, since then is refused, not followed. The body file's
  directory is resolved once, when the command comes to the images, so it too is
  not followed if a link replaces it after that. Each image is read before
  anyone is asked to approve the upload, and what was read is what is sent; all
  the new images of the body are held in memory until then. This does not tell
  apart a hard link to a file outside the directory, a file system mounted
  inside it, or a directory moved into the place of another, which are all
  files of the directory to these rules; it does not stop a write into an image
  before it is read; and it does not notice the body file's directory having
  been replaced between reading the body and coming to its images.
- `confluence push` uploads the local images of a folder under the same rules,
  without a flag: an image resolves against the directory of its Markdown file
  and must stay inside the pushed directory. It hashes each image as it checks
  it, reads it again to upload it, and refuses one that no longer holds the
  same bytes.
- Nothing is uploaded for a write that is refused for a reason known without
  the upload: a body that does not parse or validate, a document for another
  issue or page, a stale `version`, an anchor that is not on the page, a comment
  that is not there or has changed. On a Confluence page, which keeps one
  attachment of a name without regard to case, so are an image to upload whose
  name an attachment or another of the images has, and a name Confluence cannot
  store; Jira keeps several attachments of a name. What Jira or Confluence
  refuses only when it is sent, or a change made while the upload runs, still
  leaves the upload behind.
- Confluence takes one file a request. When one fails after others, the error
  names those already uploaded, which stay on the page.
- A successful upload is reported as a note, not a warning: a `note: …` line on
  stderr in the CLI, and a `notes` list in an MCP result (see
  [Notes](../mcp.md#notes)).

| Body                         | MCP                                                                 | CLI                                                     |
|------------------------------|---------------------------------------------------------------------|---------------------------------------------------------|
| Jira comment                 | `jira_comment` (`add`), `jira_comment_edit`                         | `jira comment add`, `jira comment edit`                 |
| Jira description             | `jira_write`                                                        | `jira write`                                            |
| Confluence page              | `confluence_write`                                                  | `confluence write`                                      |
| Confluence blog post         | `confluence_blog_write`                                             | `confluence blog write`                                 |
| Confluence comment           | `confluence_comment_add`, `confluence_comment_add_inline`, `confluence_comment_reply` and `confluence_comment_edit` (with `page_id`) | `confluence comment add`, `add-inline`, `reply` and `edit` (with `--page-id`) |

An upload returns the ready-made image too: `jira_attachment_upload` adds
`media_id`, `collection` (empty) and `jfm` to each attachment, and
`confluence_attachment_upload` adds `jfm`; the CLI's `attachment upload`
commands print a `jfm:` line. When the media ID of a Jira upload cannot be
read, those fields are null, a warning says so, and the upload still counts:
`![alt](attachment:<id>)` embeds it later.

The `occurrenceKey` attribute is preserved when present on the ADF `media`
node:

```markdown
![alt](){type=file id=UUID collection=NAME occurrenceKey=KEY width=800 height=600}
```

External media:

```markdown
![alt](https://example.com/image.png){layout=center width=600 widthType=pixel}
```

A file image is a `mediaSingle` only on a line of its own. See
[An image among other text](#an-image-among-other-text).

Confluence keeps a `mediaSingle` for an image or a video. One holding any other
file, such as a text file, a PDF or an audio file, it stores as a file card,
saying the write succeeded, on a page write and in a comment
(rust-works/jiraiya#724): as a [`mediaGroup`](#nodes-jfm-cannot-hold), without
its layout, width or caption. If the node has a link, a page stores it instead
as an inline file with that link, in a paragraph of its own and without its
`border`, and a comment drops the link. A document does not usually say what
kind of file it names, and jiraiya does not look it up, which would take
listing the attachments of the content its `collection` names, so such a node
is sent without a warning unless its `media` has the `__fileMimeType` that
Confluence adds to some of the media it returns, as in a comment (in ADF input
or an `adf-unsupported` block; JFM does not carry it). Page and blog post
writes, creates and patches, and comments, warn of one whose type is neither
`image/…` nor `video/…`.

In both forms `layout`, `widthType` and `mode` belong to the `mediaSingle`. Its
`width` is `mediaWidth` for a file and `width` for an external image; the size
of an external image itself is `imageWidth` and `imageHeight`. That `mediaSingle`
width is a percentage of the space the image can take, from 0 to 100, unless
`widthType=pixel` makes it a number of pixels.

The sizes (`width`, `height`, `mediaWidth`, `imageWidth`, `imageHeight`) and
`border-size` are numbers, and an `annotation-type` needs an `annotation-id`.
An attribute an image does not read, such as an
`imageWidth` on a file image, or a value it cannot use, is dropped with a
[warning](#conversion-warnings).

### Links and Comments on Media

`link=URL` is a link mark on the `media`, and `mediaLink=URL` one on the
`mediaSingle`. A linked image on a line of its own, `[![alt](url)](page)`, is
read as `![alt](url){link=page}`, which is how it is written back; the image's
`{…}` block may follow the image or the link. A title on the outer link is the
link's title. An image's own title, as in `![alt](url "title")`, has no place in
ADF and is dropped from an image on its own line, with a warning. An inline comment is `annotation-id=... annotation-type=...`,
repeated for each comment. Marks keep the order their keys are written in.

```markdown
![alt](){type=file id=UUID collection=NAME link=https://example.com annotation-id="abc123" annotation-type=inlineComment}
```

Confluence keeps the link of an image in a `mediaSingle`, but not that of
`media` in a [`mediaGroup`](#nodes-jfm-cannot-hold), the row of file cards
written as `adf-unsupported` JSON: it drops it on every page, blog post and
comment write, whether the media is an image, another file or external, saying
the write succeeded (rust-works/jiraiya#738). It keeps a `border` there. Such a
write warns of these links, saying how many there are, and still sends them; it
says nothing else of their addresses or titles, as none of it is stored. To keep
a link, put it in the text, or put an image in a `mediaSingle` with `link=`.

In the alt text, as in directive content, a backslash before `\`, `[`, `]` or a
backtick stands for that character and `\n` for a line break. Brackets that
pair up need no escape.

### An image among other text

An image that shows a file (`type=file` or an `id`), and is not on a line of
its own, is a `mediaInline` of `type` `image`, with a warning
(rust-works/jiraiya#947). That is one beside text or another image, in a
heading, in a pipe table cell or in a task item:

```markdown warns
Before ![shot](){type=file id=UUID collection=NAME width=40} after.
```

An [`attachment:`](#embedding-attachments-by-name) image that is embedded, and
an uploaded local one, are written the same way. It reads back as
`:media-inline[]{type=image …}`, which writes the same node. Its `id`,
`collection`, `occurrenceKey`, `alt`, `width`, `height`, `localId`, `link` (or
`mediaLink`), `border-*` and `annotation-*` are kept. A `layout` other than
`center`, `mediaWidth`, `widthType` and `mode` belong to a `mediaSingle`, and
are dropped with a warning, as is a `mediaLink` that differs from the `link`
beside it. A linked one reads back as `:adf-unsupported[]`, as any
[`mediaInline`](#mediainline) with a link does.

Jira and Confluence both store the node. Confluence shows the image in the line
and adds its `width` and `height`; Jira's `renderedFields` shows a link to the
attachment. Image syntax writes `type` `image` whatever the file is:
Confluence keeps another kind of file on a page as a file card without the
`type` or `alt`, and [moves it out of its text](#inline-files-in-comments) in a
comment. Write `:media-inline[]{type=file …}` for such a file, which a comment
write warns of.

Among other text the brackets of an image's alt text must pair: a lone `![` is
text, and takes no later link or image for its own.

An image with any other address among text is not inline media: it is written
as a link to the address, with the `!` dropped and anything after the `)`,
such as a `{…}` block, kept as text. That includes an `attachment:` image that
nothing embeds, which is warned of: a write that embeds none does not refuse it
as it refuses one on a line of its own. So is a local path, unless the write
uploads it first: `--upload-images` and `confluence push` upload the file and
write the `mediaInline` of `type` `image` above for it
(rust-works/jiraiya#980). One of these inside a link is still its alt text, with
the link, and is not uploaded.

A [caption](#mediasingle-with-caption) holds no image. One there that shows a
file, an `attachment:` or a local path is replaced by its alt text, or left out
if it has none, with a warning, and nothing is embedded or uploaded for it. Put
such an image outside the caption.

### `mediaSingle` with Caption

A `:::caption` block immediately following the image line attaches a caption
to the `mediaSingle` node:

```markdown
![alt](){type=file id=UUID collection=NAME}
:::caption{localId=abc123}
Caption text with **formatting**
:::
```

The caption's `localId` is optional.

A caption holds no picture of a file, so a `type=file`, `attachment:` or local
image in one is read as its alt text, with a warning, and is not embedded. A
link on the image or around it is kept, and shows its address where there is no
alt text.

### `mediaInline`

Inline media uses the `:media-inline` directive, with `type`, `id`,
`collection`, `occurrenceKey`, `url`, `alt`, `width`, `height`, `data` (JSON)
and `localId`:

```markdown
Text with :media-inline[]{type=file id=UUID collection=NAME} embedded.
```

The directive holds no marks. An inline comment on a `mediaInline` is the span
around it (see [Annotation](#annotation-inline-comments)). One with any other
mark, such as a `link` or a [`border`](#border-mark-on-media), is written as
`:adf-unsupported[]`, which keeps it.

#### Inline Files in Comments

This is about a `mediaInline` that names a file, of any `type` but `external`
(for which see [External Inline Media](#external-inline-media)). A page or blog
post keeps one, and its link, where it is written. A comment, footer or inline,
added, replied with or edited, keeps one there only if it is an inline image, of
`type` `image` and naming an image file, or if a list, task or decision item
holds it. Any other, an image file of `type` `file` or of no `type` included,
Confluence moves out of its text, saying the write succeeded
(rust-works/jiraiya#724): it splits the paragraph or heading around a
`mediaGroup` holding the file, which keeps a `border` but not a `link`. A
comment write warns of each such node of any `type` but `image` and `external`,
saying how many links are lost, and still sends it. One of `type` `image` that
names another kind of file is moved without a warning, as the document does not
say what the file is.

#### External Inline Media

`:media-inline[]{type=external url=…}` is not stored as written. The pinned ADF
schema has no `external` inline node, and Jira refuses a document holding one.
Confluence replaces it, on every page, blog post and comment write, with the
legacy `inline-external-image` macro, saying the write succeeded
(rust-works/jiraiya#724). The macro keeps the URL and `alt` and shows the URL as
an image; a `border`, link, `width` or `height` is lost. It reads back as:

```markdown
Text with :extension[]{type=com.atlassian.confluence.migration key=inline-external-image params='{"alt":"logo","height":"","src":"https://example.com/logo.png","width":""}'} here.
```

jiraiya still sends the node, and warns of it. To link to a file, write an
ordinary link, `[document](https://example.com/file.pdf)`; to show an image, put
it on a line of its own, `![logo](https://example.com/logo.png)`.

### Border Mark on Media

The `border` mark on a media node is expressed as additional attributes on the
image:

```markdown
![alt](){type=file id=UUID collection=NAME border-color=#091e4224 border-size=2}
```

When parsing, `border-color` defaults to `#000000` and `border-size` defaults
to `1` when only one is present. A `border-size` that is not a number is read
as if it were not written.

Confluence keeps the mark on a `media` node, in a `mediaSingle` or a
`mediaGroup`, but not on every [`mediaInline`](#mediainline)
(rust-works/jiraiya#697):

- A page or blog post, created or updated, keeps it only on an inline image,
  one of `type` `image` that names an image file. From any other, an image file
  of `type` `file` or of no `type` included, it drops the mark, saying the write
  succeeded. A page or blog post write, create or patch warns of the border on a
  `mediaInline` of any `type` but `image` and `external`, and still sends it.
  One of `type` `image` that names another kind of file loses the border without
  a warning, as the document does not say what the file is.
- A comment keeps it on an inline image, and on a file it
  [moves out of its text](#inline-files-in-comments), whose `media` in the
  `mediaGroup` carries the border. From a file in a list, task or decision item,
  which stays where it is, it drops the mark, saying the write succeeded
  (rust-works/jiraiya#724), and a comment write warns of it.

## `localId` Preservation

Many ADF nodes carry a `localId` attribute used by JIRA and Confluence for
task item state tracking, inline comment anchoring, and other stateful
features. JFM preserves these for round-trip fidelity.

### Syntax

For directive-based nodes, `localId` appears as an attribute:

```markdown
:::expand{title="Details" localId=abc-123}
Content here
:::
```

For standard markdown nodes (headings, paragraphs), `localId` appears on a
trailing block-attributes line:

```markdown
# Section Title
{localId=abc-123}
```

For list items, `localId` is appended inline to avoid misattribution to the
parent list node:

```markdown
- Item text {localId=item-id paraLocalId=para-id}
```

Only a block that the item's text ends with is read this way; braces that are
text there are written `\{...}` when they could be taken for it.

In an item that starts with a list, ids at the end of the marker line belong to
the first item of the inner list, so those of the outer item are written ahead
of it:

```markdown
- {localId=outer-id} - Inner item {localId=inner-id}
```

The `paraLocalId` attribute preserves the localId of a `paragraph` wrapper
inside a `taskItem` when the original ADF used paragraph children rather than
direct inline content.

### Suppression

- Null UUIDs (`00000000-0000-0000-0000-000000000000`) and empty strings are
  suppressed during rendering.
- The `strip_local_ids` render option omits all localIds for clean display
  output where round-trip fidelity is not needed.

### Special Cases

- The `localId` of `expand` and `nestedExpand` is an attribute, written in the
  directive alongside `title`. One found beside the attributes, where Confluence
  and JIRA refuse it, is written the same way and read back among them.
- An expand takes no parameters: Confluence and JIRA refuse a document with
  `parameters` beside an expand's attributes. Such a node is written with
  `params`, so that it is not lost, and is rejected when the document is
  validated.
- A `hardBreak` with a `localId` is written as `adf-unsupported` JSON.
  Confluence and JIRA discard that id.
- `listItem` nodes with a `mediaSingle` first child preserve their `localId`
  in the trailing inline attributes.

## Text Escaping for Round-Trip Safety

Plain text that would be reinterpreted by the markdown parser on the return
trip is escaped during ADF-to-markdown rendering, and you can write the same
escapes by hand.

### Backslash escapes

In text, including that of a link or a `:span`, what a backslash means depends
on what follows it. (Link text that starts with a bare `http://` or `https://`
is the exception: all of it is taken as written, backslashes included.)

| After the backslash                  | Read as                                         |
|--------------------------------------|-------------------------------------------------|
| ASCII punctuation                    | That character, as in CommonMark: `\*`          |
| White space                          | That character: `**Note:\ **`                   |
| Punctuation or a symbol beyond ASCII | That character: `**注意\：**`                      |
| `n`                                  | A line break inside the text node               |
| `http://` or `https://`              | The URL as text, without the backslash          |
| The end of a line within a block     | A `hardBreak` (see [Hard breaks](#hard-breaks)) |
| The end of a block                   | The backslash is text: `C:\`                    |
| Anything else, as a letter or digit  | The backslash is text: `C:\dir\file`, `\d+`     |

As in CommonMark, a backslash before a letter or digit is therefore kept, except
for the `n` and the URL above. So write the backslashes of a path such as
`C:\\new` or `C:\\ drive` twice, or put it in a code span. (An `\n` right before
a line break in the source is kept as those two characters.) Directive content,
quoted attribute values and link destinations have
[their own rules](#generic-directive-system), as has image alt text; code and
autolinks have no escapes.

### What is escaped

Most escapes are added only where the text would otherwise be read as markup:
`#hashtag`, `[WIP]` and `a - b` are written as they are.

| Pattern                           | Escape                | Prevents                          |
|-----------------------------------|-----------------------|-----------------------------------|
| `*` in text                       | `\*`                  | Spurious bold/italic              |
| `_` other than within a word      | `\_`                  | Spurious bold/italic              |
| Space just inside `**`, `*`, `~~` | `**\ a**`             | Delimiters read as text           |
| `` ` `` in text                   | `` \` ``              | Spurious code spans               |
| `~~` or `~~~`                     | `\~\~`                | Strikethrough and code fences     |
| `[` that would open a link/span   | `see \[docs](below)`  | Spurious links and spans          |
| `[` `]` in link text              | `\[` `\]`             | Link syntax ambiguity             |
| `!` before a link                 | `\![docs](url)`       | The `!` read as an image's        |
| Unpaired `[` `]` in a span        | `1\] item`            | Span or comment ending early      |
| `{` right after a directive       | `\{`                  | Taken for the directive's attrs   |
| `:name[` of a known directive     | `\:status[x]`         | Spurious status, card, mention, … |
| `:name:` that would be an emoji   | `\:name:`             | Emoji shortcode parsing           |
| `http://` `https://`              | `\http://`            | Auto-link / inlineCard detection  |
| `<` before `scheme:`              | `\<mailto:`           | Autolink                          |
| Trailing double-spaces            | `\ ` (last space)     | `hardBreak` misinterpretation     |
| A space or tab ending a cell      | `\ ` (the last one)   | Taken for pipe-table padding      |
| `\` in text                       | `\\`                  | Silent backslash consumption      |
| Literal newline in text           | `\n` (two characters) | Paragraph splitting               |

At the start of a line, where the block parser would take the text for something
else:

| Line starts with                    | Escape             | Prevents                          |
|-------------------------------------|--------------------|-----------------------------------|
| `# ` to `###### `                   | `\# `              | Heading                           |
| `>`                                 | `\>`               | Blockquote                        |
| `---`                               | `\---`             | Horizontal rule                   |
| `- `, `+ `                          | `\- `              | Bullet list                       |
| `N. `                               | `N\. `             | Ordered list                      |
| `[ ]`, `[x]` after a bullet         | `\[ ]`             | Task item                         |
| `:::`                               | `\:::`             | Opening or closing a container    |
| `::name`                            | `\::name`          | Leaf directive                    |
| `- `, `N. ` on a list item's line   | `\- `, `N\. `       | List inside the item              |
| `![`                                | `\![`              | Image                             |
| `\|` above a `\|---\|` line            | `\\|`               | Table                             |
| `{align=…}` and other block attrs   | `\{`               | Attributes of the block above     |
| Spaces or tabs                      | `\ `               | Lost or list-nesting indentation  |
| `<!-- jiraiya:rendered-read-only`   | `\<!--`            | [Rendered view](#rendered-views)  |

Only the first line of a paragraph can start a heading, quote, list or table, so
the lines after a `hardBreak` are escaped only for what can interrupt them. A
`{localId=…}` that is text at the end of a list item is written `\{localId=…}`.
A paragraph of one line that starts with a space is written
`::paragraph[ text]` instead, and an empty paragraph `::paragraph` (see
[Paragraphs](#paragraphs)).

A text node that ends in a carriage return, or inline code that holds a line
break, has no text form and is preserved as `:adf-unsupported[]{json="…"}`.

A rule that starts a document is written `***`, because a `---` line there opens
frontmatter.

Escaping is applied only outside code spans and fenced code blocks, where the
markdown parser would otherwise reinterpret the content.

## Authentication

This section summarises which site a command reads from or writes to, and
with which credentials. [Configuration](../configuration.md) is the full
reference.

- **Methods** (one at a time):
  - Atlassian Cloud: HTTP Basic Auth (base64-encoded `email:api_token`), from
    `ATLASSIAN_EMAIL` and `ATLASSIAN_API_TOKEN`.
  - Server and Data Center: a personal access token, `ATLASSIAN_PAT`, sent as
    a Bearer token with no email. See
    [Server and Data Center personal access tokens](../configuration.md#server-and-data-center-personal-access-tokens).
  - If both an API token and a PAT are configured, from any source, loading
    fails with a conflict. jiraiya never switches modes after an
    authentication failure.
- **Site**: `ATLASSIAN_INSTANCE_URL`, including any Server/Data Center
  context path. `--instance <URL>` (on `jira`, `confluence` and
  `auth status`) or `JIRAIYA_INSTANCE` overrides it. The override changes only
  the site: the email and token still come from the sources below.
  `JIRAIYA_INSTANCE` is read from the process environment only, not from
  `settings.json`; for the MCP server, set it in the client's `env` block. The
  URL is checked before any credential is sent to it, wherever it comes from:
  it needs a scheme (`https://example.atlassian.net`, not
  `example.atlassian.net`), an Atlassian Cloud host (`*.atlassian.net`, or the
  legacy `*.jira.com`) takes no path, and a query, a fragment or a user name or password is refused. A
  trailing slash is removed. `http://` is refused unless the host is
  `localhost` or a loopback address (`127.0.0.0/8`, `[::1]`), or `JIRAIYA_ALLOW_INSECURE_HTTP=1` is
  set for a Server/Data Center site on a private network; a Cloud site never
  takes `http://`. See [The instance URL](../configuration.md#the-instance-url).
  A document's
  frontmatter `instance` does not choose the site; see the note on `instance`
  under [Confluence Frontmatter Fields](#confluence-frontmatter-fields).
- **Sources** (checked in order):
  1. The process environment.
  2. `~/.jiraiya/settings.json`: the active profile's `env` map, or the base
     `env` map when no profile is active.
- **Profiles**: `--profile <name>` or `JIRAIYA_PROFILE` (the flag wins)
  selects `profiles.<name>.env`. While a profile is active the base `env` map
  is not consulted, so a key the profile lacks fails rather than sending a
  base credential to the wrong site. An unknown profile is an error. The MCP
  server takes no arguments: set `JIRAIYA_PROFILE` in the client's `env`
  block. See [Profiles](../configuration.md#profiles).
- **Secret companions**: `ATLASSIAN_API_TOKEN` and `ATLASSIAN_PAT` also accept
  `<NAME>_FILE` (an absolute path to a file holding the secret),
  `<NAME>_COMMAND` (a command whose output is the secret) and `<NAME>_ENV`
  (the name of another environment variable holding the secret). Set only one
  of the four spellings in each place. See [Secret sources](../secret-commands.md).
- The same credentials serve JIRA and Confluence on the same site.
- `jiraiya auth login` writes these keys. `jiraiya auth status` checks them
  against the site; the `atlassian_auth_status` MCP tool reports which are
  set, and the site in use, without contacting it.

## Error Types

A caller sees an error's message, not its type: an MCP tool returns it as the
text of an error result (`isError: true`) and the CLI prints it after `Error: `.
The message holds the text shown below. What the command was doing may come
first, with the error on a `Caused by:` line after it.

| Error                           | Cause                                                                                                                                                                | Message text                                                                         |
|---------------------------------|----------------------------------------------------------------------------------------------------------------------------------------------------------------------|--------------------------------------------------------------------------------------|
| `CredentialsNotFound`           | Credentials missing or incomplete. The message names each missing variable and where it looked                                                                       | `Atlassian credentials not configured`, or `Atlassian credentials are incomplete`    |
| `CredentialsRejected`           | The site reported a failed login in `X-Seraph-LoginReason` (JIRA, Confluence Server and Data Center)                                                                 | `Atlassian authentication failed:`                                                   |
| `ApiRequestFailed`              | HTTP error from API (includes status + body); Confluence Cloud rejects credentials this way                                                                          | `Atlassian API request failed: HTTP <status>:`                                       |
| `ApiRequestFailedWithDiagnosis` | A Confluence write answered HTTP 500 and the ADF it sent breaks the schema. The message names the first violation on a `Diagnosis:` line, and may add a `Hint:` line | `Confluence API returned HTTP 500`                                                   |
| `VersionConflict`               | A Confluence page or blog post changed after the version the write is based on. Nothing was written (see [Version Conflicts](#version-conflicts))                    | `Version conflict:`                                                                  |
| `PageNotWritable`               | A Confluence write to a page or blog post that is trashed or archived. Nothing was written (see [Drafts and Trashed Pages](#drafts-and-trashed-pages))               | `Page <id> is <status>`, or `Blog post <id> is <status>`                             |
| `JiraAdfFieldRequired`          | A Jira write answered HTTP 400 because a field takes rich text (ADF) and was given a plain string. Give it JFM or an ADF document                                    | ``Field `<id>` requires rich-text content in ADF format`` (``Fields …`` for several) |
| `JiraReporterRefused`           | A Jira write or create could not set the reporter: the caller lacks the Modify Reporter permission, or the Reporter field is not on the issue's screen               | `Jira refused to set the reporter:`                                                  |
| `InvalidDocument`               | A JFM document whose `---` frontmatter delimiters are missing                                                                                                        | `Invalid JFM document:`                                                              |

A document that breaks the ADF schema (see [Content Model
Constraints](#content-model-constraints)) is refused before any request, with
one paragraph per violation. Each starts `invalid ADF nesting —`,
`invalid ADF attribute —`, `invalid ADF mark —` or
`invalid ADF mark combination —`, and is followed by a `hint:` line and, for
JFM input, where the offending text is (`at line 3, column 1`).

Frontmatter that is not valid YAML fails with
`Failed to parse JFM frontmatter YAML`, and JFM that cannot be converted (past
the [nesting depth limit](#nesting-depth-limit), a `:date` that is not a date, or
a container directive JFM does not have) with a message naming the problem.

A configuration that cannot be used, such as both an API token and a PAT or
an unknown profile, fails with a message naming the problem rather than one
of these types.
