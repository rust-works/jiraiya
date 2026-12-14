# Troubleshooting

## Start here

```bash
jiraiya auth status                         # which site, and does Jira accept the credentials?
jiraiya auth status --service confluence
RUST_LOG=jiraiya=debug jiraiya jira read PROJ-123
jiraiya log -n 20                           # recent commands and their requests
jiraiya log --status 4xx,5xx --since 1h -o full
```

`auth status` prints the site it used. See [the request log](log.md) for what
`jiraiya log` records.

## Missing credentials

```text
Error: Atlassian credentials are incomplete. Missing: ATLASSIAN_API_TOKEN (or ATLASSIAN_API_TOKEN_FILE, ATLASSIAN_API_TOKEN_COMMAND or ATLASSIAN_API_TOKEN_ENV). Looked in the profile 'work' env map in $HOME/.jiraiya/settings.json only (a selected profile reads its credentials from nothing else). ATLASSIAN_API_TOKEN is set in the process environment but ignored, because profile 'work' is selected: put it in that profile's env map (a token may use its _FILE, _COMMAND or _ENV form there; an _ENV names a variable of your own, such as WORK_ATLASSIAN_TOKEN, that holds it). Run `jiraiya --profile work auth login`
```

A complete set is a site URL with either an email and an API token (Cloud) or a
personal access token (Server and Data Center). The message has three parts:

- **Missing** names each value that was not found, by the variables that supply
  it, never by value: `ATLASSIAN_INSTANCE_URL`, `ATLASSIAN_EMAIL`,
  `ATLASSIAN_API_TOKEN` (or its `_FILE`, `_COMMAND` or `_ENV` form), or, when none of
  the authentication values is set, either an email and API token or
  `ATLASSIAN_PAT`. It starts `Atlassian credentials not configured` when
  nothing at all was set.
- **Looked in** is where the values were read: the process environment and
  the base `env` map of `settings.json`, or, with a selected profile, that
  profile's map alone. An exported variable that would have supplied a
  missing value is then named as ignored.
- **Run** is the `auth login` command that writes to that map, with
  `--profile` when a profile is active.

To fix it, run the suggested command, or set the variables:

```bash
export ATLASSIAN_INSTANCE_URL=https://example.atlassian.net
export ATLASSIAN_EMAIL=you@example.com
export ATLASSIAN_API_TOKEN=...
```

If you believe they are already set:

- **A profile is active.** With `--profile` or `JIRAIYA_PROFILE`, the base `env`
  map in `settings.json` is not read, and neither are exported `ATLASSIAN_*`
  variables or `JIRAIYA_INSTANCE`. The profile needs every value, and a
  warning names each exported credential variable it ignores. Move an
  exported token into the profile; see
  [Keeping a token out of the file](configuration.md#keeping-a-token-out-of-the-file).
  A profile that does not exist is reported as `unknown profile`, with the
  ones that do.
- **`settings.json` does not parse.** A warning says
  `Failed to parse settings file`, and the whole file is ignored. The MCP
  server does not start over such a file.
- **Something else started the program.** An MCP client or a scheduled job may
  not have the variables your shell exports. See [MCP](#mcp-server).

`jiraiya auth login` refuses to save while `ATLASSIAN_API_TOKEN` or
`ATLASSIAN_PAT` (or a `_FILE`, `_COMMAND` or `_ENV` form) is exported in the
environment: unset it first. `jiraiya --profile <name> auth login` (or with
`JIRAIYA_PROFILE`) does not refuse, because a selected profile ignores those
variables.

## Instance URL refused

```text
Error: Instance URL `example.atlassian.net` does not start with https://; use `https://example.atlassian.net`
Error: Instance URL `https://example.atlassian.net/jira/software/projects/PROJ` has a path (`/jira/software/projects/PROJ`), but Atlassian Cloud sites have none; use `https://example.atlassian.net`
Error: Instance URL `http://jira.example.com` uses http://, which would send your credentials unencrypted; use https://, or set JIRAIYA_ALLOW_INSECURE_HTTP=1 for a site on a trusted private network
```

The URL from `auth login`, `ATLASSIAN_INSTANCE_URL`, `--instance` or
`JIRAIYA_INSTANCE` is not a site address jiraiya can use. Write the URL the
message suggests, by running `jiraiya auth login` again or changing the
variable. A plain-HTTP Server or Data Center site needs
`JIRAIYA_ALLOW_INSECURE_HTTP=1`; Atlassian Cloud is never used over `http://`.
See [The instance URL](configuration.md#the-instance-url).

## Conflicting settings

```text
Error: ATLASSIAN_PAT and ATLASSIAN_API_TOKEN conflict; configure only one token source
```

An API token and a personal access token select different authentication modes.
Both count wherever they come from, so a token exported in the shell conflicts
with a PAT saved in `settings.json`. Remove the one you do not want, including
its `_FILE`, `_COMMAND` and `_ENV` forms.

```text
Error: both ATLASSIAN_API_TOKEN and ATLASSIAN_API_TOKEN_FILE are set; set only one of them
```

In one place (the environment, or one `env` map), set only one of `NAME`,
`NAME_FILE`, `NAME_COMMAND` and `NAME_ENV`. For errors about a secret file,
helper command or `_ENV` variable, see [secret sources](secret-commands.md).

## `404` on an issue or page that exists

```text
Error: Atlassian API request failed: HTTP 404: {"errorMessages":["Issue does not exist or you do not have permission to see it."],"errors":{}}
```

```text
Error: Atlassian API request failed: HTTP 404: {"errors":[{"status":404,"code":"NOT_FOUND","title":"Cannot find a page with id [12345678]","detail":null}]}
```

Atlassian gives the same answer for "does not exist" and "you may not see it".
Check, in this order:

1. **The site.** `jiraiya auth status` prints it. `--instance` and
   `JIRAIYA_INSTANCE` override `ATLASSIAN_INSTANCE_URL`, and a profile may point
   somewhere else (with `--profile` or `JIRAIYA_PROFILE`, only `--instance`
   overrides it). A document's `instance:` field does not choose the site.
2. **The account.** `auth status` shows who you are signed in as. Open the same
   issue or page in the browser with that account.
3. **Permissions.** The account needs to see the project or space, and the issue
   or page. Deleting a page without permission to delete is also reported as not
   found.
4. **The identifier.** Confluence commands take the numeric page ID from the
   page's address, not its title.

## `404` for everything

```text
Error: Atlassian API request failed: HTTP 404: {"errorMessage": "Site temporarily unavailable", "errorCode": "OTHER"}
The site was not found or is not available: check the instance URL
```

```text
Error: Atlassian API request failed: HTTP 404: an HTML page titled "Page Not Found - Confluence" (28863 bytes)
No Atlassian API answered at this address: check the instance URL, and that the site has this product
```

The instance URL is wrong, or the site does not have that product. For Cloud use
the site alone, `https://example.atlassian.net`, without `/wiki` or a page path;
a trailing slash does no harm. For Server and Data Center include the context
path, such as `https://jira.example.com/jira`.

## OAuth login

`jiraiya login` fails or an OAuth login stops working: see the table in
[signing in with OAuth](oauth.md#troubleshooting). The usual causes are a callback
URL that is not exactly `http://localhost:<port>/callback`, scopes missing from
the app (the error names them: add them under Permissions in the developer
console, then run `jiraiya login` again; `jira dev` does not work with OAuth at
all and needs an API token), and a refresh token that expired or was
revoked (`invalid_grant`: log in again). An OAuth login and an API token or PAT in
the same place conflict:

```text
Error: an OAuth login (ATLASSIAN_OAUTH_ACCESS_TOKEN) conflicts with ATLASSIAN_API_TOKEN or ATLASSIAN_PAT; configure only one
```

## Credentials rejected

```text
Error: Atlassian authentication failed: the credentials were rejected (HTTP 404, AUTHENTICATED_FAILED). Check ATLASSIAN_EMAIL and ATLASSIAN_API_TOKEN, or ATLASSIAN_PAT
```

Jira reports rejected credentials this way. Confluence answers with an HTTP error
such as `401`, `403` or `404`; run `jiraiya auth status --service confluence`. A
page read that Confluence answers with a bare `Not Found`, rather than `Cannot
find a page with id`, is followed by a hint to check the credentials.

- The API token may have expired or been revoked. Create a new one and run
  `jiraiya auth login`.
- A Cloud API token works only with the email address of the account that made
  it.
- Check for stray spaces in values you set by hand.
- An exported variable wins over `settings.json`, so an old export hides a new
  login.

## A Server or Data Center command fails although `auth status` works

With a personal access token, a Jira command either calls REST API v2 or is
refused with `... is not supported on Jira Server/Data Center yet`, before
anything is sent. A Confluence command either calls the v1 REST API
(`/rest/api`) or is refused with `... is not supported on Confluence
Server/Data Center yet`. The user guide lists what works on
[Jira](user-guide.md#jira-server-and-data-center) and
[Confluence](user-guide.md#confluence-server-and-data-center) Server and Data
Center. See also
[Server and Data Center](configuration.md#server-and-data-center-personal-access-tokens).

## A write or delete is refused

| Message                                         | Meaning and remedy                                                                                                  |
|-------------------------------------------------|---------------------------------------------------------------------------------------------------------------------|
| `Not confirmed: standard input ended ...`       | Nobody could answer the question, as in a script or when the document came from standard input. Pass `--force`.     |
| `Version conflict: page ...`                    | The page changed after it was read. Read it again, or overwrite with `--ignore-version`.                            |
| `Stale document: the title or body of page ...` | A live doc was edited after it was read. Read it again, or overwrite with `--ignore-version`.                       |
| `... It is a live doc, whose editor ...`        | It was edited since it was read, so nothing was sent. Read it again and redo the change.                            |
| `Refusing to write page ...`                    | The document describes another page, site or content type. Fix those lines, or use `--allow-mismatch`.              |
| `The document is for issue ... on ...`          | A Jira document read from another site. Write it there, or change its `instance:` line to apply it here.            |
| `Refusing to create the page under parent ...`  | A Confluence document read from another site. Create it there, pass the parent, or fix its `instance:` line.        |
| `Refusing to create the issue under parent ...` | A Jira document read from another site. Create it there, pass the parent, or fix its `instance:` line.              |
| `Page ... is trashed` (or `archived`)           | Restore a trashed page with `confluence restore`, then read it again.                                               |
| `... is already published`                      | `publish` takes only a never-published draft. Publish pending changes in the editor; a live doc does so by itself.  |
| `... its draft in the Confluence editor ...`    | Publish or discard the changes in the editor (a live doc: wait, and read it again), or `--overwrite-editor-draft`.  |
| `Unknown Confluence frontmatter key(s): ...`    | Remove the key.                                                                                                     |
| `Unknown JIRA frontmatter key(s): ...`          | Remove the key, or put a custom field under `custom_fields:`.                                                       |
| `Unknown custom field '...'`                    | The field is not on that screen, or the name differs in case. The error lists the fields that are.                  |
| `The system field '...' is not on ...`          | A Jira system field, such as `Fix versions`, that screen does not have. The error lists the fields it does.         |

The rules are in the [JFM specification](specs/jfm.md#writing-a-confluence-document-back).

## A change is refused for the editor's draft

A write, patch, re-anchor or version restore of a published page or blog post is
refused when its draft in the Confluence editor differs from it, because the
change can discard what the draft holds. Open the page in the editor: publish
the changes there, or discard them, then try again. A page that someone only
opened in the editor normally passes.

A live doc has nothing to publish or discard by hand: Confluence publishes its
edits by itself. Wait about half a minute, read it again and redo the change on
that reading, as those edits can leave the version number as it was, and a
document read before them is refused for its `digest` (see
[live docs](specs/jfm.md#live-docs)). If it is still refused, the draft may only
be out of date. Overriding the refusal sooner can lose the edits for good (see
[changes while a live doc is edited](specs/jfm.md#changes-while-a-live-doc-is-edited)).

When the draft holds nothing worth keeping, as after
`confluence restore --version --restore-title`, which leaves the old title in
it, or after you have already overridden the check once, pass
`--overwrite-editor-draft` (`overwrite_editor_draft: true` over MCP). The rules
are in
[changes refused for the editor's draft](specs/jfm.md#changes-refused-for-the-editors-draft).

## The Confluence editor shows an old title, doubled text or lost edits

Confluence changes a published page's draft in its editor when the page is
changed through the API, so after an overridden change the editor can show
something other than the page:

- after `confluence restore --version --restore-title`, the title the restore
  replaced;
- after a write that published a change already pending in the editor, that
  change twice;
- after a write or restore while edits were pending, the page without them.

In a [live doc](specs/jfm.md#live-docs), which publishes by itself, text that a
`restore --version` or an overridden change removed before it was published is in
no version, so `confluence history` cannot bring it back.

Publishing from the editor then publishes what it shows. Compare it with the
page (`confluence read`) and fix it before publishing. jiraiya cannot publish
the editor's changes for you: the API has no reliable way to (see
[the Confluence editor's draft](specs/jfm.md#the-confluence-editors-draft)).

## Rate limits and timeouts

A request is retried up to three times when it is answered:

- `429 Too Many Requests`, whatever the method;
- `503 Service Unavailable` with a `Retry-After` header, for a GET, PUT or
  DELETE (a request that can safely be sent twice);
- `502 Bad Gateway` or `504 Gateway Timeout` with a `Retry-After` header, for
  a GET only: behind a gateway, a write may have been applied already.

A POST answered `5xx`, or a `5xx` without `Retry-After`, is not retried. Nor is
a request other than a GET once the MCP call that makes it is
[cancelled](mcp.md#cancellation): the wait ends there, and the call fails with
`HTTP 429: the request was cancelled, so jiraiya did not send it again` (with
the status it was answered).

Before each retry jiraiya prints the reason and the wait, such as
`Rate limited (429). Retrying in 2.6s (attempt 1)...`. It waits as long as
`Retry-After` asks, otherwise until the `X-RateLimit-Reset` time, otherwise 2,
4 and then 8 seconds, each varied randomly between 70% and 130% so that
parallel requests do not retry together.

A wait is never longer than `JIRAIYA_HTTP_MAX_RETRY_WAIT_SECS` (60 seconds by
default); a wait for `X-RateLimit-Reset`, which depends on the local clock, is
cut to it. When `Retry-After` asks for longer, the request is not retried: a
`5xx` is reported as it came, and a `429` fails at once instead of hanging:

```text
Error: HTTP 429: the server asked to wait 3600s before retrying, longer than the 60s limit. Try again later, or raise JIRAIYA_HTTP_MAX_RETRY_WAIT_SECS
```

If `auth status` reports `HTTP 503: Jira is temporarily unavailable`, the site
is down for now; try again later. If it says the site was not found or is not
available, check the instance URL; Atlassian serves the same page during some
outages.

If requests time out on a slow connection, raise
`JIRAIYA_HTTP_CONNECT_TIMEOUT_SECS` or
`JIRAIYA_HTTP_READ_TIMEOUT_SECS` (see
[HTTP timeouts](configuration.md#http-timeouts)).

## A create whose response is lost

A request that gets no response, because the connection drops or the read times
out, is not sent again. When it was a create, the content may exist all the
same, so the error says so and what to check before trying again:

```text
The folder "Notes" may have been created in space ENG: the request was sent, but no response came back. Before trying again, check with `confluence children 12345` (MCP: `confluence_children`)
```

It says the same when Atlassian answers with success and the rest of the
response cannot be read, and when the answer is `500 Internal Server Error`,
`502 Bad Gateway` or `504 Gateway Timeout`:

```text
The folder "Notes" may have been created in space ENG: the answer was HTTP 502, which does not show whether the request was carried out. Before trying again, check with `confluence children 12345` (MCP: `confluence_children`)
```

A gateway answers `502` or `504` when it loses touch with a server that may
already have done the work, and a `500` does not say at which point the server
failed: it may have been after the content was stored. If the check finds
nothing, the rest of the error is what Atlassian answered.

A failure from before the request could reach Atlassian, such as a refused
connection or a failed TLS handshake, and a request Atlassian refuses are
reported as they are. So is any other status, `503 Service Unavailable` among
them: it says the server could not take the request.

These creates say it: Jira projects, issues (also by `jira bulk create` and
`jira clone`), comments (also the one sent with a new issue link, though the
link itself can be asked for again), worklogs, sprints, boards, versions,
components, filters, attachments and remote links without a global ID; and
Confluence pages, blog posts, drafts of
either, folders, footer and inline comments, replies, page copies, attachments
and new attachment versions. An [internal
comment](user-guide.md#comments-on-a-service-management-project) says, in its
own words, that Jira did not confirm it, and names the same check.

### Writes that are not creates

These writes say it too. Most have an effect again if repeated:

```text
The notification about PROJ-1 may have been sent: the request was sent, but no response came back. Before trying again, check with one of its recipients whether the email arrived, allowing time for Jira's mail queue: Jira adds nothing to the issue and leaves you out of your own notification, so jiraiya cannot look it up
```

| Write                                          | Repeating it               | What the error says to check                             |
|------------------------------------------------|----------------------------|----------------------------------------------------------|
| `jira notify`                                  | Sends a second email       | Ask a recipient; jiraiya cannot look it up               |
| `confluence restore --version` (and for blogs) | Makes another version      | `confluence history`: a later version, its author        |
| `jira bulk transition`                         | Submits another task       | The status, with `jira read`                             |
| `jira bulk edit`                               | Submits another task       | The history, with `jira changelog --limit 0`             |
| `jira move` (a bulk move)                      | Submits another task       | `jira read`, which follows a moved issue's old key       |
| `jira bulk delete`                             | Submits another task       | Whether `jira read` still finds the issues               |
| `jira bulk watch` and `unwatch`                | Submits another task       | `jira watcher list`                                      |
| `jira version delete` with a `--move-...` flag | Finds no version once done | `jira version show`, which no longer finds a deleted one |
| `jira sprint close`                            | Refused once closed        | `jira sprint read`; if closed, `jira sprint add`         |
| `jira sprint swap`                             | Swaps them back            | The order in `jira sprint list`                          |
| `jira project delete`                          | Finds nothing more to do   | `jira project restore --dry-run`, or `delete --dry-run`  |
| `jira board delete`                            | Finds no board once done   | `jira board config`, which no longer finds it            |
| `jira archive` and `unarchive` by key          | Archived ones may be named | The issues in Jira                                       |
| `jira archive --jql`                           | May start another task     | The same command with `--dry-run`, which counts the rest |
| `jira export-archived`                         | Sends a second email       | Your email; jiraiya cannot look it up                    |
| `jira project archive`                         | Refused once archived      | `jira project archive --dry-run`                         |

A lost answer to the close of a sprint leaves its open issues unmoved, so the
error also gives the command that moves them. A lost answer, or a server or
gateway error, to the move that follows a close says that the sprint is closed
and that some or all of the issues may have been moved, with the command that
lists the other sprint's issues.

A lost bulk submit returns no task ID, and Jira has no list of bulk tasks, so
the issues are what can be checked. The task runs in the background: an issue it
has not reached yet looks unchanged, so allow it time before trying again.

Jira keeps no record of a notification on the issue, gives no delivery result
and leaves the sender out of it, so only a recipient can say whether it went,
once Jira's mail queue has had time to send it.

After a restore, a later version may be another user's edit, so check its author
and message.

On Jira Cloud, sharing a filter again with a target it is already shared with
replaces that share, under a new permission ID, and `jira filter share add
--edit` writes nothing when the target can already edit, so neither is marked.
Server and Data Center were not checked. Not every write is marked, so check
before repeating one that could matter.

## Installation

- **`jiraiya-mcp: command not found`.** It is built only with the `mcp` feature:
  `cargo install --git https://github.com/rust-works/jiraiya --features mcp`.
  Check that `~/.cargo/bin` is on the `PATH`.
- **`version 'GLIBC_2.xx' not found` on Linux.** The release binaries support
  glibc 2.35 or newer. On an older host, build from source.

## MCP server

- **Authentication errors.** Call the `atlassian_auth_status` tool. It shows
  which credentials the server can see and which site it would use, without
  reading secret files or running helpers. The server has the environment of
  the client that launched it, not of your current shell: save the credentials
  with `jiraiya auth login`, or use the `env` block of the client
  configuration. Restart the client after changing its environment.
- **A secret command does not run.** A client may start the server with a short
  `PATH`; give the helper's absolute path.
- **The server exits with `settings.json cannot be loaded`.** The file does
  not parse: any mistake in it, or an empty file, stops the server. Correct it
  at the line and column the error gives, or remove the file. See [A settings
  file that cannot be loaded](mcp.md#a-settings-file-that-cannot-be-loaded).
- **The server exits with `unexpected argument`.** `jiraiya-mcp` accepts only
  `--help` and `--version`. Remove any `args` from the client configuration
  and pass settings through its `env` block, for example `JIRAIYA_PROFILE`
  instead of `--profile`.

See [MCP troubleshooting](mcp.md#troubleshooting) for logging and tracing.
