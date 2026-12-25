# AI workflow guide

How to change a Jira issue or a Confluence page with jiraiya: read, edit the
JFM, dry run, write. This covers Atlassian Cloud. Over MCP, call the tools
named below; command-line flags do not apply there.

## The loop

On the command line:

```sh
jiraiya jira read PROJ-123 --out-file issue.md
jiraiya jira write PROJ-123 issue.md --dry-run
jiraiya jira write PROJ-123 issue.md --force
jiraiya confluence read 12345 --out-file page.md
jiraiya confluence write 12345 page.md --dry-run
jiraiya confluence write 12345 page.md --force
```

Over MCP:

1. `jira_read` or `confluence_read`.
2. Edit the document that came back.
3. `jira_write` or `confluence_write` with the document as `content` and
   `dry_run: true`.
4. The same call without `dry_run`.

## Editing rules

- Write JFM, which is Markdown, never wiki markup: `##`, not `h2.`, and fenced
  code blocks, not `{code}`. The syntax is in `jiraiya://specs/jfm`
  (`jiraiya resources show specs/jfm`).
- Edit what the read returned, frontmatter included. A write replaces the whole
  body, so do not write a fresh one from memory.
- Keep `localId` attributes. On Confluence, also keep the `annotation-id` spans:
  they anchor inline comments, and a write that would detach an open comment is
  refused.
- A document that says what the site already holds is not rewritten. A
  Confluence version message (`--message`, `version_message`) still sends it,
  except to a draft.
- A Confluence write is refused if the page has a newer `version` than the
  document: read again and redo the edit. A Jira write is refused likewise when
  a field it would send has changed since the read (keep the `digest:` lines,
  which say what was read); comments and transitions do not count. A document
  without them is not checked. Every writable field that differs from the issue
  is applied, so check that the dry run of a document lists only the changes
  you meant. Over MCP its `changes` follow the request body, so a long
  reply can be cut before them: use the command line then.

## Refusals

`--force` only skips the question before a write; a refusal stands. A refusal
can name a flag or parameter that overrides it, such as `ignore_version`,
`detach_comments`, `overwrite_editor_draft`, `unlink_media`, `allow_mismatch`,
`overwrite_changed_fields` or `overwrite_changed_section`. Do not add one without asking the user, since it
can discard other people's work. For example, a Confluence write is refused
while the page's draft in the editor may hold unpublished changes.

## Confirmation

On the command line `jira write` and `confluence write` ask before writing.
Without someone to answer, pass `--force`. MCP writes do not ask, so do the dry
run first; MCP deletes need `confirm: true`.

## Before implementing a ticket

A default read leaves out custom fields, such as acceptance criteria, comments
and the issue's history. Read all three. The history is listed oldest first and
holds the newest 50 entries unless the limit is `0`; a warning says how many
older ones were left out.

```sh
jiraiya jira read PROJ-123 --all-fields
jiraiya jira comment list PROJ-123
jiraiya jira changelog PROJ-123 --limit 0
```

Over MCP: `jira_read` with `all_fields: true`, `jira_comment` with
`action: "list"`, and `jira_changelog` with `limit: 0`.

Over MCP a long list of comments or changes is capped, at 100 KB by default,
even with `limit: 0`: the oldest entries are left out and the reply says so. When
you need them, use the command line, which does not cut, or ask the user to raise
`mcp.max_response_bytes` in `~/.jiraiya/settings.json`.

## Large pages and issues

Write the document to a file rather than to the output, or work on one section:

```sh
jiraiya confluence read 12345 --section Install --out-file section.md
jiraiya confluence patch 12345 section.md --section Install --dry-run
jiraiya confluence patch 12345 section.md --section Install --force
```

`jira read` and `jira patch` take `--section` too.

Over MCP, `jira_read_to_file` and `confluence_read_to_file` write `output_file`,
and `jira_write` and `confluence_write` take `content_path`. Both are paths on
the server's machine, so use them only if you can edit files there. For one
section, pass `section` to `jira_read` or `confluence_read`, then give it back
as the `content` of `jira_patch` or `confluence_patch` with the same `section`.

## Another site

A profile in `~/.jiraiya/settings.json` selects other credentials and another
site.

```sh
jiraiya jira read PROJ-123 --profile work --out-file issue.md
jiraiya jira write PROJ-123 issue.md --profile work --dry-run
jiraiya jira write PROJ-123 issue.md --profile work --force
```

Over MCP, pass `profile` to the tool call. `atlassian_auth_status` lists the
profiles. Either way, give the profile on the read, the dry run and the write
alike.

## When a tool is missing

A server can be limited to some tools, or be read-only. A call to a hidden tool
is refused, with the setting that hides it.
