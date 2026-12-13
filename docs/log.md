# Request log

`jiraiya` keeps a local, append-only log of every invocation **and** the HTTP
requests it issues, and the `jiraiya log` command searches and prints it. It is
a durable, queryable record of what was run and which Jira and Confluence
endpoints it called, which `RUST_LOG` tracing (ephemeral, stderr only) is not.

## What gets recorded

One JSON object per line (NDJSON). A `kind` field distinguishes the two record
types:

- **`kind: "invocation"`**: one per CLI run, and one per `jiraiya-mcp` tool
  call. It holds the resolved command path, the scrubbed CLI argv
  (`command_line`, for CLI runs) or scrubbed tool arguments (`mcp_arguments`,
  for MCP calls, including refused and cancelled calls), exit code, duration,
  any top-level error, and a snapshot of the `JIRAIYA_*` environment
  variables.
- **`kind: "http"`**: one per outbound request, recorded inside the client's
  retry loop so retries and transport failures appear too. A request is
  recorded once its response arrives or it fails, and one that jiraiya stops
  waiting for first is recorded as
  [abandoned](#abandoned-requests). A request the client could not build is
  recorded too, such as a
  `jira attachment add` upload whose file cannot be read: it was never sent,
  so its record has an error and no status, and its elapsed time is the time
  spent building it. A record holds the service (`jira` or `confluence`),
  method, URL (secret-bearing query values redacted; see
  [Redaction](#redaction)), status, elapsed time, any error, and
  `auth_principal`: who the request was sent as, which is the account email
  for an API token or `pat` for a personal access token, never the secret.
  With `JIRAIYA_LOG_HEADERS=1` it also holds `request_headers` and
  `response_headers`, and with `JIRAIYA_LOG_BODIES=1` `request_body` and
  `response_body` (see [Headers and bodies](#headers-and-bodies)).

Every `http` record shares an `invocation_id` with the invocation that issued
it, so `--id <invocation_id>` pulls a run and all of its requests. The
`source` field is `cli` or `mcp`, and MCP records carry the tool name in
`mcp_tool`.

A record of a kind this version does not know (written by a newer one) is read
as `unknown` rather than rejected.

### Abandoned requests

A request that jiraiya gives up on before it has finished has the `error`
`abandoned before the response was complete`. That happens when:

- a [cancelled MCP call](mcp.md#cancellation) that changes nothing drops its
  requests in flight;
- a command or tool that sends several requests at once gives up the rest after
  one fails;
- one that reads ahead has all it needs and drops the reads still in flight, as
  `confluence stale --limit` and the `confluence_stale_pages` tool do on
  reaching their limit. The command succeeds, and its log still lists these;
- `jiraiya-mcp` shuts down, as when its client closes stdin, with requests in
  flight. Their calls have no invocation record;
- `jiraiya auth logout` stops waiting for Atlassian to answer its revocation
  of an OAuth login.

The record has no `status_code` (`ERR` in `oneline` output), and its
`elapsed_ms` is how long jiraiya had waited, which is how to trace a hung or
slow request. It does not say whether the request reached the site, so a
change recorded this way, such as a write in flight when `jiraiya-mcp` shut
down, may or may not have been made: check the site. With
`JIRAIYA_LOG_BODIES=1` a request can also be abandoned while its response body
is read, and then has the status. Without it, such a request was recorded when
its headers arrived, with no error.

A process that is killed, such as a CLI command stopped by Ctrl-C, records
nothing for the request in flight.

## Location

Resolved in this order:

1. `JIRAIYA_LOG_FILE`, if set.
2. Otherwise the platform state directory joined with `jiraiya/log.jsonl`; on
   Linux, `~/.local/state/jiraiya/log.jsonl`.
3. On platforms without a state directory (macOS, Windows), the data
   directory instead; on macOS,
   `~/Library/Application Support/jiraiya/log.jsonl`.

The directory is created `0700` and the file `0600`. The log never leaves your
machine.

## Environment variables

These are read from the process environment only, not from `settings.json`.

| Variable                 | Effect                                                                                                                                             |
|--------------------------|----------------------------------------------------------------------------------------------------------------------------------------------------|
| `JIRAIYA_LOG_FILE`       | Override the log path.                                                                                                                             |
| `JIRAIYA_LOG_DISABLE=1`  | Disable logging entirely.                                                                                                                          |
| `JIRAIYA_LOG_BODIES=1`   | Record HTTP bodies and content-bearing MCP tool arguments, redacted and cut to 64 KiB (off by default; they contain your Jira/Confluence content). |
| `JIRAIYA_LOG_HEADERS=1`  | Record request and response headers, with sensitive ones redacted.                                                                                 |
| `JIRAIYA_LOG_MAX_SIZE`   | Rotate on write once the file would exceed this size, e.g. `10mb` (Unix only; see [Rotation](#automatic-size-capped-rotation)).                    |
| `JIRAIYA_LOG_KEEP_FILES` | Number of rotated files to keep when rotation is on (default `3`).                                                                                 |

Boolean variables accept `1`/`true`/`yes` and `0`/`false`/`no`.

Logging is **best effort**: a write failure is swallowed (logged only at
`tracing::debug`) and never changes the command's exit code.

## `jiraiya log`

```
jiraiya log [OPTIONS]          # search (default)
jiraiya log prune [OPTIONS]    # trim the log; see Bounding growth
```

### Filters

| Flag                  | Matches                                                                                                                |
|-----------------------|------------------------------------------------------------------------------------------------------------------------|
| `--since <DUR_OR_TS>` | Lower time bound: a relative window (`30m`, `2h`, `1d`, `1w`, `45s`), a date (`2026-07-01`), or an RFC 3339 timestamp. |
| `--until <DUR_OR_TS>` | Upper time bound, same forms as `--since` (a relative value means that long ago).                                      |
| `--method <METHOD>`   | HTTP method (case-insensitive).                                                                                        |
| `--status <STATUS>`   | Exact (`200`), class (`5xx`), or comma list (`4xx,5xx`).                                                               |
| `--service <NAME>`    | `jira` or `confluence`.                                                                                                |
| `--command <PATH>`    | Command-path prefix on whole segments, e.g. `"jira read"`.                                                             |
| `--url <SUBSTR>`      | Substring of the request URL.                                                                                          |
| `--grep <REGEX>`      | Regular expression against the raw JSON line.                                                                          |
| `--fuzzy <TOKEN>`     | Substring of the raw line; repeatable, AND-ed.                                                                         |
| `--query <EXPR>`      | Query expression (see below); repeatable, AND-ed.                                                                      |
| `--id <ID>`           | This record `id` or `invocation_id`, which pulls a run and its requests.                                               |

### Output

| Flag                                 | Effect                                                                                                                  |
|--------------------------------------|-------------------------------------------------------------------------------------------------------------------------|
| `-o, --output <oneline\|json\|full>` | `oneline` (default), `json` (NDJSON, so it composes with `jq`), or `full` (a pretty block).                            |
| `-n, --limit <N>`                    | Show at most the N most recent matching records.                                                                        |
| `-f, --follow`                       | Tail the log, printing new matching records as they arrive.                                                             |

Printed on a terminal, `json` and `full` write DEL, C1 and bidirectional
characters as `\u` escapes, which is the same JSON, so the terminal does not act
on text a record holds. Into a pipe or a file, `json` is byte-identical to the
log file.

The same search is available to MCP clients as the `log_search` tool, without
`--follow`.

### The `--query` mini-language

- **Structured terms:** `field:value` with the fields `kind`, `source`,
  `service`, `method`, `status`, `command` (alias `cmd`), `url`, `id`,
  `invocation_id` (alias `inv`), `mcp_tool` (alias `tool`), `error`
  (alias `err`), `exit_code` (alias `exit`), `duration_ms` (aliases
  `duration`, `dur`), `elapsed_ms` (alias `elapsed`), `hostname` (alias
  `host`), `system_user` (alias `user`), `cwd` and `auth_principal` (alias
  `principal`). Field matching is shared with the flags, so `--status 5xx` and
  `status:5xx` behave identically.
- **Numeric comparisons:** `exit_code`, `duration_ms`, `elapsed_ms` and
  `status` accept a leading comparator (`>`, `>=`, `<`, `<=`, or `=`/a bare
  number for equality), e.g. `elapsed:>1000`, `exit_code:>0`. `status` also
  accepts its class syntax (`5xx`).
- **Text fields** (`url`, `hostname`, `system_user`, `cwd`,
  `auth_principal`) match a case-insensitive substring.
- **Other field names** fall back to the record's free-form `context` map
  (case-insensitive substring).
- **Bare tokens** are fuzzy substring matches against the raw JSON line.
- **Operators:** `AND` (also implicit between adjacent terms), `OR`, `NOT` (or
  a leading `-`), and parentheses. Quote a value containing spaces.

```bash
jiraiya log --query 'kind:http AND (status:5xx OR method:POST)'
jiraiya log --query 'service:jira -status:2xx'        # jira requests that did not 2xx
jiraiya log --query 'elapsed:>1000'                   # requests slower than 1s
jiraiya log --query 'kind:invocation exit_code:>0'    # failed runs
jiraiya log --query 'kind:invocation exit_code:130'   # MCP calls the client cancelled
jiraiya log --query 'error:abandoned'                 # requests given up unfinished
jiraiya log --query 'source:mcp tool:confluence_write'
```

### Examples

```bash
# The last 20 things you ran.
jiraiya log -n 20

# Server errors in the last two hours.
jiraiya log --since 2h --status 5xx

# Slow Confluence requests.
jiraiya log --service confluence --query 'elapsed:>1000'

# Every `jira write` in a bounded window.
jiraiya log --command 'jira write' --since 2026-07-01 --until 2026-07-02

# A run and every request it made.
jiraiya log --id 0001718000000-0a1b2c3d4e5f6071

# Compose with jq for anything not directly expressible.
jiraiya log -o json --service jira | jq 'select(.status_code == 429)'

# Follow live.
jiraiya log -f --service confluence
```

## Bounding growth

The log is on by default for every invocation and every request, so on an
active machine it grows steadily. Two opt-in bounds keep it in check.

### `jiraiya log prune`

Trims the log in place, by age and/or size:

```
jiraiya log prune [--older-than <DUR>] [--max-size <SIZE>] [--dry-run]
```

| Flag                 | Effect                                                                                                                |
|----------------------|-----------------------------------------------------------------------------------------------------------------------|
| `--older-than <DUR>` | Remove records older than a relative window (`7d`, `24h`, `2w`, `45m`).                                               |
| `--max-size <SIZE>`  | After age pruning, drop the **oldest** records until the file is at most `<SIZE>` (`10mb`, `512kb`, or a byte count). |
| `--dry-run`          | Report what would be removed without modifying the file.                                                              |

At least one of `--older-than` and `--max-size` is required. Sizes are binary
(`kb`/`mb`/`gb` are 1024-based). Records with a missing or unparseable
timestamp are kept, and `--max-size` always keeps at least the most recent
record.

```bash
# Keep the last 30 days; preview first.
jiraiya log prune --older-than 30d --dry-run
jiraiya log prune --older-than 30d

# Cap the file at 20 MB.
jiraiya log prune --max-size 20mb
```

Pruning rewrites the file atomically (a temporary file in the same directory
is renamed over the original, keeping mode `0600`), so a concurrent reader
never sees a half-written file. It is not locked against concurrent writers: a
record appended during the rewrite may be lost, and `prune` is itself a logged
invocation, so it appends one record of its own. For exact accounting, prune
with `JIRAIYA_LOG_DISABLE=1` or while nothing else is running.

### Automatic size-capped rotation

Set `JIRAIYA_LOG_MAX_SIZE` (e.g. `10mb`) to rotate on write. Before an append
that would push the file past the cap, `log.jsonl` is renamed to
`log.jsonl.1` (shifting an existing `.1` to `.2`, and so on) and a fresh
`log.jsonl` is started. `JIRAIYA_LOG_KEEP_FILES` (default `3`) bounds how many
rotated files are kept; older ones are deleted. Total disk use is therefore
about `(JIRAIYA_LOG_KEEP_FILES + 1) × JIRAIYA_LOG_MAX_SIZE`.

Rotation is Unix-only and best effort. Writers serialize on a
`log.jsonl.lock` file (mode `0600`) for the check-rotate-append sequence, and a
rotation failure falls back to appending without rotating. The variables are
read on every write, so they must be set in the environment of whatever writes
the log: your shell for CLI runs, or the MCP client's `env` block for
`jiraiya-mcp`. An invalid `JIRAIYA_LOG_MAX_SIZE` is ignored (logged at
`tracing::debug`) and leaves rotation off. `jiraiya log -f` keeps working
across a rotation; it restarts from the top of the new file.

## Redaction

No secret material is written, on any code path:

- Authentication headers are redacted before writing; only a non-secret
  `auth_principal` identity is kept. A header is redacted when its name is on
  a fixed list (`Authorization`, `Cookie`, and others) or contains `auth`,
  `token`, `key`, `secret`, `cookie`, `password`, `session`, `signature` or
  `credential` (case-insensitive), or when the client marked its value
  sensitive, as it does the credentials it sends. Every other header value
  gets the URL redaction below for each URL it names, such as a `Location`,
  `Referer` or `Link`.
- URL query and fragment parameters whose keys look secret-bearing have their
  **values** replaced with `REDACTED`: keys ending in `token`, `secret`,
  `password`, `passwd`, `signature`, `apikey`, `api_key` or `api-key`; the
  keys `sig`, `sas`, `jwt` and `auth`; and the `X-Amz-*` / `X-Goog-*`
  signed-URL families. Host, path and parameter names are kept, so `--url`
  filtering still works. Parameters may be separated by `&` or `;`; a secret
  value runs to the next `&`, so a `;` inside it never exposes the rest (and
  anything after it up to that `&` is redacted with it). A URL nested in a
  parameter value, or given as a bare parameter, is redacted the same way,
  whether written as is (`?next=https://host/cb?access_token=…`) or
  percent-encoded, even more than once
  (`?next=https%3A%2F%2Fhost%2Fcb%3Faccess_token%3D…`), and so is a
  percent-encoded parameter list (`?state=a%3D1%26token%3D…`). A value with
  something redacted inside its encoding is recorded re-encoded, so its
  spelling can change. The logged URL's own path is kept as written. Nesting
  is followed 16 levels deep (eight encoded URLs); a value deeper than that
  which could still hold a secret is replaced with `REDACTED` whole.
- The password in a URL's userinfo is replaced with `REDACTED`, keeping the
  user name and host: `https://user:secret@host/` is recorded as
  `https://user:REDACTED@host/`, also when the password holds a raw `@`, `/`,
  `?` or `#`. This applies to every URL, including nested ones, wherever the
  URL redaction applies.
- Request and response bodies are recorded only with `JIRAIYA_LOG_BODIES=1`.
  In a JSON body, the value of any key that looks secret-bearing (by the URL
  rules above, or naming an authorization, cookie or credential) is replaced
  with `REDACTED`, at any depth, and every other string, key or value, gets
  the URL redaction above for each URL it names. Any other text body (a form,
  an HTML or XML page, plain text) gets the URL redaction above as a whole.
  A body with nothing to redact is recorded as it was sent or received. A
  JSON body with something redacted is re-serialized: compact, with object
  keys in sorted order and numbers in a normal form (one too large for 64
  bits is rounded).
- In the `JIRAIYA_*` environment snapshot, any variable whose name contains
  `TOKEN`, `SECRET`, `KEY`, `PASSWORD` or `PASSWD` is redacted, and other
  values get the URL redaction above.
- Argv is scrubbed before writing, in both `--flag value` and `--flag=value`
  forms: a flag whose name has a `token`, `secret`, `password`, `passwd` or
  `key` segment has its value redacted (flags ending in `-file` or `-path`
  carry paths and are exempt), and every argument then gets the URL
  redaction above.
- MCP tool call arguments (`mcp_arguments`) are captured as received (before
  pasted-URL resolution or `profile`/`instance` extraction, and on refused
  calls too) and scrubbed before writing:
  - Any key at any depth whose name looks secret-bearing (by the JSON body
    rules above or carrying a `token`, `secret`, `password`, `passwd`,
    `apikey`, `pat`, or qualified `*_key` segment such as `private_key`,
    `API Key`, `api.key`, or `signing_key`, while keeping Atlassian
    identifier keys such as `key`, `space_key`, `property_key` and
    `*_file`/`*_path` paths not already matched by the JSON body rules) has
    its value replaced with `REDACTED`. A `header` string applies the header
    redaction rules above, and every remaining key and string value gets the
    URL redaction above.
  - Because `log_search` lets an MCP client read the log back, content-bearing
    arguments (`body`, `content`, `document`, `description`, `comment`,
    `find`, `replace`, `replacement`, `anchor_text`, `subject`, `message`,
    `version_message`, `edits`, and top-level `value`, in snake-, kebab-, or
    camelCase) are omitted by default and recorded as a size or shape summary
    (such as `<1420 bytes, omitted>`), and write-payload maps (`fields` when
    an object, `custom_fields`, `set_fields`, `add_fields`, `remove_fields`,
    `subtask_fields`, `subtask_custom_fields`, `variables`) keep only their
    keys while omitting their non-null values. Identifiers, flags, queries,
    counts and paths (such as `key`, `id`, `jql`, `confirm`, `dry_run`,
    `expected_count`, `profile`, `instance`, `content_path`, and read-side
    `fields` lists) are kept, with strings cut to 512 bytes, arrays and
    objects cut to 50 entries, and nesting past 6 levels omitted.
  - With `JIRAIYA_LOG_BODIES=1`, content-bearing arguments and write-payload
    map values are recorded too (lifting the default 50-entry and 6-level
    bounds), still secret- and URL-redacted, with strings cut to 64 KiB (and
    strings over 4 MiB summarised as too large to record).
- The `error` of every record gets the URL redaction above for each URL it
  names. A failed request's error names the full request URL; it keeps the
  URL, with the values of secret-looking parameters replaced. The `error` of
  the invocation record, which holds the whole error chain, is redacted the
  same way.

Credentials themselves never reach the log. Your Jira and Confluence
**content** does, if you opt into bodies: `JIRAIYA_LOG_BODIES=1` records issue
descriptions, page bodies and comments as sent and received. `RUST_LOG=debug`
tracing on stderr may also include content; take care when redirecting it to
a file or pasting it into a bug report.

## Headers and bodies

`JIRAIYA_LOG_HEADERS=1` records each request's headers as jiraiya built them
and the response's headers as received, with a repeated header's values joined
by `, ` and sensitive values redacted (see [Redaction](#redaction)). Headers
the HTTP library adds while sending, such as `content-length` and
`accept-encoding`, are not in the record.

`JIRAIYA_LOG_BODIES=1` records each HTTP request's body, its response's body,
and content-bearing MCP tool arguments (see [Redaction](#redaction) for MCP
argument rules):

- A text body (`text/*`, JSON, XML or form data, or a body with no type that
  is valid UTF-8) is recorded as text, with secret-looking values redacted,
  and cut to 64 KiB with a note of its full size. A JSON body that had a value
  redacted is recorded compactly with its keys sorted; one with nothing to
  redact is recorded as it was.
- Any other body, such as a downloaded attachment, is recorded as a summary of
  its size and type, for example `<5120 bytes of image/png, not recorded>`, and
  so is a body over 4 MiB (`too large to record`).
- An attachment upload is streamed from the file as it is sent, so its body is
  recorded as `<streamed body, not recorded>`.
- A request with no body, such as a `GET`, has no `request_body`.

To record a response body, the client reads it in full before handing it on,
so with `JIRAIYA_LOG_BODIES=1` the `elapsed_ms` of a request includes
receiving its body.

## Schema and compatibility

Records are read and written through one forward-compatible struct: every
field is optional on read and omitted on write when empty. A newer reader
accepts an older line and an older reader accepts a newer one. The record `id`
is time-sortable, so sorting lines by `id` approximately sorts them by time.
