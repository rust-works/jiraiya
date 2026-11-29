# Configuration

jiraiya is configured through environment variables, with a per-user
`settings.json` file as a fallback. There is no per-repository configuration.

## `settings.json`

The file lives at `~/.jiraiya/settings.json`. It is optional; a missing file
means environment variables only. A file that exists but fails to parse
produces a warning and is then ignored.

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

| Key        | Meaning                                                                  |
|------------|--------------------------------------------------------------------------|
| `env`      | Fallback values for environment variables when no profile is active      |
| `profiles` | Named `env` bundles; see [Profiles](#profiles)                           |
| `mcp`      | Defaults for the `jiraiya-mcp` server; see [MCP settings](#mcp-settings) |

Because the `env` maps hold credentials, `jiraiya auth login` and
`jiraiya auth logout` write the file `0600` inside a `0700` `~/.jiraiya/`
directory and re-tighten both on every write. Keep the same permissions if
you edit the file by hand.

## Resolution order

Each variable read through the settings fallback is looked up in this order,
stopping at the first non-empty value:

| Situation                                    | Lookup order                                  |
|----------------------------------------------|-----------------------------------------------|
| No profile active                            | process environment, then the base `env` map  |
| `--profile work` (or `JIRAIYA_PROFILE=work`) | process environment, then `profiles.work.env` |

Exported shell or CI variables therefore always win over `settings.json`.

## Profiles

A profile is a named `env` bundle, so one machine can hold several credential
sets (for example a `work` and a `personal` Atlassian site) and pick one per
invocation, in the style of the AWS CLI's `--profile`.

Select a profile with the global `--profile` flag or the `JIRAIYA_PROFILE`
environment variable; the flag wins:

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
- **Populating.** `jiraiya --profile work auth login` writes to
  `profiles.work.env`, exactly where a later `--profile work` looks.
  `auth logout` removes credentials from the active profile only.

For a Server/Data Center profile, replace `ATLASSIAN_EMAIL` and
`ATLASSIAN_API_TOKEN` with `ATLASSIAN_PAT`, and include any context path in
`ATLASSIAN_INSTANCE_URL`.

## Atlassian credentials

| Variable                 | Meaning                                                                       |
|--------------------------|-------------------------------------------------------------------------------|
| `ATLASSIAN_INSTANCE_URL` | Site URL, e.g. `https://org.atlassian.net` or `https://jira.example.com/jira` |
| `ATLASSIAN_EMAIL`        | Account email; required with `ATLASSIAN_API_TOKEN`                            |
| `ATLASSIAN_API_TOKEN`    | Cloud API token, sent with the email as Basic authentication                  |
| `ATLASSIAN_PAT`          | Server/Data Center personal access token, sent as a Bearer token              |
| `JIRAIYA_INSTANCE`       | Overrides `ATLASSIAN_INSTANCE_URL`; set by `--instance <URL>`                 |

- Cloud uses `ATLASSIAN_INSTANCE_URL`, `ATLASSIAN_EMAIL` and
  `ATLASSIAN_API_TOKEN`. Server/Data Center uses `ATLASSIAN_INSTANCE_URL` and
  `ATLASSIAN_PAT`, with no email.
- Configure only one token mode. If both an API token and a PAT are
  configured, loading fails with a conflict; jiraiya never switches modes after
  an authentication failure.
- `--instance <URL>` is accepted by `jira`, `confluence` and `auth status`. It
  changes only the site; the email and token still come from the environment
  or settings.
- `jiraiya auth login` (or `auth login --auth-mode bearer` for a PAT) writes
  these keys for you. Logging in with one mode removes the other mode's keys
  from the same map.

### When a request fails

- **Credentials rejected.** Jira answers a request with rejected credentials as
  it would an anonymous user, with empty results or "does not exist". jiraiya
  reads the `X-Seraph-LoginReason` header it sends and fails with
  `authentication failed: the credentials were rejected` instead. Confluence
  Cloud sends no such header and answers with 403 or 404; check the credentials
  with `jiraiya auth status --service confluence`.
- **Wrong address.** A 404 that says the site is unavailable, or that is an
  HTML page, is reported with advice to check the instance URL.
  `jiraiya auth status` reports a 404 as a site or product that was not found,
  not as a failed sign-in.
- **Error bodies** are quoted up to 2000 characters. An HTML error page is
  named by its title and size.

### `_FILE` and `_COMMAND` companions

`ATLASSIAN_API_TOKEN` and `ATLASSIAN_PAT` also accept a `<NAME>_FILE`
companion (an absolute path to a file holding the secret) and a
`<NAME>_COMMAND` companion (a command whose output is the secret, such as
`op read …`). Set only one of the three spellings in each place. See
[secret-commands.md](secret-commands.md) for the rules, recipes, and these
two tuning variables:

| Variable                              | Default | Meaning                                                     |
|---------------------------------------|---------|-------------------------------------------------------------|
| `JIRAIYA_SECRET_COMMAND_TIMEOUT_SECS` | `60`    | Time limit for a `_COMMAND` helper                          |
| `JIRAIYA_SECRET_COMMAND_TTL_SECS`     | `300`   | How long a fetched secret is reused; `0` disables the cache |

## HTTP timeouts

| Variable                            | Default | Meaning                                  |
|-------------------------------------|---------|------------------------------------------|
| `JIRAIYA_HTTP_CONNECT_TIMEOUT_SECS` | `10`    | Time limit for establishing a connection |
| `JIRAIYA_HTTP_READ_TIMEOUT_SECS`    | `120`   | Time limit for each read of a response   |

Values are whole seconds. A missing, non-numeric, zero or negative value falls
back to the default. Both are read through the settings fallback, so they can
also go in an `env` map.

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

The file is deleted once its content has been applied, when you quit without a
failed change, and when nothing was edited. It is kept, and its path printed, if
you leave after a change failed (the command then exits with an error) or if
input ends while it holds unapplied edits. End of input never applies
anything.

## Request log

The request log is controlled by these variables, read from the process
environment only. See [log.md](log.md) for details.

| Variable                 | Meaning                                                                |
|--------------------------|------------------------------------------------------------------------|
| `JIRAIYA_LOG_FILE`       | Override the log path (default `<state_dir>/jiraiya/log.jsonl`)        |
| `JIRAIYA_LOG_DISABLE`    | `1` turns logging off                                                  |
| `JIRAIYA_LOG_BODIES`     | `1` records request and response bodies                                |
| `JIRAIYA_LOG_HEADERS`    | `1` records (redacted) request and response headers                    |
| `JIRAIYA_LOG_MAX_SIZE`   | Rotate the log when it would exceed this size, e.g. `10mb` (Unix only) |
| `JIRAIYA_LOG_KEEP_FILES` | Rotated files to keep (default `3`)                                    |

## MCP settings

The `mcp` section of `settings.json` holds defaults for `jiraiya-mcp`. Both
fields are optional.

| Field                | Effect                                                             | Fallback                        |
|----------------------|--------------------------------------------------------------------|---------------------------------|
| `log_level`          | Tracing filter for the server, e.g. `info` or `jiraiya::mcp=debug` | `warn`; `RUST_LOG` overrides it |
| `max_response_bytes` | Cap on a tool response before truncation; `0` disables truncation  | 100 KB                          |

`log_level` is read once at start-up, so a change needs a server restart.
`max_response_bytes` is read per tool call. See [mcp.md](mcp.md).

## Tracing

The CLI writes tracing to stderr, filtered by `RUST_LOG` (default `warn`):

```bash
RUST_LOG=jiraiya=debug jiraiya jira read PROJ-123
```
