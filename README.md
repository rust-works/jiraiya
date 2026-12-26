<!-- The mascot is centred above the title on narrow screens and floated
     beside the introduction on wide ones. At the other width each copy shows
     docs/images/blank.svg, an image a fraction of a pixel tall. Renderers
     that ignore <picture> show only the floated copy. -->
<p align="center"><picture>
  <source media="(max-width: 600px)" srcset="docs/images/jiraiya.svg">
  <img src="docs/images/blank.svg" width="200" alt="">
</picture></p>

# jiraiya

<picture>
  <source media="(max-width: 600px)" srcset="docs/images/blank.svg">
  <img src="docs/images/jiraiya.svg" align="right" width="160" alt="The kanji 油 (abura, oil) brushed on Jiraiya's toad-summoning scroll, with a toad beside it, in ukiyo-e style">
</picture>

[![License: BSD-3-Clause](https://img.shields.io/badge/License-BSD%203--Clause-blue.svg)](LICENSE)

jiraiya is a command-line tool and an MCP server for Jira and Confluence. It
reads and writes issues, pages and comments as **JFM** (JIRA-Flavored
Markdown), a Markdown dialect that converts to and from Atlassian Document
Format (ADF) and has syntax for structure such as panels, layouts, status
lozenges and inline-comment anchors.
[What that does and does not guarantee](docs/why-jfm.md#what-is-guaranteed-and-what-is-not).

It ships two binaries:

- `jiraiya`: the CLI.
- `jiraiya-mcp`: a [Model Context Protocol](https://modelcontextprotocol.io)
  server exposing the same operations as tools, for Claude Code, Claude
  Desktop and other MCP clients.

jiraiya was extracted from [omni-dev](https://github.com/rust-works/omni-dev). If
you used `omni-dev atlassian`, see
[migrating from omni-dev](docs/migrating-from-omni-dev.md).

## Install

```bash
# CLI only
cargo install jiraiya

# CLI and the MCP server
cargo install jiraiya --features mcp

# From the repository
cargo install --git https://github.com/rust-works/jiraiya --features mcp
```

Building from source needs Rust 1.92 or newer.

Release archives (`jiraiya-linux.tar.gz`, `jiraiya-linux-arm64.tar.gz`,
`jiraiya-macos-arm64.tar.gz`, `jiraiya-windows.zip`) are attached to each
[release](https://github.com/rust-works/jiraiya/releases) and contain both
`jiraiya` and `jiraiya-mcp`. `SHA256SUMS` beside them lists their checksums:
`sha256sum --ignore-missing -c SHA256SUMS` (on macOS,
`shasum -a 256 --ignore-missing -c SHA256SUMS`) in the download directory
checks an archive.

The Linux binaries are linked dynamically against glibc and are supported on
**glibc 2.35 or newer** (Ubuntu 22.04 and Debian 12 qualify). The release build
fails if a binary needs a newer glibc than that. On an unsupported host, build
from source with `cargo install` as above.

`jiraiya completions <shell>` prints a completion script for `bash`, `zsh`,
`fish`, `powershell` or `elvish`:

```bash
# Add to ~/.bashrc:
eval "$(jiraiya completions bash)"
```

See [shell completion](docs/shell-completion.md) for the other shells.

## Authentication

### Atlassian Cloud

Create an [API token](https://id.atlassian.com/manage-profile/security/api-tokens),
then run:

```bash
jiraiya auth login      # prompts for instance URL, email and API token
jiraiya auth status     # verifies the credentials against Jira
jiraiya auth status --service confluence
```

`auth login` stores the credentials in the `env` map of
`~/.jiraiya/settings.json` (file `0600`, directory `0700`). `auth logout`
removes them.

You can set the same values as environment variables instead. The process
environment takes precedence over `settings.json`:

| Variable                 | Meaning                                        |
|--------------------------|------------------------------------------------|
| `ATLASSIAN_INSTANCE_URL` | Instance URL, e.g. `https://org.atlassian.net` |
| `ATLASSIAN_EMAIL`        | Account email (Cloud only)                     |
| `ATLASSIAN_API_TOKEN`    | Cloud API token (Basic authentication)         |
| `ATLASSIAN_PAT`          | Server/Data Center personal access token       |

`ATLASSIAN_API_TOKEN` and `ATLASSIAN_PAT` also accept a `_FILE` companion (a
path to a file holding the secret), a `_COMMAND` companion (a command that
prints it, such as a password manager CLI) and an `_ENV` companion (the name of
another environment variable holding it). So do jiraiya's other secrets, the
tokens of an OAuth login and the OAuth app's client secret. See
[docs/secret-commands.md](docs/secret-commands.md).

### Atlassian Cloud with OAuth 2.0

To sign in with your browser instead, register an OAuth app once (about five
minutes) and run `jiraiya login`; `jiraiya logout` signs out. The tokens are
kept in `settings.json` and refreshed on their own, and the MCP server uses them
too. See [docs/oauth.md](docs/oauth.md) for the app, the scopes it needs and what
OAuth cannot do (`jira dev`, Server and Data Center).

### Server and Data Center (personal access tokens)

For Jira 8.14+ or Confluence 7.9+, use a bearer PAT instead of an email and
API token:

```bash
jiraiya auth login --auth-mode bearer   # prompts for instance URL and PAT
jiraiya auth status --service jira
```

Include any context path in the instance URL, e.g.
`https://jira.example.com/jira`. Configure only one token mode: if both
`ATLASSIAN_API_TOKEN` and `ATLASSIAN_PAT` are set, loading fails with a
conflict. With a PAT, Jira commands use REST API v2 where it serves the same
call as Cloud's v3, in v2's own form where that differs, naming users by user
name where Cloud takes an account ID; those that need rich text (ADF),
Cloud-only endpoints or account IDs are refused before anything is sent
(`--format wiki` reads and writes descriptions and comments as wiki markup). See
[what works on Jira Server and Data Center](docs/user-guide.md#jira-server-and-data-center).
Confluence commands use the v1 REST API (`/rest/api`), in its own form where it
differs from Cloud's (search, listings, attachments, deletes, users); those that
need bodies (ADF), Cloud-only endpoints or account IDs are refused the same way
(`--format storage` reads, writes and creates pages, blog posts and comments in
storage format):
see
[what works on Confluence Server and Data Center](docs/user-guide.md#confluence-server-and-data-center).

### Profiles and instance override

Several credential sets can live side by side as named profiles in
`settings.json`. Select one with the global `--profile <NAME>` flag or
`JIRAIYA_PROFILE`:

```bash
jiraiya --profile work auth login
jiraiya --profile work jira read PROJ-1
```

To target a different instance for one command without switching profile,
pass `--instance <URL>` (or set `JIRAIYA_INSTANCE`). It is accepted by
`jira`, `confluence`, `search`, `activity` and `auth status`. With a profile selected by
`--profile` or `JIRAIYA_PROFILE`, the credentials and the site come from the
profile alone: exported `ATLASSIAN_*` variables and `JIRAIYA_INSTANCE` are
ignored, and `--instance` must be a site of the profile's credentials.

`jiraiya auth status` lists the configured profile names.

See [docs/configuration.md](docs/configuration.md) for the full resolution
rules.

## Commands

The [user guide](docs/user-guide.md) covers each command; `jiraiya help-all`
prints every flag.

| Command      | Purpose                                                               |
|--------------|-----------------------------------------------------------------------|
| `jira`       | Issues, search, transitions, comments, links, agile, fields, ...      |
| `confluence` | Pages, search, comments, labels, attachments, spaces, ...             |
| `search`     | Combined full-text search across Jira and Confluence in one call      |
| `activity`   | Standup / user activity report across Jira and Confluence (`standup`) |
| `convert`    | Offline JFM ↔ ADF conversion                                          |
| `auth`       | `login`, `logout`, `status`                                           |
| `log`        | Search the local request log; `log prune` trims it                    |
| `resources`  | Print embedded reference material, such as the JFM spec               |

### Jira

```bash
# Fetch an issue as JFM, or as raw ADF
jiraiya jira read PROJ-123
jiraiya jira read PROJ-123 --format adf --out-file issue.json

# Push an edited document back: the description, plus every frontmatter field
# you changed (asks for confirmation first)
jiraiya jira write PROJ-123 issue.md
jiraiya jira write PROJ-123 issue.md --dry-run

# Fetch, edit in $JIRAIYA_EDITOR or $EDITOR, push
jiraiya jira edit PROJ-123

# Search with convenience filters or raw JQL
jiraiya jira search --project PROJ --status Open
jiraiya jira search --jql 'project = PROJ AND assignee = currentUser()' -o json

# Check JQL without searching, and look up its fields and values
jiraiya jira jql check 'project = PROJ AND status = Done'
jiraiya jira jql suggest status

# Open an issue, a board or a search in the browser (--print prints the URL instead)
jiraiya jira open PROJ-123
jiraiya jira board open 3
jiraiya jira search --project PROJ --status Open --web

# Create an issue from a JFM file
jiraiya jira create issue.md --project PROJ --type Task --summary "Fix bug"

# Clone an issue with its sub-tasks, links and attachments
jiraiya jira clone PROJ-123 --with-subtasks --with-links --with-attachments

# Workflow transitions
jiraiya jira transition list PROJ-123
jiraiya jira transition execute PROJ-123 "In Progress"

# Comments and links
jiraiya jira comment add PROJ-123 comment.md
jiraiya jira link create --type Blocks --inward PROJ-1 --outward PROJ-2
```

Other `jira` subcommands: `assign`, `delete`, `dev`, `project`, `priority`,
`resolution`, `field`, `board`, `sprint`, `label`, `changelog`, `attachment`,
`watcher`, `vote`, `notify`, `worklog`, `user`, `version`, `component` and
`filter`.
Listing commands accept `-o table|json|yaml|yamls|jsonl|csv|plain`. `csv` is
for spreadsheets and `plain`, tab-separated without a header, for shell
pipelines ([CSV and plain output](docs/user-guide.md#csv-and-plain-output)).

### Confluence

```bash
# Read a page (current or a historical version)
jiraiya confluence read 12345678
jiraiya confluence read 12345678 --version 3
# Read it as raw Confluence XHTML storage format (read-only on Cloud), or as it shows with macros expanded (read-only)
jiraiya confluence read 12345678 --format storage
jiraiya confluence read 12345678 --rendered

# Search, create, update
jiraiya confluence search --space ENG --title auth
jiraiya confluence create page.md --space ENG --title "New Page"
jiraiya confluence write 12345678 page.md   # refuses a stale or mismatched document

# Open a page or blog post in the browser
jiraiya confluence open 12345678

# Download a page or folder tree, or a whole space, as JFM files. Pages inside
# folders are included, and the command fails if anything could not be fetched
jiraiya confluence download 12345678 --output-dir ./docs
jiraiya confluence download --space ENG --output-dir ./eng
jiraiya confluence download --space ENG --output-dir ./eng --resume

# Export a page tree or a space to HTML, to open in a browser and read offline
jiraiya confluence download --space ENG --format html --include-attachments --output-dir ./eng-html

# Compare two versions
jiraiya confluence compare run 12345678 --from previous --to latest

# Anchor an inline comment to text on the page
jiraiya confluence comment add-inline 12345678 note.md --anchor-text "rollout plan"

# Copy a page's comments and history into a local store
jiraiya confluence sync 12345678
```

Other `confluence` subcommands: `edit`, `delete`, `publish`, `restore`, `move`,
`copy`, `label`, `attachment`, `children`, `history`, `user`, `group`, `space`,
`watcher`, `restriction`, `template` (with `create --template`), `views` and
`stale` (page analytics).

`confluence download` backs a file up under `.backups/` before replacing it
(`--on-conflict skip` or `overwrite` change that), and `--resume` fetches only
the pages and attachments that are not there. The old files of a page renamed or
moved since the last download are moved under `.backups/` too, unless
`--on-conflict skip` is given. `jira attachment download`,
`jira attachment images` and `confluence attachment download` never replace a
file unless `--overwrite` is passed.

Commands that overwrite, delete or revoke something ask for confirmation; pass
`--force` to skip the prompt, or `--dry-run` (where offered) to preview. In a
script, where there is nobody to answer, such a command fails without `--force`
and changes nothing. A dry run of a create or write makes the same read-only
checks as the command itself (custom field names and option values, the target
page or space), so it reads from the site when there is something to check; each
command's `--help` says when.

A command whose output is closed before it finishes, as in
`jiraiya jira search --project PROJ | head -1`, stops and exits with status 141,
as a shell reports a process ended by `SIGPIPE`.

### Offline conversion

`convert` needs no credentials:

```bash
jiraiya convert to-adf page.md > page.json
jiraiya convert from-adf page.json > page.md
jiraiya convert splice page.md edited.json > new.md
```

`to-adf` validates the result against the Confluence content model (for
example, `expand` cannot appear inside `panel`); `--no-validate` skips that.
`splice` writes edited ADF back into its JFM source, changing only what differs,
and `to-adf --source-map` gives the lines of each block
([user guide](docs/user-guide.md#offline-conversion)).

## MCP server

`jiraiya-mcp` speaks MCP over stdio. It needs the `mcp` feature (see
[Install](#install)) and reads the same credentials as the CLI.

Claude Code, per project (`.mcp.json` at the repository root):

```json
{
  "mcpServers": {
    "jiraiya": {
      "command": "jiraiya-mcp"
    }
  }
}
```

Or for all projects:

```bash
claude mcp add jiraiya jiraiya-mcp
```

Claude Desktop (`~/Library/Application Support/Claude/claude_desktop_config.json`
on macOS, `%APPDATA%\Claude\claude_desktop_config.json` on Windows) takes the
same `mcpServers` block.

The server exposes `jira_*` and `confluence_*` tools, `atlassian_search`,
`atlassian_activity`, `atlassian_auth_status`, `atlassian_convert` and
`log_search`, plus the resources
`jira://issue/{key}`, `confluence://page/{id}`, `confluence://blogpost/{id}`,
`jiraiya://specs/ai-workflow` and `jiraiya://specs/jfm`.
Destructive tools require `confirm: true`. See [docs/mcp.md](docs/mcp.md) for
the tool catalogue, resources, settings and troubleshooting.

## JFM

A JFM document is YAML frontmatter followed by a Markdown body. Read and
write commands use it by default (`--format jfm`); pass `--format adf` for raw
ADF JSON.

- [JFM specification](docs/specs/jfm.md), also available offline as
  `jiraiya resources show specs/jfm` and over MCP as `jiraiya://specs/jfm`.
- [AI workflow guide](docs/specs/ai-workflow.md): read, edit, dry run, write,
  for an assistant; also `jiraiya resources show specs/ai-workflow`.
- [Why JFM?](docs/why-jfm.md): why jiraiya edits Atlassian content as Markdown
  instead of raw ADF.

## Request log

Every invocation, and every HTTP request it makes, is appended to a local
NDJSON log (`<state_dir>/jiraiya/log.jsonl`; on macOS, which has no state
directory, `~/Library/Application Support/jiraiya/log.jsonl`).
Authentication headers are redacted and bodies are not recorded unless you
opt in.

```bash
jiraiya log -n 20                                  # recent activity
jiraiya log --service jira --status 5xx --since 2h
jiraiya log --query 'method:POST AND status:4xx' --follow
jiraiya log prune --older-than 30d
```

Set `JIRAIYA_LOG_DISABLE=1` to turn it off. See [docs/log.md](docs/log.md).

## Debugging

Tracing goes to stderr and is controlled by `RUST_LOG` (default `warn`):

```bash
RUST_LOG=jiraiya=debug jiraiya jira read PROJ-123
```

## Documentation

- [User guide](docs/user-guide.md): the Jira and Confluence commands
- [Migrating from omni-dev](docs/migrating-from-omni-dev.md)
- [Troubleshooting](docs/troubleshooting.md)
- [Shell completion](docs/shell-completion.md)
- [Configuration](docs/configuration.md): `settings.json`, profiles,
  environment variables
- [Secret commands](docs/secret-commands.md): `_FILE`, `_COMMAND` and `_ENV`
  credential sources
- [MCP server](docs/mcp.md)
- [Request log](docs/log.md)
- [JFM specification](docs/specs/jfm.md) and [Why JFM?](docs/why-jfm.md)
- [Architecture decision records](docs/adrs/README.md)
- [Contributing](CONTRIBUTING.md)

## License

BSD 3-Clause. See [LICENSE](LICENSE).
