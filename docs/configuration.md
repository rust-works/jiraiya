# Configuration

jiraiya is configured through environment variables, with a per-user
`settings.json` file as a fallback. The only per-repository configuration is the
[`comments` settings](#comment-settings).

## `settings.json`

The file lives at `~/.jiraiya/settings.json`. It is optional; a missing file
means environment variables only. A file that exists but cannot be read or
parsed produces a warning and is then ignored. So does one whose existence
cannot be told, because a directory above it cannot be searched, and a symbolic
link that leads nowhere; only a file that is not found is missing. The warning
names the file and what is wrong (for a parse error, the kind of mistake and
its line and column), never the file's contents. `auth login` and `auth logout`
fail instead of changing a file they cannot read.

The MCP server is stricter: it does not start over a file that cannot be read
or parsed, even an empty one or one that holds only credentials, since the file
may restrict its tools. See [A settings file that cannot be
loaded](mcp.md#a-settings-file-that-cannot-be-loaded).

```json
{
  "env": {
    "ATLASSIAN_INSTANCE_URL": "https://org.atlassian.net",
    "ATLASSIAN_EMAIL": "me@example.com",
    "ATLASSIAN_API_TOKEN": "..."
  },
  "profiles": {
    "work": {
      "env": {
        "ATLASSIAN_INSTANCE_URL": "https://work.atlassian.net",
        "ATLASSIAN_EMAIL": "me@work.example",
        "ATLASSIAN_API_TOKEN_COMMAND": "/opt/homebrew/bin/op read op://Work/atlassian/api-token"
      }
    }
  },
  "mcp": {
    "log_level": "info",
    "max_response_bytes": 102400
  }
}
```

| Key        | Meaning                                                                                  |
|------------|------------------------------------------------------------------------------------------|
| `env`      | Fallback values for environment variables when no profile is active                      |
| `profiles` | Named `env` bundles; see [Profiles](#profiles)                                           |
| `mcp`      | Defaults for the `jiraiya-mcp` server; see [MCP settings](#mcp-settings)                 |
| `comments` | How `confluence sync` keeps and sends comments; see [Comment settings](#comment-settings) |

Because the `env` maps hold credentials, `jiraiya auth login` and
`jiraiya auth logout` write the file `0600` inside a `0700` `~/.jiraiya/`
directory and re-tighten both on every write. Keep the same permissions if
you edit the file by hand.

## Resolution order

Each variable read through the settings fallback is looked up in this order,
stopping at the first non-empty value:

| Situation                                                | Lookup order                                  |
|----------------------------------------------------------|-----------------------------------------------|
| No profile selected                                      | process environment, then the base `env` map  |
| A profile selected, a credential variable                | `profiles.work.env` only                      |
| A profile selected, any other variable                   | process environment, then `profiles.work.env` |

A profile is selected by `--profile work` or, without the flag,
`JIRAIYA_PROFILE=work`. The two select the same way; the flag wins when both
are given, and an empty or blank `JIRAIYA_PROFILE` selects nothing.

The credential variables are every `ATLASSIAN_*` variable (with the `_FILE`,
`_COMMAND` and `_ENV` forms of the tokens), `JIRAIYA_INSTANCE` and
`JIRAIYA_ALLOW_INSECURE_HTTP`. Apart from those under a selected profile,
exported shell or CI variables win over `settings.json`.

### A selected profile and `--instance`

A profile names the credentials and the site together, so they come from one
place: `profiles.work.env`. An exported `ATLASSIAN_API_TOKEN`,
`ATLASSIAN_INSTANCE_URL` or `JIRAIYA_INSTANCE` is ignored, rather than pairing
one site's token with another site. The first time credentials are loaded,
jiraiya logs a warning naming each exported credential variable it ignores
(including `JIRAIYA_ALLOW_INSECURE_HTTP`, which a profile must set in its own
map). A credential the profile lacks is an error naming the profile and any
exported variable that would have supplied it; it is not borrowed from the
environment.

`--instance <URL>` still overrides the site, but with a profile it must be a
site those credentials belong to, or the command is refused before anything
is sent:

- the profile's own `ATLASSIAN_INSTANCE_URL`, compared after normalising
  (case of the host, default port, trailing slash); or
- for a profile with a Cloud API token (email and token) whose own site is on
  Atlassian Cloud, another Atlassian Cloud site, since the token works on
  every site of the account and Atlassian runs them all.

A PAT never leaves its profile's site, Cloud credentials never go to a
self-hosted site, and a profile with no `ATLASSIAN_INSTANCE_URL` lends its
credentials to no `--instance`. These are the rules the MCP server applies to
a tool call's [`profile` and `instance`](mcp.md#profile-and-instance), and to
its own `JIRAIYA_PROFILE` and `JIRAIYA_INSTANCE`.

Without a profile, `--instance` (or `JIRAIYA_INSTANCE`) behaves as before: the
credentials come from the process environment, then the base `env` map, and
go to the `--instance` URL once it passes the
[instance URL checks](#the-instance-url).

### Keeping a token out of the file

A profile reads its token from its own `env` map, so a token that used to be
exported next to `JIRAIYA_PROFILE` must move into the profile. To keep the
secret itself out of `settings.json`, give the profile a `_FILE`, `_COMMAND`
or `_ENV` form (see [secret sources](secret-commands.md)):

```json
{
  "profiles": {
    "work": {
      "env": {
        "ATLASSIAN_INSTANCE_URL": "https://work.atlassian.net",
        "ATLASSIAN_EMAIL": "me@work.example",
        "ATLASSIAN_API_TOKEN_FILE": "/run/secrets/work-atlassian-token"
      }
    }
  }
}
```

A `_COMMAND` can read the token from wherever the old variable came from,
for example a secret manager (`op read op://Work/atlassian/api-token`).

Where only an environment variable can carry the token, such as an MCP
client's `env` block or a CI job, export it under a name of your own and point
the profile's `_ENV` form at it. It runs nothing and works on every platform:

```json
{
  "profiles": {
    "work": {
      "env": {
        "ATLASSIAN_INSTANCE_URL": "https://work.atlassian.net",
        "ATLASSIAN_EMAIL": "me@work.example",
        "ATLASSIAN_API_TOKEN_ENV": "WORK_ATLASSIAN_TOKEN"
      }
    }
  }
}
```

The profile reads `WORK_ATLASSIAN_TOKEN` from the process environment, while
the site stays the profile's own. The name must be a variable of your own:
`_ENV` refuses another `_ENV` and jiraiya's own variables, such as
`ATLASSIAN_API_TOKEN`, which the profile ignores (see
[`_ENV`](secret-commands.md#_env)).

## Profiles

A profile is a named `env` bundle, so one machine can hold several credential
sets (for example a `work` and a `personal` Atlassian site) and pick one per
invocation, in the style of the AWS CLI's `--profile`.

Select a profile with the global `--profile` flag or the `JIRAIYA_PROFILE`
environment variable. The flag wins; either keeps the process environment out
of the credentials (see
[A selected profile and `--instance`](#a-selected-profile-and---instance)):

```bash
jiraiya --profile work jira read PROJ-1
JIRAIYA_PROFILE=work jiraiya confluence search --space ENG
```

- **Isolated.** When a profile is active the base `env` map is not consulted.
  A key missing from the profile fails rather than silently reusing a base
  credential against the wrong site. Put values every profile needs into each
  profile.
- **Unknown profile is an error.** A typo fails before any request:
  `unknown profile 'wrok'; known profiles: personal, work`.
- **Listing.** `jiraiya auth status` ends with the profile names and marks the
  selected one, also when the credentials are missing or refused. The MCP
  `atlassian_auth_status` tool lists them under `profiles`.
- **Populating.** `jiraiya --profile work auth login` writes to
  `profiles.work.env`, exactly where a later `--profile work` looks. An
  exported token does not block it, as a selected profile does not read one.
  `auth logout` removes credentials from the active profile only.

The MCP server's Jira and Confluence tools take a `profile` parameter that
selects a profile for one call. Like `--profile`, that selection reads the
credential variables only from the profile's own `env` map. See
[`profile` and `instance`](mcp.md#profile-and-instance).

For a Server/Data Center profile, replace `ATLASSIAN_EMAIL` and
`ATLASSIAN_API_TOKEN` with `ATLASSIAN_PAT`, and include any context path in
`ATLASSIAN_INSTANCE_URL`.

## Atlassian credentials

| Variable                      | Meaning                                                                       |
|-------------------------------|-------------------------------------------------------------------------------|
| `ATLASSIAN_INSTANCE_URL`      | Site URL, e.g. `https://org.atlassian.net` or `https://jira.example.com/jira` |
| `ATLASSIAN_EMAIL`             | Account email; required with `ATLASSIAN_API_TOKEN`                            |
| `ATLASSIAN_API_TOKEN`         | Cloud API token, sent with the email as Basic authentication                  |
| `ATLASSIAN_PAT`               | Server/Data Center personal access token, sent as a Bearer token              |
| `JIRAIYA_INSTANCE`            | Overrides `ATLASSIAN_INSTANCE_URL`; set by `--instance <URL>`                 |
| `JIRAIYA_OAUTH_CLIENT_ID`     | The OAuth app's client ID, for `jiraiya login`; see [oauth.md](oauth.md)       |
| `JIRAIYA_OAUTH_CLIENT_SECRET` | The OAuth app's client secret (a secret, with `_FILE`, `_COMMAND`, `_ENV`)     |
| `JIRAIYA_OAUTH_REDIRECT_PORT` | The loopback port of the login's callback URL; default `8976`                  |
| `JIRAIYA_ALLOW_INSECURE_HTTP` | `1` permits an `http://` instance URL other than Atlassian Cloud; see below   |

- Cloud uses `ATLASSIAN_INSTANCE_URL`, `ATLASSIAN_EMAIL` and
  `ATLASSIAN_API_TOKEN`. Server/Data Center uses `ATLASSIAN_INSTANCE_URL` and
  `ATLASSIAN_PAT`, with no email.
- Configure only one token mode. If both an API token and a PAT are
  configured, loading fails with a conflict; jiraiya never switches modes after
  an authentication failure.
- `--instance <URL>` is accepted by `jira`, `confluence` and `auth status`. It
  changes only the site; the email and token still come from the environment
  or settings. `JIRAIYA_INSTANCE` is read from the process environment only,
  not from `settings.json`. With a selected profile (`--profile` or
  `JIRAIYA_PROFILE`), the CLI ignores `JIRAIYA_INSTANCE` and `--instance` must
  name a site of the profile's credentials; see
  [A selected profile and `--instance`](#a-selected-profile-and---instance).
- `jiraiya auth login` (or `auth login --auth-mode bearer` for a PAT) writes
  these keys for you.

### The instance URL

The instance URL is checked wherever it comes from (`auth login`,
`ATLASSIAN_INSTANCE_URL`, `--instance` or `JIRAIYA_INSTANCE`) before any
credentials are sent to it. A trailing slash is removed. It is refused, with a
message naming the fix, when it:

- has no scheme (`example.atlassian.net`): write `https://example.atlassian.net`;
- has a path on an Atlassian Cloud host (`*.atlassian.net`, or the legacy
  `*.jira.com`), such as an address
  copied from the browser: Cloud sites have none, so use the site alone. Other
  hosts keep their path, which is the Server/Data Center context path;
- has a query string, a fragment, or a user name or password;
- uses `http://`, which would send the email and token, or the PAT, unencrypted.
  An Atlassian Cloud site is never accepted over `http://`. For a Server/Data
  Center site that is only reachable over plain HTTP on a private network, set
  `JIRAIYA_ALLOW_INSECURE_HTTP=1`, in the environment or in the profile's `env`
  map. `http://localhost`, `http://127.0.0.1` and `http://[::1]` need no opt-in,
  because the request does not leave the machine.

`auth login` checks the URL before asking for the token, and saves nothing when
it is refused.

### What login and logout change

`auth login` prompts for the instance URL and then the email and API token, or
the PAT. The token is not shown as you type or paste it, and Ctrl-C at that
prompt turns the terminal's echo back on before login exits: with status 130 on
Unix, and on Windows with `STATUS_CONTROL_C_EXIT` (`0xC000013A`), as Ctrl-C
would end it anyway (Ctrl-Break there does the same). On Windows this applies in a console (Windows Terminal,
PowerShell, `cmd`); Git Bash under mintty does not present a console, so the
token is still shown there. Piped input is read as it is, on every platform.
Login writes to the active profile's `env` map (the base `env` map without a
profile), creating the file if needed, and does not contact the site. When it
replaces an OAuth login, it asks Atlassian to revoke that one.

- It saves `ATLASSIAN_INSTANCE_URL` with `ATLASSIAN_EMAIL` and
  `ATLASSIAN_API_TOKEN`, or with `ATLASSIAN_PAT`.
- It removes the other mode's keys from the same map (`ATLASSIAN_PAT` after a
  Basic login; the email and API token after a Bearer login), including the
  secret's `_FILE`, `_COMMAND` and `_ENV` forms.
- It removes a `_FILE` or `_ENV` form of the secret it saves.
- It refuses, saving nothing, if that map fetches the secret it would save with
  a `_COMMAND`, or if `ATLASSIAN_API_TOKEN` or `ATLASSIAN_PAT`, in any of the
  four forms, is set in the process environment.

Either login also removes an OAuth login's keys from the map, and `jiraiya login`
removes the API token's and the PAT's (see [oauth.md](oauth.md)). Both then revoke
the OAuth login they replaced, and [say when they could
not](oauth.md#replacing-a-login).

`auth logout` (also `jiraiya logout`) removes `ATLASSIAN_INSTANCE_URL`,
`ATLASSIAN_EMAIL`, `ATLASSIAN_API_TOKEN` and `ATLASSIAN_PAT`, and an OAuth
login's tokens, site and scopes, with the `_FILE`, `_COMMAND` and `_ENV` forms
of the secrets among them, from the active profile's map (or the base map). The OAuth app's
client ID and secret are yours: `logout` leaves them, and `login` does not write
them. Other settings and maps are kept and exported variables stay set. An
API token or a PAT is not revoked at Atlassian; an OAuth login is, as far as
Atlassian allows, and `logout` says when it could not be (see
[oauth.md](oauth.md#where-the-login-lives)).

### Server and Data Center personal access tokens

Jira 8.14 and later and Confluence 7.9 and later issue personal access tokens,
which are sent as Bearer tokens:

```bash
jiraiya auth login --auth-mode bearer
jiraiya auth status --service jira
jiraiya auth status --service confluence   # for a Confluence site
```

Or set the variables, or keep them in a profile, away from Cloud credentials:

```json
{
  "profiles": {
    "self-hosted": {
      "env": {
        "ATLASSIAN_INSTANCE_URL": "https://jira.example.com/jira",
        "ATLASSIAN_PAT_FILE": "/run/secrets/atlassian-pat"
      }
    }
  }
}
```

```bash
jiraiya --profile self-hosted auth status
```

- **Include any context path** in the URL, such as
  `https://jira.example.com/jira` or `https://docs.example.com/confluence`.
- **One mode at a time.** `ATLASSIAN_API_TOKEN` always means Basic
  authentication and needs `ATLASSIAN_EMAIL`; `ATLASSIAN_PAT` needs no email. If
  both tokens are configured, from any source, loading fails with a conflict. A
  blank token is rejected, and jiraiya never switches modes after an
  authentication failure. An email on its own does not prevent PAT
  authentication.
- **Verification.** With a PAT, `auth status` calls `/rest/api/2/myself` for
  Jira and `/rest/api/user/current` for Confluence, both under the instance URL
  (no `/wiki` is added). An anonymous answer counts as a failure even with HTTP
  200.
- **Limits.** With a PAT, Jira commands call REST API v2 (`/rest/api/2`)
  where it serves the same call as Cloud's v3, in v2's own form where that
  differs (search, the changelog, create screens, favourite filters, users,
  watchers, filter shares, and the project, priority and resolution lists).
  Users are named by user name there, where Cloud takes an account ID. Those
  that carry rich text (ADF on Cloud, wiki markup there), use Cloud-only
  endpoints or name users by account ID are refused before anything is sent.
  [`--format wiki`](user-guide.md#wiki-markup-on-server-and-data-center) reads,
  writes, creates and comments in wiki markup, unconverted.
  The user guide lists
  [what works on Jira Server and Data Center](user-guide.md#jira-server-and-data-center).
  Confluence commands call the v1 REST API (`/rest/api`), in its own form
  where it differs from Cloud's (search, listings, attachments, deletes, users).
  Those that
  carry bodies (ADF on Cloud, storage format there), use Cloud-only endpoints
  or name users by account ID are refused the same way.
  [`--format storage`](user-guide.md#storage-format-on-server-and-data-center)
  reads, writes, creates and comments in storage format, unconverted. See
  [what works on Confluence Server and Data Center](user-guide.md#confluence-server-and-data-center).
  Cloud OAuth 2.0 (3LO) is available with `jiraiya login`, for Cloud only: see
  [oauth.md](oauth.md).
- **OAuth 2.0 (3LO).** `jiraiya login` saves `ATLASSIAN_OAUTH_ACCESS_TOKEN`,
  `ATLASSIAN_OAUTH_REFRESH_TOKEN` (both secrets, with the usual `_FILE`,
  `_COMMAND` and `_ENV` forms), `ATLASSIAN_OAUTH_EXPIRES_AT`,
  `ATLASSIAN_OAUTH_CLOUD_ID`, `ATLASSIAN_OAUTH_SCOPES`,
  `ATLASSIAN_OAUTH_ACCOUNT_ID` and `ATLASSIAN_OAUTH_ACCOUNT_TOKENS` (see
  [oauth.md](oauth.md#where-the-login-lives)) beside
  `ATLASSIAN_INSTANCE_URL`. The app's `JIRAIYA_OAUTH_CLIENT_ID` and
  `JIRAIYA_OAUTH_CLIENT_SECRET` are read, never written. An OAuth login counts as a third token mode:
  with `ATLASSIAN_API_TOKEN` or `ATLASSIAN_PAT` in the same place it is a
  conflict. Requests go to Atlassian's API gateway, not to the site, and the
  access token is refreshed (and the rotated refresh token written back to
  `settings.json`) as it expires. A login that comes from the environment, or
  from a `_FILE`, `_COMMAND` or `_ENV` form, cannot be written back and is not
  refreshed. Under `--profile` the app's ID and secret come from the profile's
  own `env` map. The login's site is `ATLASSIAN_INSTANCE_URL` as set where its
  cloud ID is (the process environment, or the same `env` map). See
  [oauth.md](oauth.md).
- The `atlassian_auth_status` MCP tool reports `has_pat`, `has_token` (an API
  token is configured), `has_oauth` and an `oauth` block (the site's cloud ID,
  scopes, when the access token expires, whether it can be refreshed; never a
  token) for an OAuth login, `auth_mode` (`basic`, `bearer` or `oauth`) and
  `configuration_state` (`missing`,
  `incomplete`, `configured` or `conflict`) without reading secret files,
  running helpers or contacting the site. `instance_url_error` says why the
  instance URL would be refused, when it would be.
- **Plain HTTP.** An `http://` instance URL needs
  `JIRAIYA_ALLOW_INSECURE_HTTP=1`; see [The instance URL](#the-instance-url).

### When a request fails

- **Credentials rejected.** Jira answers a request with rejected credentials as
  it would an anonymous user, with empty results or "does not exist". jiraiya
  reads the `X-Seraph-LoginReason` header it sends and fails with
  `authentication failed: the credentials were rejected` instead. Confluence
  Cloud sends no such header and answers with 401, 403 or 404; check the
  credentials with `jiraiya auth status --service confluence`.
- **Wrong address.** A 404 that says the site is unavailable, or that is an
  HTML page, is reported with advice to check the instance URL.
  `jiraiya auth status` reports a 404 as a site or product that was not found,
  not as a failed sign-in.
- **Error bodies** are quoted up to 2000 characters. An HTML error page is
  named by its title and size.

[Troubleshooting](troubleshooting.md) lists the common errors and their causes.

### `_FILE`, `_COMMAND` and `_ENV` companions

Every secret jiraiya reads (`ATLASSIAN_API_TOKEN`, `ATLASSIAN_PAT`, an OAuth
login's two tokens and `JIRAIYA_OAUTH_CLIENT_SECRET`) accepts a `<NAME>_FILE`
companion (an absolute path to a file holding the secret), a
`<NAME>_COMMAND` companion (a command whose output is the secret, such as
`op read …`) and a `<NAME>_ENV` companion (the name of another environment
variable holding the secret, read from the process environment). The first
place that sets any of the four spellings is used, and setting two in the
same place is an error. See [secret-commands.md](secret-commands.md) for the
rules, recipes, and these two tuning variables:

| Variable                              | Default | Meaning                                                     |
|---------------------------------------|---------|-------------------------------------------------------------|
| `JIRAIYA_SECRET_COMMAND_TIMEOUT_SECS` | `60`    | Time limit for a `_COMMAND` helper                          |
| `JIRAIYA_SECRET_COMMAND_TTL_SECS`     | `300`   | How long a fetched secret is reused; `0` disables the cache |

## HTTP timeouts

| Variable                            | Default | Meaning                                        |
|-------------------------------------|---------|------------------------------------------------|
| `JIRAIYA_HTTP_CONNECT_TIMEOUT_SECS` | `10`    | Time limit for establishing a connection       |
| `JIRAIYA_HTTP_READ_TIMEOUT_SECS`    | `120`   | Time limit for each read of a response         |
| `JIRAIYA_HTTP_MAX_RETRY_WAIT_SECS`  | `60`    | Longest wait before retrying a limited request |

Values are whole seconds. A missing, non-numeric, zero or negative value falls
back to the default. All three are read through the settings fallback, so they
can also go in an `env` map. See
[Rate limits and timeouts](troubleshooting.md#rate-limits-and-timeouts) for when
a request is retried.

## Editor

`jiraiya jira edit` and `jiraiya confluence edit` open the content in
`JIRAIYA_EDITOR`, falling back to `EDITOR`. If neither is set they prompt for
an editor command. The value may include arguments, e.g. `code --wait`. These
two variables are read from the process environment only, not from
`settings.json`.

Both commands print the path of the temporary file and then ask to accept, show,
edit or quit. If an accepted change cannot be applied (an invalid document, or a
request the server rejects), the error is shown and the menu returns, so the
file can be edited and accepted again. After a Confluence version conflict,
accepting again cannot succeed: quit and start a new edit.

The file is deleted once all of its content has been applied, when you quit
without a failed change, and when there is nothing to apply: nothing was edited,
or the edit only respells the document. The file is kept, and its path printed,
if you leave after a change failed or if input ends while it holds unapplied
edits; in both cases the command exits with an error. End of input never applies
anything.

Part of an edit may not be applied although the document is valid: text that
conversion drops (such as an image title, which ADF has no place for), a link
that Confluence will change, a table cell or inline file border or a
[link on media in a `mediaGroup`](specs/jfm.md#links-and-comments-on-media) it
will not store, [media](specs/jfm.md#mediainline) it will rewrite, and a value
that is declined (such as an emptied title or summary, or a changed read-only
field). The warning says which. If nothing else is left to send, this counts as
a change that cannot be applied, as does one Confluence accepts without making a
new version. If the rest is written, the command ends there instead of returning
to the menu: it keeps the file, says what is missing and exits with an error, so
that you can run `edit` again and copy it over. [Writing a document back](specs/jfm.md#writing-a-jira-document-back)
has the details.

## Request log

The request log is controlled by these variables, read from the process
environment only. See [log.md](log.md) for details.

| Variable                 | Meaning                                                                |
|--------------------------|------------------------------------------------------------------------|
| `JIRAIYA_LOG_FILE`       | Override the log path (default `<state_dir>/jiraiya/log.jsonl`)        |
| `JIRAIYA_LOG_DISABLE`    | `1` turns logging off                                                  |
| `JIRAIYA_LOG_BODIES`     | `1` records request and response bodies (redacted, up to 64 KiB each)  |
| `JIRAIYA_LOG_HEADERS`    | `1` records (redacted) request and response headers                    |
| `JIRAIYA_LOG_MAX_SIZE`   | Rotate the log when it would exceed this size, e.g. `10mb` (Unix only) |
| `JIRAIYA_LOG_KEEP_FILES` | Rotated files to keep (default `3`)                                    |

## Comment store

[`confluence sync`](user-guide.md#syncing-comments-for-offline-use) keeps what it reads in
`jiraiya/confluence` in the per-user data folder: `~/.local/share` on Linux (or
`XDG_DATA_HOME`), `~/Library/Application Support` on macOS and `%APPDATA%` on Windows.
[`confluence comment stored`](user-guide.md#reading-stored-comments-offline) reads it offline.
The store also holds the
[comments queued to send](user-guide.md#commenting-offline-and-sending-later), and, in each
site's `accounts.json`, which account ID each configured login (for Basic authentication, your
email address) last synced as. All of it is readable by you alone.

| Variable            | Meaning                                                             |
|---------------------|---------------------------------------------------------------------|
| `JIRAIYA_STORE_DIR` | Keep the store in this folder instead. It must be an absolute path. |

It is read from the process environment only.

## Comment settings

```json
{ "comments": { "store": "repo", "sync": "manual", "send": "ask" } }
```

| Key     | Values                        | Meaning                                                                 |
|---------|-------------------------------|-------------------------------------------------------------------------|
| `store` | `private` (default), `repo`   | Whether comments are also [kept in the repository](user-guide.md#sharing-comments-through-git) |
| `sync`  | `manual` (default), `background` | For editors that sync by themselves; jiraiya checks it and does nothing with it |
| `send`  | `ask` (default), `auto`       | Whether `confluence sync` sends what is queued without `--send` or asking |

They are read from `~/.jiraiya/settings.json`, which holds for you everywhere, and from
`.jiraiya/settings.json` at the root of the git repository the command is run in (the
nearest folder, from the current one up, that holds `.git`), which you can commit for
everyone who works there.

A repository's file is written by whoever wrote the repository, so it can do little:

- Only `comments` and its three keys are taken from it. It cannot set a site, a credential,
  an environment variable, a command or a path. Anything else in it, and a value that is
  not one of the above, is reported on stderr and has no effect. So is a file that is not a
  JSON object, is over 64 KiB, or is a link.
- `"send": "auto"` **is taken only from your own file.** In a repository's it is reported and
  ignored. A repository may say `"send": "ask"`, and then you are asked there although your
  own file says `auto`.
- For `store`, what your own file says wins over the repository's. Set
  `"store": "private"` there to keep your comments out of every repository.

If your home folder is itself a git repository, it has no repository file: its
`.jiraiya/settings.json` is your own.

## MCP settings

The `mcp` section of `settings.json` holds defaults for `jiraiya-mcp`. Every
field is optional.

| Field                | Effect                                                              | Fallback                                        |
|----------------------|---------------------------------------------------------------------|-------------------------------------------------|
| `log_level`          | Tracing filter for the server, e.g. `info` or `jiraiya::mcp=debug`  | `warn`; `RUST_LOG` overrides it                 |
| `max_response_bytes` | Cap on a tool result (exceptions below); `0` disables truncation    | 100 KB                                          |
| `read_only`          | `true` exposes only the read-only tools                             | `false`; `JIRAIYA_MCP_READ_ONLY` overrides it   |
| `toolsets`           | Toolsets to expose, e.g. `["jira-core", "confluence-pages"]`        | every tool; `JIRAIYA_MCP_TOOLSETS` overrides it |
| `enabled_tools`      | Tools to expose by name, in addition to `toolsets`                  | none; `JIRAIYA_MCP_ENABLED_TOOLS` overrides it  |
| `disabled_tools`     | Tools to hide by name                                               | none; `JIRAIYA_MCP_DISABLED_TOOLS` overrides it |

The tool selection is not read from the `env` maps: a `JIRAIYA_MCP_*` variable
set in one stops the server. So does a selection anywhere else than directly in
the top-level `mcp` section, in a profile for example, or a miscased `mcp`; see
[A selection in the wrong place](mcp.md#a-selection-in-the-wrong-place).

`log_level` and the tool selection are read once at start-up, so a change needs
a server restart. `max_response_bytes` is read per tool call; documents, and
what some writes say they did, are not cut (see
[mcp.md](mcp.md#response-size-cap)). See [Tool selection](mcp.md#tool-selection).

## Tracing

The CLI writes tracing to stderr, filtered by `RUST_LOG` (default `warn`):

```bash
RUST_LOG=jiraiya=debug jiraiya jira read PROJ-123
```
