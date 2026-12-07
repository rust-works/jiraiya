# Migrating from omni-dev

jiraiya was extracted from [omni-dev](https://github.com/rust-works/omni-dev).
This page lists what to change when you move from `omni-dev atlassian` and
omni-dev's Jira and Confluence MCP tools. It compares jiraiya 0.1.0 with
omni-dev 0.47.0.

Every `omni-dev atlassian` command has a jiraiya counterpart with the same
name, and every Jira and Confluence MCP tool keeps its name. Several of them
behave differently, mostly by refusing something that used to go through.
**Read [Before you write anything](#before-you-write-anything) first.**

## Names that changed

| omni-dev                             | jiraiya                            |
|--------------------------------------|------------------------------------|
| `omni-dev atlassian jira …`          | `jiraiya jira …`                   |
| `omni-dev atlassian confluence …`    | `jiraiya confluence …`             |
| `omni-dev atlassian auth …`          | `jiraiya auth …`                   |
| `omni-dev atlassian convert …`       | `jiraiya convert …`                |
| `omni-dev log`, `omni-dev resources` | `jiraiya log`, `jiraiya resources` |
| `omni-dev-mcp`                       | `jiraiya-mcp`                      |
| `omni-dev://specs/jfm`               | `jiraiya://specs/jfm`              |
| `~/.omni-dev/settings.json`          | `~/.jiraiya/settings.json`         |
| `OMNI_DEV_ATLASSIAN_INSTANCE`        | `JIRAIYA_INSTANCE`                 |
| `OMNI_DEV_PROFILE`                   | `JIRAIYA_PROFILE`                  |
| `OMNI_DEV_EDITOR`                    | `JIRAIYA_EDITOR`                   |
| `OMNI_DEV_LOG_*`                     | `JIRAIYA_LOG_*`                    |
| `OMNI_DEV_HTTP_*`                    | `JIRAIYA_HTTP_*`                   |
| `OMNI_DEV_SECRET_COMMAND_*`          | `JIRAIYA_SECRET_COMMAND_*`         |

The `ATLASSIAN_*` credential variables keep their names. jiraiya does not read
anything under `~/.omni-dev/`, and it starts its own request log.

## Set up

1. Install: `cargo install jiraiya --features mcp`, or take a
   [release archive](https://github.com/rust-works/jiraiya/releases).
2. Sign in with `jiraiya auth login` (add `--profile <NAME>` for each profile).
   You can instead copy the `ATLASSIAN_*` entries of your omni-dev
   `settings.json` into `~/.jiraiya/settings.json`, which has the same `env`
   and `profiles` layout. Rename any `OMNI_DEV_*` keys, and keep the file
   `0600` inside a `0700` directory.
3. In MCP client configurations, change the command to `jiraiya-mcp` and
   remove any `args`: arguments were ignored before and now stop the server.
   Permission rules that name the old server, such as
   `mcp__omni-dev__jira_read` in Claude Code, need the new name.

### Credentials and profiles

- With `--profile` or `JIRAIYA_PROFILE`, the credentials and the site come
  from the profile **alone**. Exported `ATLASSIAN_*` variables, including those
  in an MCP client's `env` block, used to win and are now ignored, and
  `--instance` must be a site those credentials belong to. See
  [configuration](configuration.md#a-selected-profile-and---instance).
- An instance URL must use `https://`, have a scheme, and carry no query,
  fragment or user name, and an Atlassian Cloud URL no path. A plain-HTTP
  Server or Data Center site needs `JIRAIYA_ALLOW_INSECURE_HTTP=1`.
- `jiraiya-mcp` does not start over a `settings.json` it cannot read or parse.
- `ATLASSIAN_PAT` means Server or Data Center: commands that need Cloud are
  refused before anything is sent.

## Before you write anything

**Read each issue and page again with jiraiya before you edit it.** Do not push
files saved by omni-dev.

- **Jira writes apply more of the document.** `jira write`, `jira edit` and
  `jira_write` used to send the summary, the description and `custom_fields`.
  They now also write changed `labels`, `priority`, `issue_type`, `assignee`
  and `parent`, so an old file can revert an issue. An empty `parent:` removes
  the parent. Preview with `--dry-run`.
- **Confluence writes check the version.** A document whose `version:` is out of
  date is a conflict, so writing the same file twice fails. Read the page again,
  or pass `--ignore-version` to overwrite.
- **Confluence writes check the target.** A document for another page or site is
  refused (`--allow-mismatch`), as are a changed space, parent or status.
- **Unknown frontmatter keys are errors**, on writes and creates, as is another
  issue's `key:`. `confluence create` makes a draft from `status: draft`
  instead of publishing it.
- **Unpublished editor changes are protected.** `confluence write`, `edit` and
  `comment reanchor` refuse to write over them
  (`--overwrite-editor-draft`).
- **Media that cannot be carried over is refused**, for example when a body
  copied from one page is used to create another. Remove it or pass
  `--unlink-media`.
- **`--set-field` values are text, not YAML.** `Name=null` and `Name=~` no longer
  clear a field (use `Name=`), quotes are kept, and a field may be named once.
  In documents and MCP field maps, quote decimals such as `"2.5"` meant for a
  text or name field.
- **Worklog comments are JFM**, not literal text.

## JFM documents

Some text now converts differently, or is refused:

- `**Note:**text` and `costs ~~5 and ~~6` are plain text, not bold or
  struck through.
- `- - x` is a nested list (write `- \- x` for a literal hyphen).
- `~~~` fences, and fences of four or more backticks, are code blocks.
- A table, image or card directly under a paragraph line starts a new block.
- `C:\dir` keeps its backslash, a trailing `\` before a blank line is not a
  line break, and padding inside table cells is trimmed.
- Values that used to pass and are now errors include `color=red`,
  `:date[tomorrow]`, and alignment or indentation on lists and quotes.
- User-picker custom fields read as `{name, account_id}`, not a display name.

Files saved by omni-dev can hold forms such as `**Note: **x`, which now leave
the markers in the text with only a warning. Reading again avoids this. The
[JFM specification](specs/jfm.md) is the reference.

## Command line

- **Confirmation:** a prompt that reaches end of input now fails instead of
  exiting successfully with `Cancelled.`. `jira label remove`,
  `confluence watcher remove` and `confluence restriction revoke` now ask, so
  scripts need `--force`.
- **Overwriting files:** attachment downloads need `--overwrite` to replace a
  file.
- **Attachments:** `attachment update` keeps the name and description
  (`--filename`, `--comment ""` to change them). Uploading a name that differs
  only in case from an existing attachment is refused.
- **Labels:** a Confluence label cannot contain a space or comma.
- **Moves and restores:** moving a page to another space needs
  `--allow-cross-space`. `confluence restore --version` that would detach open
  inline comments needs `--detach-comments`.
- **Comment deletion:** deleting a Confluence comment that has replies needs
  `--orphan-replies`.
- **Unchanged writes are not sent**, so they create no new version or history
  entry (`--allow-unchanged` for Confluence).
- **Queries:** `--jql` or `--cql` cannot be combined with filter flags. On Cloud,
  JQL that names an unknown field, project or value fails.
- **`jira field options`** needs `--context-id` when a field has several
  contexts.
- **Dry runs** of creates, writes and deletes now read from the site, so they
  need credentials and can fail.
- **`confluence compare`** reports formatting and ordering changes it used to
  call unchanged.
- **Rate limits:** a requested wait over 60 seconds fails
  (`JIRAIYA_HTTP_MAX_RETRY_WAIT_SECS`).

## MCP tools

- `output_file` moved: use `jira_read_to_file` and `confluence_read_to_file`,
  not `jira_read` and `confluence_read`. An existing file needs
  `overwrite: true`.
- Unknown parameters are refused instead of ignored.
- `confluence_attachment_delete`, `confluence_watcher_remove`,
  `confluence_restriction_revoke` and `jira_label_remove` need `confirm: true`.
- A tool failure is a result with `isError: true`, not a JSON-RPC error.
- Comment listings return JFM in `body`; pass `format: "adf"` for `body_adf`.
- Large results are cut at 100 KB (`mcp.max_response_bytes`).
- `atlassian_convert` fails on invalid ADF (`validate: false` for the old
  output).
- Pass `confluence_create` a document with frontmatter as `document`, not
  `content`.
- `jira_board_list` with an unknown project or type is an error, not an empty
  list.

## Output that scripts read

Prefer `-o json` over parsing tables, and check these:

- **`total`:** when a limit cuts a Jira listing, `total` can be the number of
  matches rather than the number returned. Count the array, and read
  `has_more`.
- **Watchers:** fields are `display_name`, `account_id` and `email_address`.
- **`confluence search`:** new `TYPE` and `MODIFIED` columns and excerpts, and
  raw CQL can return spaces as well as pages.
- **`confluence restriction get`:** a table by default, and a new `-o yaml` and
  `-o json` shape without email addresses.
- **Confluence comments:** `author` and `created` describe the original comment
  (`updated_by` and `updated` the latest edit), and `replies` includes nested
  ones.
- **Comment and worklog tables** include IDs.
- **`confluence children` and `download`** include folders, whiteboards and
  other non-pages; check `type`.
- **`confluence download`** moves old copies of renamed pages under `.backups/`.
- **`jira read --all-fields`:** components and versions are names, not objects.
- **Listings** omit `description_adf` where it used to be `null`.
- **Label and sprint results:** `confluence_label_add` lists only the labels it
  added, and `jira_sprint_add` returns `succeeded`, `failed` and `issues`.
  `jira sprint add` exits 1 on a partial failure.
- **Messages:** several have new wording; for example, `confluence delete`
  says the page was moved to the trash.
