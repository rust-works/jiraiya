# Secret sources: `_FILE` and `_COMMAND`

jiraiya reads two secrets, `ATLASSIAN_API_TOKEN` (Cloud) and `ATLASSIAN_PAT`
(Server/Data Center). Each can come from the process environment or from the
`env` map in `~/.jiraiya/settings.json`, in one of three spellings:

| Variable       | Meaning                                        |
|----------------|------------------------------------------------|
| `NAME`         | The secret itself.                             |
| `NAME_FILE`    | An absolute path to a file holding it.         |
| `NAME_COMMAND` | A command whose standard output is the secret. |

So the full set is `ATLASSIAN_API_TOKEN`, `ATLASSIAN_API_TOKEN_FILE`,
`ATLASSIAN_API_TOKEN_COMMAND`, `ATLASSIAN_PAT`, `ATLASSIAN_PAT_FILE` and
`ATLASSIAN_PAT_COMMAND`. Configure only one authentication mode (API token or
PAT).

Set **one** spelling per place. Two in the same place (both exported, or both
in the same settings.json map) is an error naming them. Across places the
usual precedence applies: the process environment beats settings.json, so an
exported `ATLASSIAN_API_TOKEN_COMMAND` overrides an `ATLASSIAN_API_TOKEN` in
settings.json. Under a selected profile (`--profile`, `JIRAIYA_PROFILE` or an
MCP tool call's `profile`), only the profile's own `env` map is read for these
variables; see
[A selected profile and `--instance`](configuration.md#a-selected-profile-and---instance).
An empty value counts as unset.

## `_FILE`

The file follows the Docker/Kubernetes secrets convention:

- The path must be absolute. Symlinks are followed and the target must be a
  regular file.
- On Unix the file must be owned by you and not readable or writable by
  group or other (`chmod 600`), or owned by root and not writable by group or
  other. Windows has no check.
- Exactly one trailing `\n` or `\r\n` is removed. An empty file is an error.
- Errors name the variable, path, mode and owner, never the file contents.

## `_COMMAND`

`_COMMAND` fetches the secret on demand from a store that does not keep it as
plaintext on disk.

### What it protects, and what it does not

`_COMMAND` removes the secret from disk, from your environment, and from
settings.json. Whether it also stops another process running as you from
reading the secret depends on the **store**, not on jiraiya: that process can
read settings.json, see the command, and run it.

- A store that **prompts on every use** makes that process cause a prompt you
  can see and refuse.
- A store that does not prompt only keeps the secret off disk.

### Recipes

Prompting per use:

```sh
# 1Password CLI with the desktop app's biometric approval.
ATLASSIAN_API_TOKEN_COMMAND='/opt/homebrew/bin/op read op://Private/atlassian/api-token'
```

How long one approval lasts is 1Password's setting (per command or per
terminal session), not jiraiya's; check it before relying on it.

```sh
# macOS keychain item with an empty trusted-application list (`-T ""`), so
# macOS asks before any program, `security` included, reads it.
security add-generic-password -s jiraiya-atlassian -a "$USER" -w -T ""
ATLASSIAN_API_TOKEN_COMMAND='/usr/bin/security find-generic-password -s jiraiya-atlassian -w'
```

The keychain prompt behaviour is macOS's and has not been verified on every
macOS version; run `security find-generic-password` from a second terminal and
confirm it asks before you depend on it.

Keeps it off disk only (any process running as you can run these without a
prompt):

```sh
# Linux Secret Service, `pass`.
ATLASSIAN_PAT_COMMAND='/usr/bin/secret-tool lookup service jiraiya key atlassian-pat'
ATLASSIAN_PAT_COMMAND='/usr/bin/pass show jiraiya/atlassian-pat'
```

The same `security find-generic-password` command over a keychain item created
without `-T ""` also reads without a prompt, because the item trusts
`security` itself.

### How the command is run

- **No shell.** The value is split into arguments like a shell would split it
  (quotes and backslashes), then the program is run directly, so `;`, `|`,
  `$(…)` and `~` mean nothing. Write `sh -c '…'` yourself when you need a
  pipeline. The splitting follows POSIX rules, where a backslash escapes the
  next character, so on Windows put a path in single quotes
  (`'C:\Program Files\…\op.exe' read …`).
- **Program lookup.** A bare program name is looked up on `PATH`. An MCP
  client may start `jiraiya-mcp` with a minimal `PATH`, so prefer an absolute
  path. The error says so when the program is not found.
- **Input and output.** Standard input is `/dev/null`. Standard output, up to
  64 KiB, is the secret, with one trailing newline removed. Standard error is
  not shown on success; on failure the first 512 bytes are appended to the
  error.
- **Failure.** A non-zero exit, no output, or output that is not UTF-8 is an
  error. Errors name the variable and the program, never the arguments or the
  output. A failing helper's own standard error is shown, so a helper that
  echoes its arguments in an error message shows them.
- **Environment.** The command inherits your environment minus every jiraiya
  secret and its `_FILE`/`_COMMAND` companion.
- **Timeout.** 60 seconds, then the command is killed, along with anything it
  started when there is no terminal (the MCP server, a pipe). With a terminal
  attached the helper stays in your foreground process group, so one that
  prompts on the terminal (`pass`, `gpg`'s curses pinentry) works; only the
  helper itself is killed on a timeout. A biometric prompt needs a person, so
  raise the limit if you are slow to approve:
  `JIRAIYA_SECRET_COMMAND_TIMEOUT_SECS=120`.
- **Caching.** A successful result is reused for 300 seconds, keyed by
  command, so one invocation (or a burst of MCP tool calls) prompts once;
  simultaneous callers share a single run. `JIRAIYA_SECRET_COMMAND_TTL_SECS=0`
  turns the cache off (and prompts on every resolution); a rotated secret is
  picked up within the TTL. A failure is never cached.
- **Status checks.** The `atlassian_auth_status` MCP tool reports a secret as
  configured when `NAME_COMMAND` or `NAME_FILE` is set, without running the
  command or reading the file. `jiraiya auth status` does resolve the secret,
  because it verifies the credentials against the server.

### In settings.json

```json
{ "env": { "ATLASSIAN_API_TOKEN_COMMAND": "/opt/homebrew/bin/op read op://Private/atlassian/api-token" } }
```

An MCP server started by an editor or desktop app does not inherit your shell,
so settings.json is a good place for its secret sources. `settings.json` is
read only from your home directory, so a repository you clone cannot supply a
command. A command in that file runs whenever a command needs the secret; keep
the file `0600`, as jiraiya writes it.

## Logging in

`auth login` writes the new credential to settings.json as plaintext, which
would replace your store. So when the map it would write to holds a
`NAME_COMMAND` for a secret it would write, it **refuses**, before writing
anything, and tells you which one. It also refuses while either token
(`ATLASSIAN_API_TOKEN` or `ATLASSIAN_PAT`, in any spelling) is set in the
process environment, because that would shadow or conflict with the saved
value. Store the new value in your store (or remove the `_COMMAND` line, or
unset the exported variable) and run the command again. `auth logout` removes the `NAME`, `NAME_FILE` and
`NAME_COMMAND` entries.

## Not covered

Reading the OS keychain directly, without a command, is not built. The design
is recorded in [ADR-0089](adrs/adr-0089.md) (`_FILE`) and
[ADR-0090](adrs/adr-0090.md) (`_COMMAND`).
