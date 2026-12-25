# MCP server

`jiraiya-mcp` is a [Model Context Protocol](https://modelcontextprotocol.io)
server that lets AI assistants (Claude Code, Claude Desktop, the MCP
Inspector, custom agents) work with Jira and Confluence over stdio instead of
shelling out to the CLI. Its tools mirror the `jiraiya` commands.

It is a second binary, built only with the `mcp` Cargo feature, so a plain
`cargo install jiraiya` pulls in no MCP dependencies.

## Install

```bash
cargo install jiraiya --features mcp
# or, from the repository:
cargo install --git https://github.com/rust-works/jiraiya --features mcp
```

This installs both `jiraiya` and `jiraiya-mcp`. The release archives also
contain both binaries.

`jiraiya-mcp` reads the same credentials as the CLI: the `ATLASSIAN_*`
environment variables or `~/.jiraiya/settings.json`. Run `jiraiya auth login`
once and the server picks the credentials up. See
[configuration.md](configuration.md).

## Setup

### Claude Code

Per project, create `.mcp.json` at the repository root:

```json
{
  "mcpServers": {
    "jiraiya": {
      "command": "jiraiya-mcp"
    }
  }
}
```

Or register it for all projects:

```bash
claude mcp add jiraiya jiraiya-mcp
```

### Claude Desktop

Edit `~/Library/Application Support/Claude/claude_desktop_config.json` on
macOS (or `%APPDATA%\Claude\claude_desktop_config.json` on Windows):

```json
{
  "mcpServers": {
    "jiraiya": {
      "command": "jiraiya-mcp"
    }
  }
}
```

An `env` block in the client configuration passes environment variables to
the server, for example to select its default profile or turn on tracing. A
single tool call can choose another profile or site with its
[`profile` and `instance`](#profile-and-instance) parameters.

With `JIRAIYA_PROFILE`, the server's credentials come from that profile's
`env` map in `settings.json` alone, as with the CLI's `--profile`: an
`ATLASSIAN_*` variable in the same `env` block is ignored (the server logs a
warning naming it the first time it loads credentials), so put the token in
the profile, as a `_FILE`, `_COMMAND` or `_ENV` form if it must stay out of
the file (see
[Keeping a token out of the file](configuration.md#keeping-a-token-out-of-the-file)).
A `JIRAIYA_INSTANCE` next to it must be a site of that profile's credentials;
if it is not, the server logs the refusal at startup and every call without a
`profile` is refused with the same message, before anything is sent.

```json
{
  "mcpServers": {
    "jiraiya": {
      "command": "jiraiya-mcp",
      "env": { "JIRAIYA_PROFILE": "work", "RUST_LOG": "debug" }
    }
  }
}
```

A client that can only pass the token as an environment variable can still
feed it to the profile: give the profile
`"ATLASSIAN_API_TOKEN_ENV": "WORK_ATLASSIAN_TOKEN"` and put
`WORK_ATLASSIAN_TOKEN` in the `env` block next to `JIRAIYA_PROFILE`. The
profile reads the token from that variable and keeps its own site (see
[`_ENV`](secret-commands.md#_env)).

### MCP Inspector

```bash
npx @modelcontextprotocol/inspector jiraiya-mcp
```

The Inspector opens a browser UI where you can list tools, resources and
prompts, and call them interactively.

## Configuration (`settings.json`)

Server defaults can be set in the `mcp` section of `~/.jiraiya/settings.json`.
Every field is optional:

```json
{
  "mcp": {
    "log_level": "info",
    "max_response_bytes": 102400
  }
}
```

| Field                | Effect                                                                                                      | Precedence / fallback                                       |
|----------------------|-------------------------------------------------------------------------------------------------------------|-------------------------------------------------------------|
| `log_level`          | Tracing filter for the server (e.g. `info`, `jiraiya::mcp=debug`).                                          | `RUST_LOG` wins when set; otherwise this; otherwise `warn`. |
| `max_response_bytes` | Byte cap on a tool response (see [Response size cap](#response-size-cap)). `0` disables truncation.         | This value; otherwise 100 KB.                               |

`read_only`, `toolsets`, `enabled_tools` and `disabled_tools` choose which
tools the server exposes; see [Tool selection](#tool-selection).

`log_level` and the tool selection are read once at start-up, so changing them
needs a restart. `max_response_bytes` and credentials are read on each tool
call, so changes take effect without restarting.

### A settings file that cannot be loaded

A missing `settings.json` means the defaults. Only a file that is not found is
missing: the server does not start when it cannot tell what the file says about
the [tool selection](#tool-selection), so that a restriction is never silently
dropped. That is so when:

- the file exists, or may exist, and cannot be read: no permission on it or on
  a directory above it, a directory in its place, a loop of symbolic links, on
  Unix a `~/.jiraiya` or a home directory that is not a directory (such as
  `HOME=/dev/null`), or contents that are not UTF-8 text (UTF-16 included);
- it, `~/.jiraiya` or the home directory is a symbolic link to something that
  does not exist, such as a dotfiles checkout or a volume that is not there;
- no home directory can be determined (`HOME` is unset or empty and the system
  has no entry for the user), so there is nowhere to look;
- the file does not parse, whatever it holds: bad JSON such as a trailing
  comma, a value of the wrong type, a file that is empty, blank or cut off, or
  one that starts with a byte order mark;
- the file loads but cannot be searched for a [misplaced
  selection](#a-selection-in-the-wrong-place), because the value of a key the
  server does not know cannot be read, a number too large to represent
  (`1e999`) for example;
- the file sets a `JIRAIYA_MCP_*` variable in an `env` map, where the server
  does not read it.

The server then exits with status 1 and says why on stderr, even if the
`JIRAIYA_MCP_*` variables are set, since the file may restrict more than they
do:

```text
Error: settings.json cannot be loaded, so the MCP tool selection it may configure is unknown and the server does not start; fix the file, or remove it
  Caused by: Failed to parse settings file: /home/me/.jiraiya/settings.json
  Caused by: trailing comma at line 4 column 3
```

The error names the file, the kind of mistake and its line and column, and
never quotes the file, which holds credentials.

This holds for a file that configures no tools at all: a typo in a
`settings.json` that holds only credentials or profiles stops the server too,
where the CLI warns and carries on without the file. An empty file is not a
missing one. To have no settings, remove the file or write `{}` in it.

The tool selection and `log_level` are read once, at start-up. A file that stops
loading while the server runs does not stop it: those two stay as they were,
and the file's profiles, credentials and `max_response_bytes` have no effect
until it loads again. The server says so:

- it logs a warning on stderr when it next reads the file, unless the filter
  set at start-up leaves warnings out;
- `atlassian_auth_status` reports it as `settings_error`, which is absent when
  the file loads or there is none;
- a call that then fails for want of a profile, instance or credentials, the
  status tool with `profile` or `instance` included, says in its error that
  `settings.json` is ignored.

## Tool selection

By default the server exposes all of its tools. Every session pays for their
schemas in context, and any of them can write. Three settings narrow that. Each
can be set in the `mcp` section of `settings.json` or with a variable in the
client's `env` block. A variable that is set and not blank overrides the
setting.

| `settings.json` `mcp` key | Variable                     | Value                                                              |
|---------------------------|------------------------------|--------------------------------------------------------------------|
| `read_only`               | `JIRAIYA_MCP_READ_ONLY`      | `true` or `false` (variable: `1`/`true`/`yes` or `0`/`false`/`no`) |
| `toolsets`                | `JIRAIYA_MCP_TOOLSETS`       | Toolset names (variable: comma-separated)                          |
| `enabled_tools`           | `JIRAIYA_MCP_ENABLED_TOOLS`  | Tool names (variable: comma-separated)                             |
| `disabled_tools`          | `JIRAIYA_MCP_DISABLED_TOOLS` | Tool names (variable: comma-separated)                             |

The server applies them in this order:

1. With `toolsets` or `enabled_tools`, it starts from the tools in those
   toolsets together with the enabled tools. Without either, it starts from
   every tool. A list that is given but empty selects nothing, so
   `"toolsets": []` alone exposes no tools.
2. It removes `disabled_tools`.
3. With `read_only`, it removes every tool whose `readOnlyHint` is not `true`
   (see [Annotations](#annotations)). This step comes last and always wins, so
   an enabled write tool stays hidden. The `*_to_file` tools and the downloads
   write local files, so they are not read-only and are hidden too.

A hidden tool is not in `tools/list`, and a call to it is refused before
anything is checked or sent. The refusal is a tool error (`isError: true`)
that names the tool and the setting that hides it:

```text
tool "jira_create" is not available on this server: the server is in read-only mode (JIRAIYA_MCP_READ_ONLY / mcp.read_only), which exposes only read-only tools
```

A name that is not a tool at all is still the protocol's `tool not found`
error.

When anything is selected, the server's `instructions` end with a sentence
saying how many tools it exposes and why (the toolsets by name, the enabled and
disabled tools by count). `atlassian_auth_status`, when
exposed, reports the selection under `mcp_tools` (`read_only`, `toolsets`,
`enabled_tools`, `disabled_tools`, `exposed` and `total`). With nothing
configured, both are unchanged.

These stop the server at start-up with an error, so a mistake cannot leave a
tool exposed that was meant to be hidden:

- an unknown toolset or tool name;
- a `JIRAIYA_MCP_READ_ONLY` that is not a boolean;
- an `mcp` key that looks like a misspelt selection key, such as `readonly`,
  `readOnly`, `toolset`, `allowed_tools` or `disable_tools`;
- a variable that looks like a misspelt selection variable, such as
  `JIRAIYA_MCP_READONLY`, or a `_FILE`, `_COMMAND` or `_ENV` form of one, such
  as `JIRAIYA_MCP_READ_ONLY_FILE` (only the
  [secrets](secret-commands.md) have those);
- a selection variable whose value is not UTF-8;
- a `JIRAIYA_MCP_*` variable in an `env` map of `settings.json`, the base one
  or a profile's: the selection is never read from those maps;
- a selection anywhere else in `settings.json` than directly in its `mcp`
  section; see [A selection in the wrong place](#a-selection-in-the-wrong-place);
- a `settings.json` that cannot be read, or one that does not parse (a
  `"read_only": "true"` string, a trailing comma or an empty file, for
  example); see [A settings file that cannot be
  loaded](#a-settings-file-that-cannot-be-loaded).

A variable that is set but blank counts as unset. The variables go in the
client's `env` block:

```json
{
  "mcpServers": {
    "jiraiya": {
      "command": "jiraiya-mcp",
      "env": {
        "JIRAIYA_MCP_READ_ONLY": "1",
        "JIRAIYA_MCP_TOOLSETS": "jira-core,confluence-pages"
      }
    }
  }
}
```

Resources follow the read tool they stand in for. `jira://` resources are
listed and served only while `jira_read` is exposed, `confluence://page/`
resources only while `confluence_read` is, and `confluence://blogpost/`
resources only while `confluence_blog_read` is. Otherwise a read is refused
with the tool's reason. `jiraiya://` resources are always served. Read-only
mode keeps all three read tools, so it keeps every resource.

A [rendered read](#rendered-reads) follows `jira_read` too: without it, the Jira
issues on a page are not looked up.

### A selection in the wrong place

The server reads the selection in `settings.json` from the keys of the
top-level `mcp` section only; there is no per-profile one. It does not start
over a file that loads and puts a selection somewhere else, where it would
have no effect:

- a top-level key that is `mcp` but for its case, `-`, `_` or spaces, such as
  `MCP`, whatever it holds;
- `read_only`, `toolsets`, `enabled_tools` or `disabled_tools`, written just
  so, anywhere else: at the top level, in a profile
  (`profiles.work.mcp.read_only`), in an `env` map, in another section or
  nested deeper in `mcp`;
- one of them written with its section (`mcp.read_only`, `MCP_READ_ONLY`) or
  as the variable (`JIRAIYA_MCP_READ_ONLY`, in a pasted client configuration
  for example), anywhere, `mcp` itself included;
- a likely misspelling of one, such as `readOnly` or `tools`, at the top
  level, in a profile, or anywhere under a name that contains `mcp`
  (`mcpp.readOnly`). Deeper in other sections, and in `env` maps, it is taken
  to be about something else.

The names of profiles are yours to choose and are not searched, and other keys
the server does not know are still ignored. In an `env` map, a blank value
counts as unset. The error names the key and never its value:

```text
Error: settings.json has profiles.work.mcp.read_only where the server does not read it, so the server does not start; set read_only directly in the top-level mcp section instead, or remove the key
```

A file can load and still be impossible to search, when a key the server does
not know holds a value that cannot be read: a number too large to represent
(`1e999`), a broken `\u` escape in a string, or nesting too deep. The server
does not start over such a file either: the error says that it `cannot be
searched for a misplaced MCP tool selection`.

### Toolsets

`jira` and `confluence` are umbrellas: each is every toolset of its family.
Every tool is in at least one toolset.

| Toolset                   | Tools | What they do                                                                                                                                                            |
|---------------------------|-------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `jira-core`               | 29    | Read, search, pick, create, write, edit, assign, transition, comment on, label, delete, compute time in status and check permissions on issues                          |
| `jira-jql`                | 4     | Check JQL queries and look up their fields, functions and values                                                                                                        |
| `jira-properties`         | 4     | Entity properties on issues, projects, comments and users                                                                                                               |
| `jira-users`              | 5     | Find Jira users, groups and who can be assigned                                                                                                                         |
| `jira-agile`              | 25    | Boards, epics, sprints, the backlog and ranking                                                                                                                         |
| `jira-forms`              | 5     | Forms (Jira Forms, ProForma) on issues                                                                                                                                  |
| `jira-links`              | 9     | Issue links, remote links and parents                                                                                                                                   |
| `jira-attachments`        | 5     | Issue attachments                                                                                                                                                       |
| `jira-worklogs`           | 5     | Work logged on issues                                                                                                                                                   |
| `jira-watchers`           | 6     | Issue watchers and votes                                                                                                                                                |
| `jira-projects`           | 28    | Projects, roles, schemes, workflows, screens, issue types, statuses, fields, field contexts and schemes, priorities and resolutions                                     |
| `jira-admin`              | 77    | Project create, update, delete, archive, restore; issue archiving, export; versions; components; workflows; screens; custom fields, contexts, options and field schemes |
| `jira-filters`            | 10    | Saved filters and their sharing                                                                                                                                         |
| `jira-dashboards`         | 3     | Dashboards and their gadgets                                                                                                                                            |
| `jira-bulk`               | 10    | Create, move, transition, edit, watch and delete many issues at once                                                                                                    |
| `confluence-pages`        | 24    | Read, search, create, write, push, move, copy, publish, archive, restore and delete pages, their statuses and versions                                                  |
| `confluence-blogs`        | 9     | Blog posts                                                                                                                                                              |
| `confluence-comments`     | 11    | Footer and inline comments                                                                                                                                              |
| `confluence-labels`       | 3     | Page and blog post labels                                                                                                                                               |
| `confluence-attachments`  | 6     | Page and blog post attachments                                                                                                                                          |
| `confluence-folders`      | 4     | Folders                                                                                                                                                                 |
| `confluence-whiteboards`  | 3     | Whiteboards                                                                                                                                                             |
| `confluence-databases`    | 3     | Databases                                                                                                                                                               |
| `confluence-smart-links`  | 3     | Smart Links (embeds) in the content tree                                                                                                                                |
| `confluence-spaces`       | 6     | Spaces and their pages                                                                                                                                                  |
| `confluence-users`        | 3     | Find Confluence users and groups                                                                                                                                        |
| `confluence-tasks`        | 3     | Inline tasks                                                                                                                                                            |
| `confluence-watchers`     | 4     | Page and space watching                                                                                                                                                 |
| `confluence-restrictions` | 8     | Page restrictions, general access, specific access and permitted operations                                                                                             |
| `confluence-bulk`         | 7     | One change to every page a CQL query matches                                                                                                                            |
| `confluence-analytics`    | 3     | Page view counts, likes, and finding stale pages                                                                                                                        |
| `confluence-templates`    | 5     | Page templates                                                                                                                                                          |
| `confluence-properties`   | 4     | Content and space properties on pages, blog posts, comments and spaces                                                                                                  |
| `atlassian`               | 4     | Cross-product search and activity reports, offline JFM and ADF conversion, and the credential status                                                                    |
| `log`                     | 1     | Search the local request log                                                                                                                                            |

The member tools of each toolset are listed in
[`src/mcp/toolsets.rs`](../src/mcp/toolsets.rs).

## Tools

Tools return YAML, matching the CLI's `-o yaml` output. Each tool's
description ends with a `Mirrors \`jiraiya <subcommand>\`` reference, and each
corresponding CLI subcommand's `--help` names its tool, following
[STYLE-0029](STYLE_GUIDE.md#style-0029-mcp-tool--parameter-description-checklist).

### Jira: core (25 tools)

| Tool                   | Purpose                                                                                                                                                                                                                                                                                                       |
|------------------------|---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `jira_read`            | Fetch an issue as JFM or ADF, or one `section` of its description (or of a rich-text `field`). `fields` (IDs or names) or `all_fields` add custom and other fields. The assignee, the reporter and user-valued fields come with their account IDs.                                                            |
| `jira_read_to_file`    | `jira_read` into a local file (`output_file`, with `overwrite`); returns a summary. See [`*_to_file` tools](#_to_file-tools).                                                                                                                                                                                 |
| `jira_read_many`       | Fetch several issues by key or ID in one call (Jira Cloud's bulk read): `{key, content}` each, `content` as `jira_read` returns it, or `{key, error}` for a key not found or not visible. Takes `jira_read`'s `format`, `fields` and `all_fields`.                                                            |
| `jira_search`          | JQL search. Pass raw `jql`, or the `project` / `assignee` / `status` filters (AND-ed), not both, or a saved filter's `filter_id` on its own. `has_more` says the limit cut the results. `fields` adds fields to each issue; `count: true` returns a count.                                                    |
| `jira_pick`            | Issue picker suggestions from partial text or an issue key (or recent history when `query` is omitted), grouped into sections. Optional `current_jql`, `project` (key or ID), `current_issue_key`, `show_sub_tasks`, `show_sub_task_parent`. Jira Cloud only.                                                 |
| `jira_create`          | Create an issue. `custom_fields` takes a `{name-or-id: value}` map resolved against the create screen.                                                                                                                                                                                                        |
| `jira_clone`           | Clone an issue: the fields its create screen accepts (each one not copied is warned of), a `Cloners` link and, if asked, sub-tasks (`subtask_type`, `subtask_custom_fields`), links, attachments.                                                                                                             |
| `jira_bulk_create`     | Create many issues and link them in one call. See [Bulk create](#bulk-create-jira_bulk_create).                                                                                                                                                                                                               |
| `jira_write`           | Update an issue's description, `assignee`, `reporter`, or raw-id `fields`; a JFM document also applies edited frontmatter. `notify_users: false` [need not be honoured](user-guide.md#editing-without-notifying).                                                                                             |
| `jira_patch`           | Edit one part of the description or a rich-text `field` in place: replace the body under a heading (`section`), append to it, or replace text (`find`/`replace`), keeping the rest identical in ADF. See [Section edits](#section-edits-_patch-tools).                                                        |
| `jira_edit`            | Set fields by display name or id (labels, selects, cascading selects, numbers, rich text, time tracking, parent, sprint ID, user pickers by account ID, components, versions and teams by name or ID), coercing values; `null` or `""` clears it. Mirrors `jiraiya jira write --set-field`. Takes `notify_users`. |
| `jira_edit_meta`       | List the fields an issue's edit screen accepts, required-first: `field_id`, `name`, `required`, `schema_type`, `operations`, `allowed_values` (with IDs and cascading `children`) and `default_value`; optional `search` filters by field name or ID.                                                         |
| `jira_permissions`     | Check the authenticated user's Jira permissions globally, on a `project`, or on an `issue` (keys, IDs, or URLs). Optional `permissions` tests specific keys (omitting it checks a curated standard set for the scope); returns `all_allowed` and per-permission `have_permission`. Jira Cloud only.           |
| `jira_assign`          | Assign an issue (`user`: a display name or email, looked up among the users who can be assigned it; an account ID, or a user name on Server and Data Center; `me`; `none` to unassign; `default`). An ambiguous name is refused with the candidates listed. `dry_run`.                                        |
| `jira_transition`      | Transition, with optional `resolution`, `custom_fields`, `comment` ([public on a service project](#comments-on-a-service-management-project)) and its `visibility`, checked against the screen. `dry_run` previews it. `list: true` lists transitions instead.                                                |
| `jira_transition_list` | List the transitions available from the issue's current status. Pass `include_fields: true` to include each transition's screen fields (`field_id`, `name`, `required`, `schema_type`, `operations`, `allowed_values`, `default_value`), sorted required-first.                                                 |
| `jira_comment`         | List (`action: list`, with `author_account_id` and `jsd_public`; `body` in JFM, or `body_adf` with `format: "adf"`) or add (`add`) comments. `add` takes `visibility` (`{type, value}` or `identifier`), `internal` ([service projects](#comments-on-a-service-management-project)) and `dry_run`.            |
| `jira_comment_read`    | Read one comment as JFM or ADF, or one `section` of it as a marked `jira-section` view with a `digest`.                                                                                                                                                                                                       |
| `jira_comment_edit`    | Edit a comment, and optionally its `visibility` restriction (same shape), or remove the restriction with `clear_visibility: true`. Fails if Jira does not apply that change. Takes `notify_users`.                                                                                                            |
| `jira_comment_patch`   | Edit one part of a comment body in place (`section` or `find`/`replace`), keeping the rest of its ADF and its visibility restriction as they are. See [Section edits](#section-edits-_patch-tools).                                                                                                           |
| `jira_comment_delete`  | Delete a comment. Requires `confirm: true`.                                                                                                                                                                                                                                                                   |
| `jira_dev`             | Development information (pull requests, branches, repositories) linked to an issue. Not with an OAuth login.                                                                                                                                                                                                  |
| `jira_user_search`     | Resolve a display name or email to an `accountId`.                                                                                                                                                                                                                                                            |
| `jira_user_get`        | Resolve `accountId`s to user records.                                                                                                                                                                                                                                                                         |
| `jira_user_assignable` | List the users who can be assigned an issue (`key`) or new issues in `projects`; `query` narrows it, `account_id` checks one.                                                                                                                                                                                 |

On Jira Cloud, `jira_search` (and its `count`) and the bulk tools' `jql` check
the query with Jira's JQL parser first, so a query that names an unknown field,
project or value is an error with Jira's message (`Jira rejected the JQL query:
...`), not an empty result. See [Searching](user-guide.md#searching).

### Jira: everything else (195 tools)

| Family      | Tools                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
|-------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Delete      | `jira_delete`                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| Archiving   | `jira_archive` (`keys` or `jql`), `jira_unarchive`, `jira_archive_status`, `jira_export_archived` (emails the file). See [Archiving issues](user-guide.md#archiving-issues)                                                                                                                                                                                                                                                                                                         |
| Projects    | `jira_project_list`, `jira_project_read`, `jira_project_issue_types`, `jira_project_statuses`, `jira_project_create_meta`, `jira_project_roles` (`project` or `global: true`), `jira_project_role_get` (`role` by ID or name, `exclude_inactive`; Cloud only), `jira_project_create`, `jira_project_update`, `jira_project_delete` (`permanent`, `confirm`), `jira_project_archive` (`confirm`), `jira_project_restore` (`allow_unarchive` for an archived one) (all five take `dry_run`; Cloud only). See [Managing projects](user-guide.md#managing-projects) |
| Groups      | `jira_group_search` (`query`, `limit`; Cloud only), `jira_group_members` (`group` or `group_id`, `include_inactive`, `limit`; Administer Jira; Cloud only)                                                                                                                                                                                                                                                                                                                          |
| Priorities  | `jira_priority_list` (all, or one `project`'s)                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| Resolutions | `jira_resolution_list`                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| Fields      | `jira_field_list`, `jira_field_options` (each option's `disabled`, and a cascading child's `parent_id`/`parent_value`)                                                                                                                                                                                                                                                                                                                                                              |
| Field setup | `jira_field_create`, `jira_field_update`, `jira_field_trash`, `jira_field_restore`, `jira_field_context_list`, `jira_field_context_create`, `jira_field_context_update`, `jira_field_context_delete`, `jira_field_context_add_project`, `jira_field_context_remove_project`, `jira_field_option_add`, `jira_field_option_update`, `jira_field_option_delete`, `jira_field_associate`, `jira_field_scheme_list`, `jira_field_scheme_get`, `jira_field_scheme_clone`, `jira_field_scheme_assign`, `jira_field_scheme_set`, `jira_field_scheme_remove_field` (writes take `dry_run`; Administer Jira; Cloud only). See [Creating and changing custom fields](user-guide.md#creating-and-changing-custom-fields) |
| Workflows   | `jira_workflow_list` (`query`, `project`, `scope`, `active`, `include_transitions`, `limit`; Cloud only), `jira_workflow_get` (`workflow` by name or UUID, or `project` + `issue_type`; resolved statuses and transitions, each rule with its parameters; Cloud only)                                                                                                                                                                                                               |
|             | `jira_workflow_export` and `jira_workflow_export_to_file` (the same selector; the workflow as Jira returns it, as JSON), `jira_workflow_capabilities` (the same selector; the rules the workflow may use); all Cloud only                                                                                                                                                                                                                                                           |
|             | `jira_workflow_copy` (`name`, `copy_screens`, `dry_run`; the copy keeps the source's transition screens and lists them as `shared_screens`, or with `copy_screens` gets copies of its own), `jira_workflow_create` (`definition` or `definition_path`, `name`, `dry_run`), `jira_workflow_update` (the same definition; `confirm`, `dry_run`, `wait`, `timeout_seconds`), `jira_workflow_validate` (`for`), `jira_workflow_delete` (`confirm`, `dry_run`); all Cloud only. See [Writing workflows](user-guide.md#writing-workflows)                                                                                                   |
| Schemes     | `jira_project_schemes` (`project`; schemes by ID and each issue type's workflow and screens), `jira_workflow_scheme_list` (`limit`), `jira_workflow_scheme_get` (`scheme_id`). Company-managed projects; Administer Jira; Cloud only                                                                                                                                                                                                                                                |
|             | `jira_workflow_scheme_create` (`name`, `default_workflow`, `mappings`, `dry_run`), `jira_workflow_scheme_update` (`scheme_id`, `mappings`, `unmap`, `status_moves`, `confirm`, `dry_run`, `wait`, `timeout_seconds`), `jira_workflow_scheme_delete` and `jira_workflow_scheme_assign` (`scheme_id`; `confirm`, `dry_run`); all Cloud only. See [Writing workflow schemes](user-guide.md#writing-workflow-schemes)                                                                   |
| Screens     | `jira_screen_list` (`query`, `scope`, `limit`; Administer Jira; Cloud only), `jira_screen_get` (`screen_id`, optional `project` and `tab`; tabs and ordered fields; Cloud only), `jira_screen_available_fields`, `jira_screen_create`, `jira_screen_copy` (`screen_id`, `name`, `description`; the source's tabs and fields, in order; `dry_run`), `jira_screen_update`, `jira_screen_delete`, `jira_screen_tab_add`, `jira_screen_tab_rename`, `jira_screen_tab_move`, `jira_screen_tab_delete`, `jira_screen_field_add`, `jira_screen_field_remove`, `jira_screen_field_move` (`to`, or `after_field_id`). Writes take `dry_run`; Administer Jira; Cloud only. See [Changing screens](user-guide.md#changing-screens-and-screen-schemes) |
| Screen schemes | `jira_screen_scheme_list`, `jira_screen_scheme_create`, `jira_screen_scheme_update` (`use_default_for`), `jira_screen_scheme_delete`, `jira_issue_type_screen_scheme_list`, `jira_issue_type_screen_scheme_get`, `jira_issue_type_screen_scheme_create`, `_update`, `_set_default`, `_map`, `_unmap`, `_delete` and `_assign` (`project`). Writes take `dry_run`; company-managed projects; Administer Jira; Cloud only                                                             |
| JQL         | `jira_jql_check` (`valid`, `errors`, `warnings`), `jira_jql_fields` (`search`; `total`, `has_more`), `jira_jql_functions`, `jira_jql_suggest`. See [Writing JQL](user-guide.md#writing-jql)                                                                                                                                                                                                                                                                                         |
| Properties  | `jira_property_list`, `jira_property_get`, `jira_property_set` (`dry_run`), `jira_property_delete` (`confirm`, `dry_run`) on `issue`, `project`, `comment` and `user` (`me` on Cloud). See [Entity properties](user-guide.md#entity-properties)                                                                                                                                                                                                                                     |
| Forms       | `jira_form_list`, `jira_form_get`, `jira_form_answer` (`allow_field_overwrite`, `dry_run`), `jira_form_submit` and `jira_form_reopen` (`confirm`, `dry_run`). See [Forms](user-guide.md#forms)                                                                                                                                                                                                                                                                                      |
| Boards      | `jira_board_list` (`total`, `has_more`), `jira_board_issues` (`fields` adds issue fields), `jira_board_backlog` (rank order), `jira_board_config` (columns, filter, estimation, rank field), `jira_board_compare` (`with_board_id`; two boards' settings, and what was not compared), `jira_board_epics`, `jira_board_add` (backlog to board), `jira_board_create`, `jira_board_delete`, `jira_board_quick_filters`, `jira_board_versions`, `jira_board_projects`                   |
| Epics       | `jira_epic_progress` (children, status-category and story-point progress, optional `include_subtasks`, and cross-project issue-link dependencies; select by `keys`, `project`, or `board_id` with optional `done`; Jira Cloud only)                                                                                                                                                                                                                                                 |
| Sprints     | `jira_sprint_list` (`total`, `has_more`), `jira_sprint_read`, `jira_sprint_issues` (`fields` as for boards; both take `sprint_id`, or `board_id` and `position`), `jira_sprint_add`, `jira_sprint_create`, `jira_sprint_update`, `jira_sprint_delete`, `jira_sprint_close`, `jira_sprint_swap`, `jira_sprint_report` (committed, completed, added, removed and carried over, from issue histories; Cloud only)                                                                      |
| Backlog     | `jira_backlog_add` (out of sprints, or to a board's backlog), `jira_issue_rank` (before or after an issue)                                                                                                                                                                                                                                                                                                                                                                          |
| Links       | `jira_link_list`, `jira_link_types`, `jira_link_create`, `jira_link_parent`, `jira_link_remove`, `jira_link_remote_list`, `jira_link_remote_create`, `jira_link_remote_delete`, `jira_link_confluence`                                                                                                                                                                                                                                                                              |
| Labels      | `jira_label_list` (site labels on Jira Cloud, optional `search`, `limit`, `total`, `has_more`), `jira_label_add`, `jira_label_remove` (incremental; report what changed and what was already so)                                                                                                                                                                                                                                                                                    |
| History     | `jira_changelog` (one issue), `jira_changelog_many` (several: `{key, entries}` or `{key, error}` each; Jira Cloud's bulk changelog read, times in UTC), `jira_time_in_status` (time in status, cycle time, lead time and cohort summary for `keys` or `jql`; optional `start_statuses`/`done_statuses`; Cloud only)                                                                                                                                                                 |
| Attachments | `jira_attachment_list`, `jira_attachment_upload`, `jira_attachment_download`, `jira_attachment_images`, `jira_attachment_delete`                                                                                                                                                                                                                                                                                                                                                    |
| Watchers    | `jira_watcher_list`, `jira_watcher_add`, `jira_watcher_remove`                                                                                                                                                                                                                                                                                                                                                                                                                      |
| Votes       | `jira_vote_list` (count, `has_voted`, the voters you may see), `jira_vote_add`, `jira_vote_remove` (your own vote; report whether it changed)                                                                                                                                                                                                                                                                                                                                       |
| Notify      | `jira_notify` (email the issue's `reporter`, `assignee`, `watchers` or `voters`, `users` by account ID and `groups` by name; JFM `body`; `dry_run`)                                                                                                                                                                                                                                                                                                                                 |
| Worklogs    | `jira_worklog_list`, `jira_worklog_timesheet` (cross-issue by user/`all` and date range, with totals; Cloud only), `jira_worklog_add`, `jira_worklog_update`, `jira_worklog_delete` (`adjust_estimate`, `notify_users`, `visibility`, `clear_visibility`)                                                                                                                                                                                                                           |
| Versions    | `jira_version_list`, `jira_version_get` (issue counts), `jira_version_related_work` (Cloud), `jira_version_release_notes` (JFM or YAML, Cloud), `jira_version_create`, `jira_version_edit`, `jira_version_release`, `jira_version_unrelease`, `jira_version_archive`, `jira_version_unarchive`, `jira_version_rename`, `jira_version_merge`, `jira_version_delete`                                                                                                                  |
| Components  | `jira_component_list`, `jira_component_create`, `jira_component_update`, `jira_component_delete`                                                                                                                                                                                                                                                                                                                                                                                    |
| Bulk        | `jira_move`, `jira_bulk_transition`, `jira_bulk_transition_list`, `jira_bulk_edit`, `jira_bulk_fields`, `jira_bulk_delete`, `jira_bulk_watch`, `jira_bulk_unwatch`, `jira_bulk_status`. See [Bulk changes](#bulk-changes-jira_move-jira_bulk_).                                                                                                                                                                                                                                     |
| Filters     | `jira_filter_list`, `jira_filter_get`, `jira_filter_create` (`dry_run`) and `jira_filter_update` (both take `share` and `editors`), `jira_filter_delete`, `jira_filter_favourite` (`favourite: false` removes)                                                                                                                                                                                                                                                                      |
| Sharing     | `jira_filter_share_list`, `jira_filter_share_add` (`project` with an optional `role`, `group`, `group_id`, `account_id`, `authenticated` or `global`), `jira_filter_share_remove`, `jira_filter_share_default`; `edit: true` for editors                                                                                                                                                                                                                                            |
| Dashboards  | `jira_dashboard_list` (`mine`, `favourite`, `name`, `owner_account_id`, `limit`), `jira_dashboard_get` (metadata, shares and gadgets), `jira_dashboard_gadgets` (gadgets with position, colour and module key; Jira Cloud only)                                                                                                                                                                                                                                                     |

`jira_board_list` filters as `jiraiya jira board list` does. `project` (a key or
an ID) lists the boards relevant to the project, which Jira decides: those whose
filter references it, including boards located in another project; a project Jira
cannot find is an error. `name` lists the boards whose name contains the text, as
Jira matches it. `board_type` takes `scrum`, `kanban` or `simple`, in any case, or
a comma-separated list such as `scrum,kanban`; any other type is an error, as it
is from Jira. `jira_project_list` takes `query` and lists the projects whose key
or name contains it, in any case, as `jiraiya jira project list --query` does. A
call with `project`, `name` or `query` goes to Jira each time; other calls are
served from the cached board or project list ([ADR-0004](adrs/adr-0004.md)). A
blank `name` or `query` filters nothing.

`jira_board_config` gives each column's statuses as `{id, name, category}`,
naming them from Jira's status list; `category` is Jira's status category key
(`new`, `indeterminate`, `done` or `undefined`). A status that list does not
hold, or every status if the list cannot be read, has its `id` alone. `jira_board_epics` lists a board's epics with `done` on each, and takes
`done: true` or `false` to keep only those; a team-managed project's epics have
no `name`, so their title is the `summary`.

`jira_board_create` takes a `name`, a `board_type` (`scrum` or `kanban`), the
`filter_id` whose issues it shows, and `project` or `user: true` as its
location, as [`jiraiya jira board create`](user-guide.md#creating-and-deleting-boards)
does. It is not safe to repeat. `jira_board_delete` keeps the board's filter,
issues and sprints; its `dry_run` names the sprints that will be left.

`jira_epic_progress` reads epic children, status-category issue counts and story
points (auto-detected unless `points_field` is set), optional sub-tasks
(`include_subtasks: true`), and cross-project issue-link dependencies for epics
chosen by `keys`, `project`, or `board_id` (with optional `done`). Jira Cloud
only; see [Epic progress and hierarchy](user-guide.md#epic-progress-and-hierarchy).

`jira_board_issues`, `jira_sprint_issues` and `jira_board_backlog` read the Jira
Software API on Jira Cloud, which reports no count: there `total` is the number
returned and `has_more` says the limit cut the listing. With a Server or Data
Center personal access token they read the agile 1.0 listings, whose `total` is
Jira's count.

`jira_version_related_work` lists the related work items linked to a Jira Cloud
version, and `jira_version_release_notes` generates frontmatter-free JFM
release notes from the version's issues (`fixVersion = version_id`) and related
work (`group_by`: `type`, `status`, `priority` or `none`; `resolved_only`;
`include_related_work`; `limit`; `format`: `jfm` default or `yaml`), ready to
pass as `body` to `confluence_create`. Both are Jira Cloud only.

`jira_version_edit` removes a date with `clear_start_date: true` or
`clear_release_date: true`, which it refuses beside the date they remove, and
fails if Jira's answer still has it.

`jira_component_create` and `jira_component_update` take `lead` (an account
ID, a user name on Server and Data Center, or `me`) and `assignee_type`
(`PROJECT_DEFAULT`, `COMPONENT_LEAD`, `PROJECT_LEAD` or `UNASSIGNED`), and the
update `clear_lead: true`, which it refuses beside `lead`. The lead is looked
up first, since Jira saves the rest of a write that it refuses for an unknown
lead. An update fails if Jira's answer does not show the change. An assignee type Jira cannot apply,
such as `COMPONENT_LEAD` with no lead, is kept and returned as a warning;
`jira_component_list` gives the type applied as `real_assignee_type`.

`jira_version_release` counts the version's unresolved issues first:
`move_unfixed_issues_to` moves them to another version and reports
`moved_unresolved_issues` and `moved_to`, `require_resolved: true` refuses the
release while any remain, and without either the reply `{status: ok,
unresolved_issues, warning}` names any left; `dry_run: true` previews the
request. `jira_version_merge` merges `version_id` into `move_issues_to`,
permanently deleting `version_id` and replacing it in `fixVersion` (clearing
`affectedVersion`). `jira_version_delete` takes `move_custom_fields`
(`{customfield_10010: "10001"}`) to move version-picker custom fields as well
as fix and affected versions; custom-field moves need Jira Cloud.

With a Server or Data Center personal access token, the Jira tools call REST
API v2 where it serves the same call as Cloud's v3, and a tool that needs
rich text (ADF), a Cloud-only endpoint or account IDs fails with `... is not
supported on Jira Server/Data Center yet` before sending anything;
`jira_read_many` and `jira_time_in_status` are among them. A
`dry_run` preview shows the v2 path, and refuses as the call would.
`jira_read`, `jira_read_to_file`, `jira_write`, `jira_create`, `jira_comment`,
`jira_comment_read` and `jira_comment_edit` take `format: "wiki"`, which
[passes wiki markup through](user-guide.md#wiki-markup-on-server-and-data-center)
as it is.
`jira_search` (and its `count`), `jira_project_list`, `jira_resolution_list`,
`jira_priority_list` without `project`, `jira_jql_fields`, `jira_jql_functions`
and `jira_jql_suggest` use their v2 forms there; the count is exact, and
priorities and resolutions have no `is_default`. `jira_jql_check` is refused.
`jira_edit_meta`, `jira_changelog`, `jira_changelog_many` (one issue at a time there),
`jira_project_issue_types`, `jira_project_create_meta` and
`jira_filter_favourite` also use their Server/Data Center forms; changelog
authors have no account ID there. So do `jira_user_search`, `jira_user_get`,
`jira_user_assignable`, `jira_watcher_list/add/remove`,
`jira_filter_share_list/add/remove`, `jira_assign` and `jira_priority_list`
with `project` (Data Center 9 and later): users are named by user name there,
so give a user name wherever a tool takes an `account_id`, and read `name` and
`key` instead of `account_id` in their output. `jira_assign` sends
`PUT /rest/api/2/issue/{key}/assignee` with `{"name": …}` (`null` for `none`,
`"-1"` for `default`), looks up a display name, email or user name among the
assignable users, and reports `user_name` in place of `account_id`. `me`,
`none` and `default` are keywords there too. These request shapes follow
Atlassian's REST reference and are not verified against a real instance.
`jira_write` and `jira_create` still refuse a document on Server and Data Center
as rich text, so nothing a user can do there changes yet. For when they stop
refusing, they plan a document's `assignee:` by user name there (looked up among
the assignable users, sent as `{"name": …}`), and refuse `assignee_account_id:`
and `reporter_account_id:`, which have no form there; see
[Jira Server and Data Center](user-guide.md#jira-server-and-data-center).
`jira_notify` and `jira_transition` take user
names the same way, for `users` and for user-valued `custom_fields`, and
`jira_changelog` and `jira_changelog_many` give each author's user name as
`author_name`. The user guide lists
[what works on Jira Server and Data Center](user-guide.md#jira-server-and-data-center).

### Confluence (109 tools)

| Family       | Tools                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
|--------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Pages        | `confluence_read`, `confluence_search` (CQL, or `space`/`title`/`text`/`type`), `confluence_create`, `confluence_write`, `confluence_patch` (one section), `confluence_delete`, `confluence_publish`, `confluence_restore`, `confluence_set_owner` (change a page's owner), `confluence_move`, `confluence_copy`, `confluence_long_task_status`, `confluence_children`, `confluence_download` (recursive, to disk), `confluence_push` (local folder to page tree) |
| Blog posts   | `confluence_blog_list`, `confluence_blog_read`, `confluence_blog_create`, `confluence_blog_write`, `confluence_blog_patch`, `confluence_blog_delete`, `confluence_blog_publish`, `confluence_blog_restore`                                                                                                                                                                                                                                                        |
| To file      | `confluence_read_to_file`, `confluence_blog_read_to_file` (a read into a local file; see [`*_to_file` tools](#_to_file-tools))                                                                                                                                                                                                                                                                                                                                    |
| Versions     | `confluence_history`, `confluence_compare` (structural diff; `detail`: `summary`, `outline` or `full`; returns drill-in cursors), `confluence_compare_section` (one section via a cursor; `format`: `unified`, `side_by_side` or `markdown_inline`)                                                                                                                                                                                                               |
| Statuses     | `confluence_status_get`, `confluence_status_list`, `confluence_status_set`, `confluence_status_clear` (the coloured label beside a title), `confluence_archive` (pages; jiraiya cannot unarchive)                                                                                                                                                                                                                                                                 |
| Comments     | `confluence_comment_list` (`format: "jfm"` default or `"adf"`), `confluence_comment_replies` (`format: "jfm"` default or `"adf"`), `confluence_comment_add`, `confluence_comment_add_inline`, `confluence_comment_reply`, `confluence_comment_edit`, `confluence_comment_delete`, `confluence_comment_resolve`, `confluence_comment_reopen`, `confluence_comment_audit` (anchor drift), `confluence_comment_reanchor`                                             |
| Labels       | `confluence_label_list`, `confluence_label_add`, `confluence_label_remove`                                                                                                                                                                                                                                                                                                                                                                                        |
| Attachments  | `confluence_attachment_list`, `confluence_attachment_upload`, `confluence_attachment_update`, `confluence_attachment_download`, `confluence_attachment_delete`, `confluence_attachment_restore`                                                                                                                                                                                                                                                                   |
| Folders      | `confluence_folder_create`, `confluence_folder_get`, `confluence_folder_delete` (to the trash; children move up to its parent), `confluence_folder_restore` (back under the home page, empty)                                                                                                                                                                                                                                                                     |
| Whiteboards  | `confluence_whiteboard_create` (`private`, `template_key`, `locale`), `confluence_whiteboard_get` (metadata and ancestors), `confluence_whiteboard_delete` (to the trash; never purges)                                                                                                                                                                                                                                                                           |
| Databases    | `confluence_database_create` (`private`), `confluence_database_get` (metadata and ancestors), `confluence_database_delete` (to the trash; never purges)                                                                                                                                                                                                                                                                                                           |
| Smart Links  | `confluence_smart_link_create` (`embed_url`), `confluence_smart_link_get` (metadata, `embed_url` and ancestors), `confluence_smart_link_delete` (to the trash; never purges)                                                                                                                                                                                                                                                                                      |
| Spaces       | `confluence_space_list`, `confluence_space_get` (description, labels, and what you may do there), `confluence_space_pages`, `confluence_space_create` (`private` for a space only you can see), `confluence_space_update` (`name`, `description`, `homepage_id`; `""` clears description), `confluence_space_delete` (permanent, via long-running task)                                                                                                           |
| Users        | `confluence_user_search`, `confluence_user_get`                                                                                                                                                                                                                                                                                                                                                                                                                   |
| Groups       | `confluence_group_search` (names and IDs; restriction tools take either)                                                                                                                                                                                                                                                                                                                                                                                          |
| Tasks        | `confluence_task_list`, `confluence_task_get`, `confluence_task_update` (complete or reopen)                                                                                                                                                                                                                                                                                                                                                                      |
| Watchers     | `confluence_watcher_list` (a page or a space), `confluence_watcher_add`, `confluence_watcher_remove`, `confluence_watcher_status` (a page, a space or a label)                                                                                                                                                                                                                                                                                                    |
| Restrictions | `confluence_restriction_get`, `confluence_restriction_grant`, `confluence_restriction_revoke`                                                                                                                                                                                                                                                                                                                                                                     |
| Access       | `confluence_access_get`, `confluence_access_set`, `confluence_access_grant`, `confluence_access_revoke` (general access and specific access)                                                                                                                                                                                                                                                                                                                      |
| Permissions  | `confluence_permissions` (permitted operations for the current user on a page, blog post, folder, whiteboard, database, Smart Link or space; optional `operations` check for `checks` and `all_allowed`; Confluence Cloud only)                                                                                                                                                                                                                                   |
| Templates    | `confluence_template_list` (global, a space's, or blueprints), `confluence_template_read` (JFM, ADF or storage), `confluence_template_create`, `confluence_template_update` (read-modify-write), `confluence_template_delete` (permanent); `confluence_create` with `template_id` creates a page from one                                                                                                                                                         |
| Bulk         | `confluence_bulk_label_add`, `confluence_bulk_label_remove`, `confluence_bulk_move`, `confluence_bulk_delete` (to the trash), `confluence_bulk_restrict`, `confluence_bulk_watch`, `confluence_bulk_unwatch`. See [Confluence bulk changes](#confluence-bulk-changes-confluence_bulk_)                                                                                                                                                                            |
| Analytics    | `confluence_views` (views and distinct viewers of pages and blog posts, as counts), `confluence_likes` (like count and liker account IDs for pages, blog posts, footer comments and inline comments; optional `count_only`), `confluence_stale_pages` (pages unchanged in `days` days, with views; `max_views` filters); all three only read                                                                                                                     |
| Properties   | `confluence_property_list`, `confluence_property_get`, `confluence_property_set` (`dry_run`), `confluence_property_delete` (`confirm`, `dry_run`) on `page`, `blog`, `comment` and `space`. See [Content and space properties](user-guide.md#content-and-space-properties)                                                                                                                                                                                        |

`confluence_history`, `confluence_compare`, `confluence_comment_list`,
`confluence_comment_add`, `confluence_comment_add_inline`,
`confluence_comment_audit`, `confluence_comment_reanchor`, `confluence_download`
and the three label tools take `blog: true` when the `id` is a blog post's.
`confluence_compare_section` needs no flag: its cursor names the blog post.
`confluence_download` with `blog: true` downloads the one blog post, and takes
no `space`. `confluence_blog_read` takes `version` to read an older version
of a blog post, as `confluence_read` does for a page. The other comment tools
take a comment ID and work for a blog post's comments as they are. A blog
post's `confluence_history` and `confluence_compare` keep their header under
`page`, with `content_type: blogpost` added.

Given a blog post's `id` without `blog: true`, those tools fail with an error
that says to pass `blog: true`, except the three label tools, which take either
ID and say which it is in their result (`Added 1 label(s) to blog post 777.`).
Given a page's `id` with `blog: true`, they fail with an error that says to drop
`blog: true`, the label tools too. The label tools read the content's labels
first, to tell what the `id` is, and refuse a folder or other content that is
neither a page nor a blog post. Either costs one extra
request, made only after Confluence answers the tool's request with a 404 or a
400. When Confluence's answer to it does not say, the error offers the advice
as a possibility.

`confluence_comment_edit`, `confluence_comment_reply`,
`confluence_comment_replies` and `confluence_comment_delete` refuse a comment
that is not of the `kind` given, saying which it is. `confluence_comment_resolve`
and `confluence_comment_reopen` refuse a footer comment, and
`confluence_comment_reanchor` says when the comment is a footer comment, a reply
or on another page, and refuses one that `confluence_comment_audit` reports as
`unanchored` (it has no marker). `confluence_comment_delete` also refuses a comment that has
replies unless `orphan_replies: true`; with it, the result lists them under
[`warnings`](#warnings). Cloud keeps those replies and moves them (see
[Comments](user-guide.md#comments-1) for where).

Cloud keeps the highlight mark of a deleted inline comment in the body, so
`confluence_read` (`confluence_blog_read` for a blog post) still shows its
`annotation-id` span, though page view no longer highlights the text. When
`confluence_comment_delete` deletes the comment that starts a thread, the
result's `message` says so and names the `annotation-id`. A `confluence_write`
or `confluence_blog_write` without it removes the mark.

`confluence_comment_add`, `confluence_comment_add_inline`,
`confluence_comment_reply` and `confluence_comment_edit` refuse a body holding
media whose attachment Confluence cannot find (`id=UNKNOWN_MEDIA_ID`, as for one
in the trash), before any request, unless `unlink_media: true`: Confluence would
store it as `UNKNOWN_ATTACHMENT`. With it, the result warns of the media. On an
existing page or blog post, `confluence_write`, `confluence_blog_write`,
`confluence_patch`, `confluence_blog_patch` and `confluence_comment_reanchor`
keep unchanged `id=UNKNOWN_MEDIA_ID` media by rebuilding their `<ri:attachment>`
references from storage format, refusing only unknown media that cannot be
matched unless `unlink_media: true` (see
[Media Confluence Cannot Find](specs/jfm.md#media-confluence-cannot-find)).

`confluence_read`, `confluence_read_to_file`, `confluence_write`,
`confluence_patch`, `confluence_delete`, `confluence_publish` and
`confluence_restore`, given a blog post's `id`, fail with an error naming
`confluence_blog_read`, `confluence_blog_read_to_file`,
`confluence_blog_write`, `confluence_blog_patch`, `confluence_blog_delete`,
`confluence_blog_publish` or `confluence_blog_restore`, and the blog post tools given a page's `id` name the
page tools. A `dry_run` gives the same error. `confluence_compare`'s errors
name its `from` and `to` parameters, as in
`` Failed to resolve `from` "previous" `` for a page with one version.

The same tools, given an `id` that is neither a page's nor a blog post's, name
what it is: one more request, made only after both have failed to find it. For a
folder the error points to `confluence_folder_get`, `confluence_folder_delete`,
`confluence_folder_restore` or `confluence_children`, as the failed tool needs;
for a whiteboard, database or embed to its `get` or `delete` tool or
`confluence_children`; for a slide to `confluence_children`; and for an
attachment or comment to the tools that take its ID.
`confluence_attachment_list`, `confluence_attachment_upload` and the
`confluence://` resource do so too. See
[the CLI's account](user-guide.md#ids-that-are-neither-a-page-nor-a-blog-post).

`confluence_restore` without `version` brings a trashed page back under the
space's home page, not under its former parent, which Confluence's API no longer
reports. The result names the parent the page is under, and a dry run says where
it will go, in `outcome`. `confluence_delete` names the page or folder the page
was under when it moves it to the trash (not on Server or Data Center); pass
that ID to `confluence_move` as `target_id` after a restore. Without
`recursive: true`, child pages and folders that moved up when the page was
deleted stay where they are: the `outcome` of a `confluence_delete` dry run says
where they move up to (its parent, or the top level of the space), that they are
not deleted, and that a restore would not move them back, and the refusal
without `confirm` says that they move up. A blog post, a purge of a trashed
page, a draft and a delete under a Server or Data Center token have no such
sentence. With `recursive: true` (Confluence Cloud only; cannot be combined with
`purge` or `draft`), `confluence_delete` walks every page and folder under the
page (at most 500 items; refused whole when any child is not current or is a
type jiraiya cannot trash, or when the root or a descendant is the space's home
page): call first with `dry_run: true` to list `items`, `requests` and `count`,
then pass `confirm: true` and `expected_count` set to `count` to move them to
the trash leaves first, returning `{root_id, space_key, count, former_parent,
failure, ids, notes, results}`.

`confluence_status_get`, `confluence_status_list`, `confluence_status_set` and
`confluence_status_clear` take a page's or blog post's `id` (with `blog: true`,
only a blog post's) and behave as [the CLI does](user-guide.md#page-statuses).
Setting or removing a status publishes a new version with the same body, so a
document read before is out of date for a write. A change that would do nothing
is not sent, and its dry run returns `changed: false`.

`confluence_archive` archives the pages in `page_ids` and **cannot be undone
with jiraiya**: Atlassian publishes no API that unarchives a page. Several pages
in one call need Confluence Premium or Enterprise. The `outcome` of its dry run
lists the pages and folders directly under each that are not being archived (see
[archiving pages](user-guide.md#archiving-pages)). It returns `task_id` and
`page_ids`, and by default waits up to 60 s for the task, adding `archived`
(whether every page then read as archived), the finished `task` and any
`failure`. Once the task is started the result always names `task_id`; `wait:
false` returns at once, and `confluence_long_task_status` reads the task.

`confluence_space_create`, `confluence_space_update` and
`confluence_space_delete` manage Confluence Cloud spaces (see
[Children and spaces](user-guide.md#children-and-spaces)). `confluence_space_create`
validates `key` (1–255 ASCII letters and digits) and `name` (up to 200
characters), refuses a key already held by a visible space, and sets
`createPrivateSpace` when `private: true`. `confluence_space_update` reads the
space first so omitted fields keep their current values on the replacement
`PUT`, validates any new `homepage_id` as a published page in that space, clears
`description` when given `""`, and returns `changed: false` without sending a
request when nothing differs unless `allow_unchanged: true`.
`confluence_space_delete` permanently deletes the space and all its content
without sending it to the trash: it requires `confirm: true` (ask the user
first), starts Confluence's long-running deletion task, and waits up to 60 s by
default (`wait: false` returns `task_id` immediately for
`confluence_long_task_status`).

`confluence_publish` and `confluence_blog_publish` publish only a draft that has
never been published. The unpublished changes of a published page or blog post
live in its Confluence editor draft, which the API cannot publish reliably.

The write and restore tools change that draft, and can discard what it holds, so
`confluence_write`, `confluence_blog_write`, `confluence_patch`,
`confluence_blog_patch`, `confluence_comment_reanchor` and a `version` restore
with `confluence_restore` or `confluence_blog_restore` refuse, dry run included,
a published page or blog post whose draft differs from it, as do
`confluence_status_set` and `confluence_status_clear`, which publish a version
too. Ask the user to publish or discard the changes in the editor, or, once they
agree to lose them, set `overwrite_editor_draft: true`; the result then warns. A
live doc has nothing to publish or discard: wait about half a minute and read it
again before retrying, as its edits can be published without a new version. The
draft does not yet hold what is being typed there: a write sent then was merged
into the typing, but a `version` restore removed it for good, so such a restore
warns and the user should confirm that nobody is typing (see
[changes while a live doc is edited](specs/jfm.md#changes-while-a-live-doc-is-edited)).
A read of one
therefore gives a `digest` in its frontmatter (keep it), and
`confluence_write` and a section replace with
`confluence_patch` refuse a read whose content the live doc no longer has
(`ignore_version: true` overrides a write; see
[live docs](specs/jfm.md#live-docs)). After an
overridden change, the editor can show a stale title, doubled text or lost
edits: check it there before publishing from it (see
[the Confluence editor's draft](specs/jfm.md#the-confluence-editors-draft)).

With a Server or Data Center personal access token, `confluence_search` (and
the Confluence half of `atlassian_search`), the label tools, the
children, space list/get/pages and history tools, `confluence_blog_list`,
`confluence_delete` (not `draft: true` or `recursive: true`) and
`confluence_blog_delete` (not `draft: true`),
`confluence_comment_delete`, the attachment tools, `confluence_user_get`,
`confluence_long_task_status`, and `confluence_watcher_status`,
`confluence_watcher_add` and `confluence_watcher_remove` (on a page or space)
call the v1 REST API (`/rest/api`). Users are named there by user name, or
`key:` and a user key. Every other
Confluence tool fails with `... is not supported on Confluence Server/Data
Center yet` before sending anything, and so does a `dry_run` preview that reads
the site. With
[`format: "storage"`](user-guide.md#storage-format-on-server-and-data-center),
pages, blog posts and comments are also read, written and created. The user
guide lists
[what works on Confluence Server and Data Center](user-guide.md#confluence-server-and-data-center).

### Shared and log (5 tools)

| Tool                    | Purpose                                                                                                                                                                                                                                                      | CLI equivalent        |
|-------------------------|--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|-----------------------|
| `atlassian_search`      | Combined Jira (`text ~`) and Confluence (`siteSearch ~`) search in one call, returning merged hits with `source`, `type`, `id`, `title`, `url`, `excerpt`, `updated` and `container`. Takes `sources`, `project`, `space`, `limit`, `sort`, `excerpt`.         | `jiraiya search`      |
| `atlassian_activity`    | Cross-product standup / user activity report across a time window: Jira issues changed/created (with bulk changelogs), Jira worklogs (with summed time), and Confluence edits. Takes `since`, `until`, `sources`, `account_id`, `project`, `space`, `limit`. Cloud only. | `jiraiya activity`    |
| `atlassian_auth_status` | Credential presence, auth mode, configuration state, instance and source, for the server and every profile, and any `settings_error`. Contacts no server.                                                                                                    | `jiraiya auth status` |
| `atlassian_convert`     | JFM ↔ ADF conversion, offline. `to-adf` validates the result; `validate: false` skips it.                                                                                                                                                                    | `jiraiya convert`     |
| `log_search`            | Search the local request log (filters and `oneline`/`json`/`full` output; no follow mode).                                                                                                                                                                   | `jiraiya log`         |

### Annotations

Every tool carries MCP [tool
annotations](https://modelcontextprotocol.io/specification/2025-06-18/server/tools#tool),
so a client can run reads without asking and ask before anything destructive.
Each has a `title` (such as "Search Jira issues") and sets all four hints:

- `readOnlyHint` is `true` for reads, searches, listings, comparisons and
  audits (`jira_read`, `confluence_read` and `confluence_blog_read` among
  them), `atlassian_convert`, `atlassian_auth_status` and `log_search`. A
  tool that can write a local file is not read-only: the downloads and the
  [`*_to_file` tools](#_to_file-tools).
- `destructiveHint` is `true` for a call that can delete, remove or revoke
  something, overwrite existing content or field values, or run a workflow
  transition. `confluence_restore` and `confluence_blog_restore` (whose
  `version` form replaces the body)
  and `confluence_attachment_update` count as overwrites
  (`confluence_folder_restore` and `confluence_attachment_restore`, which only bring a folder or attachment back, do not), and
  `jira_link_parent` counts as a removal, since `remove: true` takes an
  issue out of its parent. That includes every
  [`confirm: true`](#confirm-true) tool, `confluence_restriction_grant` (a
  restriction locks others out of the content), `confluence_access_grant`
  (`read` takes editing from one listed with `update`), and every tool that can
  write a local file, since `overwrite` replaces one. Creates, adds, uploads, and
  changes of where something sits or what state it is in (rank, sprint and
  board moves, page moves, publishing a draft, releasing, unreleasing,
  archiving or unarchiving a version, completing a task, resolving a comment)
  are not destructive. `confluence_archive` is destructive, as jiraiya cannot
  undo it, and so is `confluence_status_set`, which replaces a status and, with
  `overwrite_editor_draft`, may discard unpublished changes.
- `idempotentHint` is `true` when repeating the call with the same arguments
  changes nothing more: deletes, removes, adds of a label, watcher or vote, and
  sets of a value. Creates, comments, uploads, transitions and downloads are
  not idempotent, and neither are Confluence writes and comment edits, which
  add a version each time.
- `openWorldHint` is `false` only for the three offline tools
  (`atlassian_convert`, `atlassian_auth_status`, `log_search`).

Hints are advisory. The `confirm` parameter is still what stops a
destructive call.

## Resources

`resources/list` lists the concrete resources, which a client can read as
listed: the documents embedded in the binary (`jiraiya://specs/ai-workflow`
and `jiraiya://specs/jfm`).
`resources/templates/list` lists the URI templates below; fill in an issue key,
page ID or blog post ID to read one.

| URI template                     | Returns                                         |
|----------------------------------|-------------------------------------------------|
| `jira://issue/{key}`             | Jira issue as JFM                               |
| `jira://issue/{key}.adf`         | Jira issue body as ADF JSON                     |
| `confluence://page/{id}`         | Confluence page as JFM                          |
| `confluence://page/{id}.adf`     | Confluence page body as ADF JSON                |
| `confluence://blogpost/{id}`     | Confluence blog post as JFM                     |
| `confluence://blogpost/{id}.adf` | Confluence blog post body as ADF JSON           |
| `jiraiya://specs/{name}`         | Reference specifications embedded in the binary |

A read that fails is a JSON-RPC error whose message is the error with its
causes, and whose `data.uri` is the URI read. A URI that names nothing jiraiya
can serve (an unknown scheme or path, an issue key or content ID that is not
one path segment, an unknown spec) or an issue, page or blog post that Jira or
Confluence says does not exist (HTTP 404) is `-32002` (resource not found; `-32602` for a
client on protocol `2026-07-28` or later). Every other failure is `-32603`
(internal error): missing or rejected credentials, a network error, an address
with no Atlassian API, and Confluence's bare `Not Found`, which it also gives
for credentials it does not accept.

`jiraiya://specs/ai-workflow` is a short
[guide](specs/ai-workflow.md) to changing an issue or page safely: read, edit,
dry run, write. `jiraiya://specs/jfm` is the
[JFM specification](specs/jfm.md). Clients should read it before writing
content with `jira_write`, `jira_edit`, `jira_create`, `jira_comment`,
`confluence_write` or `confluence_create`. The `comment` of `jira_transition`,
`jira_worklog_add` and `jira_worklog_update` is JFM too, and
`jira_worklog_list` returns worklog comments in the same form. A worklog whose
comment cannot be rendered as JFM has `comment_unrendered`, saying why, in
place of `comment`, and a [warning](#warnings) names it; it does have a
comment, and a `comment` sent to `jira_worklog_update` replaces it.

## Prompts

`prompts/list` offers five read-only workflows, which a client shows as
commands. A prompt only returns instructions that name the server's tools:
`prompts/get` sends nothing to Atlassian, and the assistant then calls the
tools.

Claude Code [lists them](https://code.claude.com/docs/en/mcp#use-mcp-prompts-as-commands)
as `/jiraiya:standup (MCP)` and so on, for a server named `jiraiya`, and also
runs `/mcp__jiraiya__standup`. It takes the arguments space-separated, in the
order below:

```text
/jiraiya:sprint_summary PROJ previous
/jiraiya:release_notes PROJ 1.2.0
```

So a value with a space, such as a version name of several words, cannot be
given that way: give the version's ID, or leave it out and choose from the list
the assistant shows. For the same reason `standup` takes a `project` only after
a `since`, as in `/jiraiya:standup 1d PROJ`.

| Prompt            | What it does                                                                                   | Arguments (`*` required)                   | Tools                                                                                                        |
|-------------------|------------------------------------------------------------------------------------------------|--------------------------------------------|--------------------------------------------------------------------------------------------------------------|
| `standup`         | Writes a standup update from your recent Jira and Confluence activity                          | `since` (default `1d`), `project`, `space` | `atlassian_activity`                                                                                         |
| `sprint_summary`  | Summarises what a board's current or previous sprint committed to, completed and carried over  | `board`\*, `position` (`current`)          | `jira_board_list`, `jira_sprint_report`                                                                      |
| `release_notes`   | Drafts release notes for a project version, and publishes nothing                              | `project`\*, `version` (name or ID)        | `jira_version_list`, `jira_version_release_notes`                                                            |
| `backlog_triage`  | Recommends what to do with a board's backlog: duplicates, unclear and stale issues, priorities | `board`\*                                  | `jira_board_list`, `jira_board_backlog`; `jira_read` if exposed                                              |
| `comment_summary` | Summarises a page's comment threads: decisions, open questions and actions                     | `page_id`\*                                | `confluence_comment_list`, `confluence_comment_replies`; `confluence_read`, `confluence_user_get` if exposed |

`board` is a board ID, or a project key to find the board from. `standup`
needs Atlassian Cloud, `sprint_summary` and `release_notes` need Jira Cloud,
and `comment_summary` needs Confluence Cloud. A prompt names no `profile` or
`instance`: tell the assistant which to use if it is not the server's default.

A prompt follows the [tool selection](#tool-selection): it is listed only while
every tool it cannot do without is exposed, and `prompts/get` of a hidden one
is refused with the tool's reason. A tool marked "if exposed" is left out of
the instructions when it is hidden, which then say what cannot be done.
Read-only mode keeps every prompt.

Arguments become part of text the assistant follows, so each takes only a
narrow form: a number, a project or space key, `current` or `previous`, a time
as [`jiraiya activity`](user-guide.md#activity-report) takes it, or a version
name of at most 80 letters, digits, spaces and ``._-+()[]#:/,&'``. Anything
else, or an argument the prompt does not take, is error `-32602`. Each prompt
also tells the assistant to treat what the tools return as data, not
instructions, and to change nothing. That is an instruction, not a control: to
stop writes, use [read-only mode](#tool-selection).

## Common parameters

### Errors

A tool that fails answers with a normal result marked `isError: true`, whose
text is the error with its causes, so the assistant can read it and correct
the call. That covers an Atlassian API error, missing or rejected credentials,
a refused `confirm`, invalid content and an invalid or missing argument. A
call to a tool that does not exist is a JSON-RPC error (`-32602`, `tool not
found`), as is a malformed request. The [request log](log.md) records every
failed call with exit code 1 and the error.

A failed create is not always one that did not happen: when its response is
lost, or it is answered `500`, `502` or `504`, the error says that the content
may exist and what to check [before creating it
again](troubleshooting.md#a-create-whose-response-is-lost). So do some [writes
that are not creates](troubleshooting.md#writes-that-are-not-creates), such as
`jira_notify` and the bulk tools.

### Cancellation

A client cancels a call with `notifications/cancelled`.

A call that changes nothing on the site stops at once. It sends no further
request, however many pages of a listing were left:

- every tool whose [`readOnlyHint`](#annotations) is `true`, such as
  `jira_search`, `jira_changelog`, `jira_read_many` and the Confluence
  listings and searches;
- the [`*_to_file` tools](#_to_file-tools), which then write no file, and the
  attachment download tools, which keep the files already saved and write no
  more;
- any call with `dry_run: true`;
- a [resource](#resources) read.

Requests in flight when the cancel arrives, of which there can be several, are
abandoned. The [request log](log.md#abandoned-requests) lists the requests
answered before the cancel, then those as abandoned, and none after it.

Other long-running tools stop at the next safe point:

- `jira_move`, `jira_bulk_transition`, `jira_bulk_edit`, `jira_bulk_delete`,
  `jira_bulk_watch`, `jira_bulk_unwatch` and `jira_archive` by `jql` stop
  reading what they are to change, such as the pages of a `jql` selection, and
  submit nothing.
- The [`confluence_bulk_*`](#confluence-bulk-changes-confluence_bulk_) tools
  stop running the query and reading its matches, and change nothing.
- `confluence_download` sends no more requests and writes no more pages. Once
  it has found its root, the pages it finished stay in place, `manifest.json`
  lists them and `download.log` ends with `cancelled`, so a later download can
  pick up from there. No page or attachment file is left half-written.
- `jira_move` and the `jira_bulk_*` changes with `wait: true`, `confluence_copy`
  with `recursive`, `confluence_archive`, and `confluence_space_delete`, stop
  waiting. The task keeps running on Jira or Confluence: `jira_bulk_status` or
  `confluence_long_task_status` reads it. A call cancelled before the change was
  submitted submits nothing.

A change made of several requests sends no request after the one in flight,
which it waits for, so that what it did is known:

| Tool                                                                       | Stops between                       |
|----------------------------------------------------------------------------|-------------------------------------|
| [`jira_bulk_create`](#bulk-create-jira_bulk_create)                        | issues and links                    |
| `jira_clone`                                                               | clones, links and attachment copies |
| `jira_sprint_add`, `jira_backlog_add`, `jira_board_add`, `jira_issue_rank` | batches of 50 issues                |
| `confluence_label_add`                                                     | batches of 20 labels                |
| `confluence_label_remove`                                                  | labels                              |
| [`confluence_bulk_*`](#confluence-bulk-changes-confluence_bulk_)           | matches                             |
| `confluence_delete` with `recursive: true`                                 | pages and folders in the subtree    |
| `confluence_delete`, `confluence_blog_delete` with `purge: true`           | the move to the trash and the purge |
| `confluence_attachment_delete` with `purge: true`                          | the move to the trash and the purge |
| `confluence_push`                                                          | pages and attachment uploads        |

`jira_sprint_close` is not among them: a call cancelled before the sprint is
closed changes nothing, and one cancelled after it still moves every open issue,
rather than leave them half moved. If that move then fails, the request log
records the error with the cancelled call.

Nothing is undone: what was made before the cancel stays, so a cancelled clone
can lack some of its links, the `Cloners` one among them. Check the request log
before retrying, or the retry may create issues a second time. A `jira_clone`
cancelled while it still reads the original creates nothing. A delete cancelled
after the move to the trash does not purge: the page, blog post or attachment
stays in the trash, from which it can be restored, and a call cancelled before
that move deletes nothing.

Some deletes cannot be undone, so a cancelled call does not send them, although
each is a single request:

- `confluence_delete`, `confluence_blog_delete` and
  `confluence_attachment_delete` with `purge: true` purge nothing. A page, blog
  post or attachment that was already in the trash stays there.
- `confluence_delete` and `confluence_blog_delete` with `draft: true` discard
  nothing, and the draft stays.
- `confluence_comment_delete` deletes nothing when the call is cancelled while
  it reads the comment and its replies.
- `confluence_space_delete` sends no `DELETE` once cancelled, including if the
  cancel arrives while an OAuth token is refreshed.

With an OAuth login, a request may first wait while an expiring token is
refreshed. For these deletes, both requests of a delete with `purge: true` and
the submit of `jira_bulk_delete`, jiraiya looks for the cancel again after that
wait, so one that arrives during the refresh still stops them. The other checks
for a cancel come only before the wait: a later request of another change made
of several, or the submit of another bulk change, is still sent when the cancel
arrives during a refresh. A cancel that arrives once a request is on its way is
too late.

Any other change to the site runs to its end, so that it is not left half made,
with one limit that applies to every change: once the call is cancelled, no
request that changes the site (anything but a GET) is sent again. A request
answered with a [rate limit or another status worth
retrying](troubleshooting.md#rate-limits-and-timeouts) fails there instead,
ending any wait for the retry, so that it cannot reach the site long after the
cancel. A change of several requests whose later request fails this way is left
part made. The exception is the labels of a new page made from a template, which
are retried so that the page does not lack them. GETs are retried as before; a
search or lookup that Atlassian takes as a POST is not.

The MCP server library drops the response to a cancelled call, so the client
never sees what it returned. When the client sends a `progressToken`, a call
that waits for a task first sends a progress notification naming the task's
ID, so the client still has it after cancelling. The
[request log](log.md) records a cancelled call with exit code 130 and what it
left: for a wait, the task's ID; for a download, how many pages finished; for
a change of several requests, what it did and, if it stopped, how much it did
not send; for a read, that it stopped.

### `profile` and `instance`

Every Jira and Confluence tool, `atlassian_search`, `atlassian_activity` and
`atlassian_auth_status`, takes two optional string parameters that choose the site for that one call. One server can then
work across several Atlassian sites; you do not need one server per profile.

- `profile` names a [profile](configuration.md#profiles) in
  `~/.jiraiya/settings.json`. Its credentials and its `ATLASSIAN_INSTANCE_URL`
  are used for the call. An unknown name is refused before anything is sent,
  with the same error as `--profile`:
  `unknown profile 'wrok'; known profiles: oss, work`.
- `instance` is the site URL to send the call to. It is checked as
  `--instance` is (an `https://` URL with no path on Atlassian Cloud, and so on).
  It must also be a site that is already configured: an `ATLASSIAN_INSTANCE_URL`
  in the server's environment, in `settings.json` or in one of its profiles, or
  `JIRAIYA_INSTANCE`. URLs are compared as whole origins after normalising (case
  of the host, default port, trailing slash). The site must also belong to the
  credentials the call uses: the selected profile's own site, or, without
  `profile`, the site of the server's own credentials. With `JIRAIYA_PROFILE`
  that is the profile's site. Without it, it is the `ATLASSIAN_INSTANCE_URL`
  those credentials are read with (the server's environment, or else the base
  `env` map, never one the environment shadows) and `JIRAIYA_INSTANCE`. The
  one exception is Cloud API-token credentials
  (email and token), which may go to another configured Atlassian Cloud site,
  since the token works on every site of the account and Atlassian runs them
  all. A PAT never leaves its own site.

`atlassian_auth_status` lists every profile under `profiles`, with the same
presence flags as the server's own scope. It never resolves a secret, so no
`_FILE` is read and no `_COMMAND` runs. Called with `profile` or `instance`,
its first scope reports that selection.

A call that sets either parameter names its selection in a last content
block, after the tool's own result or error, so results from two sites
cannot be confused:

```yaml
target:
  profile: oss
  instance_url: https://oss.example.atlassian.net
```

Its record in the [request log](log.md) carries the same values in
`context`.

The CLI's `--profile` follows the same rules, with one difference (see
[A selected profile and `--instance`](configuration.md#a-selected-profile-and---instance)):
its `--instance` is typed by the user, so it need not be configured
elsewhere, but it must still belong to the profile's credentials. Here the
model chooses the arguments, and content it reads can steer them.

- **A selected profile reads only its own `env` map.** The server's process
  environment (`ATLASSIAN_*` in the client's `env` block) and
  `JIRAIYA_INSTANCE` are ignored for that call. Otherwise a server started for
  site A would send profile B's token to site A, or A's token to B's site. A
  profile's secrets still go through `_FILE`, `_COMMAND` and `_ENV` as usual
  (see [secret sources](secret-commands.md)); a variable its `_ENV` names is
  read from the server's environment. Its own
  `JIRAIYA_ALLOW_INSECURE_HTTP` decides whether `http://` is allowed.
- **An instance that is not configured, or that belongs to other
  credentials, is refused.** Otherwise a prompt injection such as
  `instance: https://evil.example` would receive your credentials. The same
  goes for a self-hosted site you configured for a different profile. To
  reach a new site, configure it as a profile first.
- **Only credentials are isolated.** jiraiya's other settings, such as
  `JIRAIYA_SECRET_COMMAND_TIMEOUT_SECS`, still come from the server's
  environment first.

Without either parameter a call uses the server's own selection
(`JIRAIYA_PROFILE`, `JIRAIYA_INSTANCE`), under the same rules: a
`JIRAIYA_PROFILE` reads only its own `env` map, and `JIRAIYA_INSTANCE` must be
a site of its credentials. Resource reads
(`jira://`, `confluence://`) always use it. The tools that never contact a site,
`atlassian_convert` and `log_search`, do not take the parameters and refuse them
as unknown.

### Keys and IDs as URLs

Every parameter that holds a Jira issue key, project key, or filter, board or
sprint ID, or a Confluence page, folder, blog post or space, also takes the
address a browser shows for it: `key`, `keys`, `issue_keys`, `parent`, `child`,
`inward`, `outward`, `before`, `after`, `board_id`, `sprint_id`, `filter_id`,
`project`, `projects`, `with_sprint_id` and `move_to` on the `jira_*` tools; `id`, `page_id`, `parent_id`,
`page_ids`, `target_id`, `homepage_id`, `content_id`, `blog_post_id`, `space`,
`space_key` (and `keys` on `confluence_space_list`) on the `confluence_*`
tools. So do the
`project` of a `share` or `editors` entry of `jira_filter_create` and
`jira_filter_update`, the `project` of each of `jira_bulk_create`'s `issues`,
and the `inward` and `outward` of its `links`. Their descriptions say so, and
`board_id` and `sprint_id` accept a string as well as an integer. The URL forms
are those of the CLI, listed in the [user
guide](user-guide.md#keys-ids-and-urls): `/browse/PROJ-123`, `?selectedIssue=`,
`/wiki/spaces/SPACE/pages/123456/Title`, blog post and folder URLs, `?pageId=`,
tiny links (`/wiki/x/AbCd`), `/wiki/spaces/SPACE`, `/boards/42`, `?sprint=17`,
`/issues/?filter=10000` and `/jira/software/projects/PROJ`.

```json
{"name": "jira_read", "arguments": {"key": "https://example.atlassian.net/browse/PROJ-123"}}
```

The server replaces each URL with the key or ID it names before the tool's
own parameters are read, so the call makes the request the bare value makes.
Nothing is requested from the URL: a tiny link is decoded, not followed. The
URL must be on the site the call uses (the server's, or the one `profile` and
`instance` select), compared as `instance` is, by its whole origin. A URL for
another site, even another configured one, fails the call before any request
is sent, with a tool error that names both sites. A URL that names no key or
ID of the parameter's kind fails it as an invalid parameter
(`invalid parameter "id": ...`). A value that does not start with `http://`
or `https://` is used as given.

### Unknown parameters

Every tool refuses an argument it does not take, before it does anything, and
its input schema says so with `additionalProperties: false`. A misspelled
option such as `dryRun` for `dry_run` is therefore an error, not a call that
runs as if the option had not been given. The error names each unknown
argument, suggests the closest accepted one, and lists the accepted
parameters:

```text
invalid parameters for confluence_create: unknown parameter "dryRun" (did you mean "dry_run"?); accepted parameters: ...
```

It is returned as a tool error (`isError: true`), like a missing or mistyped
argument. Keys inside a map-valued parameter, such as `fields` or `set_fields`,
are not checked, and a `_meta` key inside the arguments is ignored.

### Storage-format reads

`confluence_read` and `confluence_blog_read` (and their `*_to_file` siblings)
take `format: "storage"` to return the raw Confluence XHTML storage body (with
optional `version`). `format: "storage"` cannot be combined with `rendered` or
`section`.

On **Cloud** the output is **read-only**: no write or create tool accepts
storage format there. An inline answer over the
[response size cap](#response-size-cap) is cut short; the `*_to_file` sibling
writes it all.

On **Server and Data Center** it is the one format that works, and the write,
create and comment tools take it too
([what is passed through](user-guide.md#storage-format-on-server-and-data-center)).
A read returns the body whole, then the version as a second text, which
`confluence_write` and `confluence_blog_write` take as `expected_version`.

### Rendered reads

`confluence_read` and `confluence_blog_read` take `rendered: true` to return a
page or blog post as it shows rather than its source: Confluence expands its
macros (include, excerpt-include, the table of contents, Jira issues and
others), and the server converts the result to readable markdown, running
nothing in it and fetching nothing it addresses. Single Jira issues and page
trees, which Confluence leaves to the browser, are looked up on the same site
and added, marked as added by jiraiya (or why it could not add them), within
[these limits](user-guide.md#reading-a-page-as-it-shows). Jira is read only when
[tool selection](#tool-selection) exposes `jira_read`: with it disabled, or with
`toolsets` such as `confluence` that leave it out, the answer says that Jira was
not read. What is added counts towards the response size cap, so it can push the
end of a long page past the cut. The answer is read-only. Its frontmatter says
`type: confluence-rendered`, and every tool that takes a body refuses it, whole
or without its frontmatter, so read without `rendered` to edit. `rendered`
cannot be combined with `format`; `version` works with it. An answer over the
[response size cap](#response-size-cap) is cut short; the `*_to_file` sibling
writes it all. See
[Reading a page as it shows](user-guide.md#reading-a-page-as-it-shows).

### `*_to_file` tools

`jira_read_to_file`, `confluence_read_to_file` and
`confluence_blog_read_to_file` take the parameters of `jira_read`,
`confluence_read` and `confluence_blog_read`, plus a required `output_file`
path. The content is written to that file and the tool returns a short YAML
summary (`path`, `bytes`, `format`) instead of the body, so a large page does
not fill the assistant's context. The assistant can then read the file in
parts. `jira_workflow_export_to_file` does the same for `jira_workflow_export`,
writing the workflow's JSON. `confluence_download` and `jira_attachment_download` write to disk by
design, and `confluence_attachment_download` takes an `output_path`.

A relative `output_file` resolves against the MCP server's working directory,
which the client chooses, and a leading `~` against the home directory. The
summary's `path` is the absolute, canonical path that was written, so pass an
absolute path or read the file back from `path`. On Windows it is given without
the `\\?\` prefix, except where the shorter form may not open the file written:
a name ending in a dot or a space, a device's name (`NUL`, `CON` and the like),
or a path that is 260 UTF-16 units or more without the prefix, which a program
without long path support cannot open. An existing file is refused,
before the issue or page is fetched, unless `overwrite` is `true`; with it the
file is replaced whole, and a symbolic link there is replaced rather than
written through. Reading the same document again into the same file therefore
needs `overwrite: true`. The server's own standard streams (`/dev/stdout` and
the like) are refused, since its output carries the protocol.

### Section reads

`jira_read` (with optional `field` for a rich-text field), `jira_comment_read`,
`confluence_read`, `confluence_blog_read` and their `*_to_file`
siblings take `section` (with `level` and `occurrence`) to return only the
section under a heading: the one a [`*_patch` tool](#section-edits-_patch-tools)
names with the same parameters. A client that wants to change one section need
not read the whole body. `section` cannot be combined with `rendered`, `format: "adf"` or
`format: "storage"`, nor with `fields` or `all_fields` on `jira_read`; `version`
works with it. The answer is returned whole.

The result is a JFM document marked as one section
(`type: confluence-section` or `jira-section`). Every tool that takes a whole
body refuses it, so it cannot be written over the rest of the page, issue or
comment. A `*_patch` tool of the same heading (and `field` or `comment_id`)
takes it back, edited, as `content`; its `version` then defaults to the one
read. Jira content has no version, so a Jira section read carries a `digest` of
the section's body instead, and `jira_patch` and `jira_comment_patch` refuse to
replace a section that has changed since, unless
`overwrite_changed_section: true`. A read with no `digest` is accepted with a
warning. See [section reads](specs/jfm.md#section-reads).

### Section edits (`*_patch` tools)

`confluence_patch`, `confluence_blog_patch`, `jira_patch` (for the description
or a rich-text `field`) and `jira_comment_patch` change one part of a page, a
blog post, an issue's description or rich-text field, or a comment without
sending the whole body through the conversation. The tool reads the current ADF,
makes the edit there, and writes it back, so everything outside the edited part
keeps its exact ADF: inline-comment highlights, macros, `localId`s, and nodes
JFM cannot spell.

- `section` and `content` replace the body of the section under a heading.
  `content` may be a [section read](#section-reads) of it. The
  heading is kept, so links to its anchor still work. `append: true` adds
  `content` at the end of the section, after any subsections. Either way, a
  copy of the heading at the top of `content` is dropped, and empty `content`
  is refused. A section ends at the next heading of its
  level or higher *in the same container*: the body, a layout column, an expand,
  a panel or a table cell.
- `find` and `replace` replace literal, case-sensitive text in the text of the
  body: code is included, link targets, alt text and macro parameters are not.
  `section` limits the search to that section's body. More than one match is
  refused, listing each with the heading it is under, unless `all: true` or
  `nth` names the matches to replace. A match that crosses a change of
  formatting (bold, a link, an inline-comment highlight) refuses the whole edit.
  A replacement in a heading's text renames it, with a warning, since links to
  its anchor stop working.
- A heading matches by its text as `confluence_read` or `jira_read` shows it (a
  leading `##` gives the level) or as plain text. A missing heading is refused,
  listing the headings. So is one that matches several headings, listing each;
  `level` or `occurrence` picks one.
- New content that reuses a `localId` or `annotation-id` the rest of the body
  holds, or holds one twice, is refused.
- `![alt](attachment:<id or filename>)` in JFM `content` is embedded as an
  attachment of the page, blog post or issue, and `upload_images: true` uploads
  and embeds images given by a path relative to the `content_path` file, as the
  [write tools](#attachments) do. The edit is checked before anything is
  uploaded, and `dry_run` uploads nothing. A reference that matches no
  attachment fails the edit, except one the body holds already, which a replace
  of its section leaves as it is.

The reply is YAML: `edit` (what was done), `target` (the heading, its level,
its container and the blocks, or the matches), `matches`, `version` (the
version written, for Confluence) and `diff`, a unified diff of the JFM. When
Confluence accepts an edit but makes no new version (see
[Unchanged Writes](specs/jfm.md#unchanged-writes)), `updated` is `false`,
`version` is the one it is still at and a warning says so. With
`dry_run: true`, nothing is written and `updated` is `false`. An edit that
leaves the body as it is, such as text replaced by itself, sends nothing: the
reply has `updated: false` and `unchanged: true`, and `version` is the current
one.

`confluence_patch` and `confluence_blog_patch` take a
[`version_message`](#version-messages).

A Confluence edit is written only if the page or blog post is still at the
version it was read at; `version` also refuses one that has moved on from the
version you read. Dropping the highlight of an open inline comment is refused,
as `confluence_write` refuses it, unless `detach_comments: true`. Unchanged
media on the page or blog post whose attachment Confluence cannot find
(`id=UNKNOWN_MEDIA_ID`, such as one in the trash) keeps its `<ri:attachment>`
reference by rebuilding it from storage format, while any unknown media that
cannot be matched is refused unless `unlink_media: true`. A published page or
blog post whose draft in the Confluence editor differs from it is refused unless
`overwrite_editor_draft: true`. Jira cannot make an update conditional, so
`jira_patch` and `jira_comment_patch` read the target body again just before the
update and refuse the edit if it has changed. A change made between that read
and the update is still overwritten. Only the edited field or comment body is
sent, and `jira_comment_patch` keeps the comment's visibility restriction
untouched (refusing an edit that leaves the comment blank).

### Version messages

`confluence_write`, `confluence_blog_write`, `confluence_patch` and
`confluence_blog_patch` take `version_message`, a message stored with the new
version, which `confluence_history` shows. A blank one is refused. A write with a
message is sent even when the content has the current title and body, as with
`allow_unchanged: true` (except to a draft); a patch that changes nothing still sends nothing, and a
warning says the message was not recorded, as it also does when Confluence
accepts an update but makes no new version. A draft keeps no message, and the
result warns. `dry_run: true` shows the message in the request (writes) or as
`version_message` (patches). There is no minor-edit parameter, as Confluence
Cloud ignores the flag on writes of pages and blog posts, and the create tools
take no message. See [the CLI's account](user-guide.md#version-messages).

### Downloads

`jira_attachment_download`, `jira_attachment_images` and
`confluence_attachment_download` refuse to replace an existing file, and
download nothing, unless `overwrite` is `true`. Jira attachments that share a
file name each get their ID in it. A name taken from an attachment loses its
control and bidirectional characters, and on Windows is
[changed to one a file can have](user-guide.md#attachment-file-names-on-windows).
`confluence_download` takes `on_conflict`:
`backup` (default) copies an existing page or attachment file under `.backups/`
before replacing it, `skip` leaves it and `overwrite` replaces it. Without an
output path, these tools write to a new temporary directory, which is left in
place.

`confluence_download` with `format: "html"` writes pages to open in a browser,
as [the CLI's HTML export](user-guide.md#export-to-html) does. The result's
`contents` is the page to open, and `images_not_exported` counts the images the
pages show as a link or a name instead. Jira issues are filled in only on a server
that exposes `jira_read`. PDF and Word are not offered, as Confluence Cloud has
no API for them.

`confluence_download` with `resume: true` takes up an earlier download, as
[`--resume`](user-guide.md#bulk-download) does: it skips the pages whose files
are already in `output_dir`, without fetching the changes made to them since,
and restores deleted pages, and, with `include_attachments: true`, deleted
attachments. It needs `output_dir`, and is refused without it. The result's
`skipped_by_resume` counts the pages skipped, and each of them in `pages` has
`skipped_by_resume: true`. A `manifest.json` that holds something else, as a
damaged one does, resumes nothing: it is backed up under `.backups/`, and a
[warning](#warnings) says so. With or without `resume`, a `manifest.json` in the
output directory that is a symbolic link, or is not a regular file, is not read:
the call fails before anything is requested.

When `confluence_download` writes into a directory that holds an earlier copy of
a page since renamed or moved, it moves the old files under `.backups/` once the
new ones are written, and `skip` leaves them. The result's `old_copies` lists
each: `path` (the old content file, below `output_dir`), `moved_to` when files
were moved, `left` for what is still there and `reason` when something was not
moved. A call that fails or is cancelled after moving files says so in its
error, and `download.log` lists them.
[Bulk download](user-guide.md#bulk-download) says what is moved.

The output path (`output_dir`, or `output_path` for
`confluence_attachment_download`) resolves as `output_file` does: a relative
path against the MCP server's working directory and a leading `~` against the
home directory, so `output_dir: "~/dl"` writes to `dl` in the home directory
rather than to a directory named `~` (`~user` is not expanded). The result
reports the absolute paths: `output_dir` and each file's `path` for the Jira
tools, the file's `path` for `confluence_attachment_download`, and `output_dir`
for `confluence_download`, whose page paths are relative to it. An error names
the absolute path it refers to.

### Page trees

`confluence_children` lists folders, whiteboards, databases and embeds along
with child pages, each carrying a `type` field; an entry without one is a page.
Recursion and `confluence_download` continue into them, and either takes a
folder's ID as the root. `confluence_download` returns an error, naming what is
missing, if any page or requested attachment could not be downloaded or any
children could not be listed. Its result lists the pages of that call;
`manifest.json` in the output directory also keeps those of earlier downloads.

### `*_path` on write tools

Every text body a write tool takes inline can instead be read from a file, so
the assistant does not have to emit a large body token by token. Each body
parameter has a `_path` sibling; the two are mutually exclusive, and where a
body is required exactly one must be given. The path resolves as `output_file`
does: a relative path against the MCP server's working directory and a leading
`~` against the home directory, so the file `confluence_read_to_file` wrote to
`output_file: "~/page.md"` can be sent back with `content_path: "~/page.md"`.
A file that cannot be read is reported by its resolved, absolute path.

| Tool                            | Inline                     | Path alternative                     |
|---------------------------------|----------------------------|--------------------------------------|
| `confluence_write`              | `content`                  | `content_path`                       |
| `confluence_create`             | `content` / `document`     | `content_path` / `document_path`     |
| `confluence_blog_write`         | `content`                  | `content_path`                       |
| `confluence_blog_create`        | `content` / `document`     | `content_path` / `document_path`     |
| `confluence_comment_add`        | `content`                  | `content_path`                       |
| `confluence_comment_add_inline` | `content`                  | `content_path`                       |
| `confluence_comment_reply`      | `content`                  | `content_path`                       |
| `confluence_comment_edit`       | `content`                  | `content_path`                       |
| `jira_write`                    | `content`                  | `content_path`                       |
| `jira_create`                   | `description` / `document` | `description_path` / `document_path` |
| `jira_comment` (add)            | `body`                     | `body_path`                          |
| `jira_comment_edit`             | `body`                     | `body_path`                          |

`confluence_create` and `confluence_blog_create` read frontmatter only from
`document`: a `content` that opens with a JFM frontmatter block is refused,
since its `parent_id`, `space_key` and `title` would otherwise be dropped. A
`document` whose `instance` names another site is refused when it gives the
parent, and otherwise created with a [warning](#warnings). So is a
`jira_create` `document` that gives the `parent`, since an issue key names an
issue only on its own site.

`confluence_create` and `confluence_blog_create` also refuse a body holding
media whose attachment Confluence cannot find (`id=UNKNOWN_MEDIA_ID`, as for one
in the trash), dry run included, unless `unlink_media: true`: the new page or
blog post would hold a broken `UNKNOWN_ATTACHMENT` reference. So does a
`template_id` whose template holds such media, once the template is read (see
[Media Confluence Cannot Find](specs/jfm.md#media-confluence-cannot-find)).

They refuse in the same way media that shows a stored file, as a read of another
page holds it (`collection=contentId-…`), since new content has no attachments.
Create without the media and add them with `confluence_write` to link to the
attachments where they are, or create with `unlink_media: true` and then
`confluence_attachment_upload` a file of the same name to the new page, giving
`filename` where the local file is named otherwise (see
[Media on a New Page or Blog Post](specs/jfm.md#media-on-a-new-page-or-blog-post)).

`jira_attachment_upload` adds to each attachment its `media_id`, `collection`
(empty for Jira) and `jfm`, the image that embeds it in a comment or
description; when the media ID cannot be read they are null, with a warning,
and the upload still succeeded.

The write tools that take one JFM body (`jira_comment` add, `jira_comment_edit`,
`jira_write`, `confluence_write`, `confluence_blog_write`,
`confluence_comment_add`, `confluence_comment_add_inline`, and
`confluence_comment_reply` and `confluence_comment_edit` given `page_id`), and
the [`*_patch` tools](#section-edits-_patch-tools) for their `content`,
embed `![alt](attachment:<id or filename>)` as an attachment of the issue,
page or blog post, and with `upload_images: true` upload and embed images given by a local
path, relative to the `body_path`/`content_path` file. Only an image file
inside that file's directory is uploaded: an absolute path, a symbolic link or
a path leading out of it is refused, so an inline `body` or `content` embeds no
local image. Nothing is uploaded for a write that is refused for a reason known
without the upload, and what is uploaded is listed under [`notes`](#notes); when
a Confluence upload fails part way, the error names the files already uploaded.
`confluence_comment_reply` and `confluence_comment_edit` refuse a `page_id`
that is not the page or blog post the comment is on before they look anything
up there or upload to it.
Every other write refuses an `attachment:` image, with nothing written. One
that the content holds already may be written back by an ADF body, a
`jira_edit` or `jira_write` field value, a section patch (which leaves it as it
is when it matches no attachment), a template update and
a re-anchor; `jira_bulk_edit`, `jira_transition` and anything that creates
content refuse it even then.
See "Embedding attachments by name" in the JFM specification.

Attachment uploads (`jira_attachment_upload`, `confluence_attachment_upload`,
`confluence_attachment_update`) always read from disk. Their `file_paths` and
`file_path` resolve as the `*_path` parameters do, and a file that cannot be
read, or a directory, is refused by its resolved, absolute path before anything
is sent.

`confluence_attachment_upload` only creates attachments. Confluence matches
names without regard to case, so a name the page already has, in any case, is
refused before anything is sent: `confluence_attachment_update` adds a version.
On Cloud its YAML response includes the attachment's media `file_id` UUID (also
available from `confluence_attachment_list`) and `jfm`, the image that embeds
it; to embed an uploaded image in a page's JFM body, write
`![alt](){type=file id=<file_id> collection=contentId-<page_id>}` (or
`:media-inline[]{id=<file_id> collection=contentId-<page_id>}` for non-image
files) and apply it with `confluence_write`. When `confluence_write` or
`confluence_blog_write` runs with `allow_mismatch: true`, it warns if the body
carries borrowed `annotation` marks or attachment media from another page or
site.
On Cloud a page or blog post that is a draft, never published, takes uploads too,
and `confluence_attachment_download` and `confluence_download` fetch them back.
The CLI's `confluence attachment upload` and `update` behave the same way.

### Labels, copies, moves and attachment versions

These behave as the CLI does:

- `confluence_label_add` returns the labels it added as `labels`, as Confluence
  stores them (lowercased), and any the content already had as
  `already_present`. Before sending anything it refuses a name with a space or a
  comma, which Confluence would split into several labels, with a character
  Confluence does not allow in a label (`! # & ( ) * . : ; < > ? @ [ ] ^`, NUL,
  or whitespace such as a tab), or longer than the 255 characters Confluence
  allows (it counts a character outside the Basic Multilingual Plane, such as
  an emoji, as two), and names every such label.
- `confluence_label_remove` reads the content's labels first and removes only
  the names that are on it, ignoring case, as `confluence label remove` does
  without `--force`. It returns the names removed as `labels` and the others as
  `not_present` (an empty list is left out), and succeeds, sending nothing, when
  none of them is there. It tries every label that is there; if any cannot be
  removed, the error says which were removed and which were not.
- `confluence_restriction_get` returns `id`, `type`, `title` and
  `restrictions` (per `operation`, the `users` and `groups` named), not
  Confluence's response, and leaves out email addresses unless
  `include_email: true`. `inherited: true` adds `inherited`, the view
  restrictions of each ancestor that has one, as `confluence restriction get
  --inherited` does.
- `confluence_access_get` returns `id`, `type`, `general_access`, `set_at` and
  `set_by` for a restriction, and `specific_access`, whose entries name a user
  or group by ID alone. It takes a page, blog post, folder, whiteboard or
  database.
- `confluence_access_set` returns `id`, `type`, `general_access` and
  `previous`. `confluence_access_grant` adds `previous` when the user or group
  was listed otherwise, and `note` when general access leaves the entry without
  effect; `confluence_access_revoke` returns `removed`. Each reads first, and
  when there is nothing to change sends nothing and adds `changed: false` and a
  `message` to `status: ok`. Confluence refuses a change that would remove the
  caller's own edit access, and none of them can override that.
- `confluence_restriction_grant` keeps the caller from being shut out, as
  `confluence restriction grant` does: where the operation has no user or group
  yet and the one named is not the caller, the caller is granted it first, and
  the first `read` restriction on content not restricted for editing grants the
  caller `update` first. A `message` says what the caller was granted too. A
  user or group already named is sent nothing, and the result adds
  `changed: false` and a `message`. A dry run returns the `outcome` and the
  `requests` it would send, in order, as `method` and `path`. If a grant fails
  after one to the caller was made, the error says that the caller's stays.
  Content that is missing or in the trash fails the call.
- `confluence_restriction_revoke` reads what the content is and its current
  restrictions first. When the restriction is not in place, nothing is sent, and
  the result adds `changed: false` and a `message` to `status: ok`. A user is
  not looked up, so an account ID that names nobody is answered the same way.
  Content that is missing fails the call, and so does content in the trash,
  whose restrictions Confluence does not give. Revoking `read` from a user or
  group that also holds `update` on content that would stay view-restricted is
  refused, telling the caller to revoke `update` first.
- `confluence_copy` returns the title of the new page. Confluence renames a
  copy whose title is taken, and `requested_title` then gives the one asked for.
  It takes `parent_id` (a page or folder) or `space_key` (the top of a space).
  `include` lists what is carried: `attachments`, `labels`, `permissions`
  (restrictions) and `properties`, by default all but `permissions`; `[]`
  carries nothing. With `recursive: true` it copies the page and all its
  descendants under `parent_id` as a Confluence long-running task, renaming the
  copies with `title_prefix` and `title_search`/`title_replace`; a copy into the
  source's own space needs one of them, as titles are unique in a space. It
  waits up to 60 s for the task by default and returns `task_id`, the finished
  `task` (`destination_id` is the new root page, `pages_to_copy` the count) and
  any `failure`. Once the task is started the result always names `task_id`,
  even when the task or the wait failed, so a retry does not copy the tree
  twice; `wait: false` returns only `task_id`, and
  `confluence_long_task_status` reads the task later.
- `confluence_create` takes `private` (only you can view and edit the page;
  it needs a Confluence plan with page restrictions), `root_level` (at the root
  level of the space, with no parent: `parent_id` is refused with it, and a
  `document`'s `parent_id` is not applied, with a warning) and `live` (a live
  doc, which cannot be a draft: a `document` with `status: draft` is then
  refused), with a body or a `template_id`. `confluence_blog_create` takes none
  of them. See [the CLI's account](user-guide.md#private-pages-the-space-root-and-live-docs).
- `confluence_set_owner` gives the published page `id` to the account
  `account_id`, sending its stored title and body back with the new owner. It
  requires `confirm: true`. A page the account already owns is not written, and
  the result says so, unless `allow_unchanged: true`. It refuses a page whose
  editor draft differs from it unless `overwrite_editor_draft: true`, and one
  holding media Confluence cannot find. A live doc's owner is changed with a
  warning. A blog post's owner cannot be changed.
  See [changing a page's owner](user-guide.md#changing-a-pages-owner).
- `confluence_move` moves a page or a folder, with everything under it, under
  or beside a page or folder (`page_id` takes either). It refuses a target in
  another space, and moves nothing, unless `allow_cross_space` is true; it also
  refuses a blog post, or content in the trash, as either of the two. It has no
  `dry_run`. The result names the `space_key`, and `previous_space_key` when the
  move changed it. It succeeds once the move has happened: if the new position
  cannot be read back, the result carries a `warning` instead of those fields.
- `confluence_attachment_update` keeps the attachment's comment (shown as its
  description) unless `comment` is given; an empty one clears it. An attachment
  in the trash is refused, with nothing uploaded: Confluence would leave it
  there and add the file as a new attachment.
- `confluence_attachment_delete` moves the attachment to the trash. One that is
  already there is refused (``Attachment att123 is already in the trash; pass
  --purge (MCP: `purge`) to delete it permanently``), with nothing deleted,
  unless `purge: true`, which removes it permanently: one not yet in the trash
  is moved there, then purged, and is left there if the purge fails.

### `dry_run: true`

These tools accept `dry_run`, mirroring the CLI's `--dry-run`: `jira_create`,
`jira_clone`, `jira_write`, `jira_edit`, `jira_assign`, `jira_transition`,
`jira_notify`,
`jira_link_create`, `jira_link_parent`, `jira_link_remove`,
`jira_link_remote_create`, `jira_link_remote_delete`, `jira_link_confluence`, `jira_delete`,
`jira_comment` (add), `jira_comment_delete`, `jira_attachment_delete`,
`jira_board_create`, `jira_board_delete`,
`jira_sprint_delete`, `jira_sprint_close`, `jira_version_release`,
`jira_version_merge`, `jira_version_delete`, `jira_component_delete`,
`jira_project_create`, `jira_project_update`, `jira_project_delete`,
`jira_project_archive`, `jira_project_restore`,
`jira_workflow_copy`, `jira_workflow_create`, `jira_workflow_update`,
`jira_workflow_delete`, `jira_workflow_scheme_create`,
`jira_workflow_scheme_update`, `jira_workflow_scheme_delete`,
`jira_workflow_scheme_assign`, `jira_archive`, `jira_unarchive`,
`jira_export_archived`,
`jira_filter_create`, `jira_filter_delete`, `jira_filter_share_remove`, `jira_label_remove`,
`jira_worklog_delete`, `jira_watcher_remove`, `jira_vote_remove`, `jira_move`,
`jira_bulk_transition`, `jira_bulk_edit`, `jira_bulk_delete`, `jira_bulk_watch`,
`jira_bulk_unwatch`, `jira_patch`, `jira_comment_patch`, `confluence_create`,
`confluence_write`, `confluence_patch`, `confluence_delete`, `confluence_set_owner`,
`confluence_publish`,
`confluence_restore`, `confluence_push`, `confluence_blog_create`,
`confluence_blog_write`, `confluence_blog_patch`, `confluence_blog_delete`,
`confluence_blog_publish`, `confluence_blog_restore`,
`confluence_comment_delete`, `confluence_comment_reanchor`,
`confluence_attachment_delete`, `confluence_attachment_restore`, `confluence_label_remove`,
`confluence_watcher_remove`, `confluence_restriction_grant`,
`confluence_restriction_revoke`, `confluence_access_set`,
`confluence_access_revoke`, `confluence_folder_create`,
`confluence_folder_delete`, `confluence_folder_restore`,
`confluence_whiteboard_create`, `confluence_whiteboard_delete`,
`confluence_database_create`, `confluence_database_delete`,
`confluence_smart_link_create`, `confluence_smart_link_delete`,
`confluence_space_create`, `confluence_space_update`, `confluence_space_delete`,
`confluence_template_create`, `confluence_template_update`,
`confluence_template_delete`, `confluence_property_set`,
`confluence_property_delete`, `confluence_status_set`, `confluence_status_clear`,
`confluence_archive`, every tool that changes a custom field, its contexts or
options, or a field scheme ([Fields](user-guide.md#creating-and-changing-custom-fields)),
and the
seven [`confluence_bulk_*`](#confluence-bulk-changes-confluence_bulk_) tools,
whose dry run returns a report of every match rather than a request. The
`*_patch` tools return the change as a diff rather than the request (see
[Section edits](#section-edits-_patch-tools)), and `confluence_push` returns the
planned `counts` and per-page `pages` (with unified JFM diffs for updates).
`jira_sprint_close` returns what it would do instead: the `board_id`, where the
issues would go (`move_to`), `open_issues`, `completed_issues` and the
sub-tasks moving or staying.

A dry run does all local resolution and ADF validation (so malformed JFM or
ADF still errors) but changes nothing, returning the request it would have sent
as YAML: `dry_run: true`, the `method` and `path`, and the request `body`. The dry
runs of `confluence_write` and `confluence_blog_write` also give an `outcome`,
the [verdict of the CLI's dry run](user-guide.md): `would update v6 -> v7`,
`would update draft (no new version)`, `no changes` (with `changed: false`, a
`detail` and no request) or `unknown (...)` without credentials. A
dry run never needs `confirm`, so the dry run of a delete, a removal, a revoke or a
bulk change can leave it out.

The dry run of `jira_filter_create` also reads Jira to check what the create
would be refused for, as `jira filter create --dry-run` does (see [Saved
filters](user-guide.md#saved-filters)), and fails with every reason it finds.
It adds an `outcome`, Jira's `warnings` about the JQL, and `not_checked`, a
list of what it could not check, each left out when empty.

The dry run of `jira_project_create` checks that the key and name are free and
lists under `not_checked` what it does not check; with `shared_with` or a
`*_scheme` parameter it also warns that sharing is not copying. Those of
`jira_project_update`, `jira_project_delete`, `jira_project_archive` and
`jira_project_restore` read the project, return an `outcome` that names it, and
fail as the call would. That of `jira_archive` by `jql` runs the query and
returns `issue_count`, which the confirmed call takes as `expected_issue_count`
(only the number is compared, not which issues match), and an `outcome` naming
the first issues.

The dry runs of `jira_workflow_create` and `jira_workflow_update` call Jira's
validation endpoint and return its `validation` errors and warnings, and in
`problems` what jiraiya itself would refuse, rather than failing. That of
`jira_workflow_update` also returns the `changes` and the `projects` the
workflow applies to.

A delete can send two requests (a purge of a page not yet in the trash moves it
there first), so the dry run of `confluence_delete`, `confluence_blog_delete`,
`confluence_folder_delete`, `confluence_whiteboard_delete`,
`confluence_database_delete` and `confluence_smart_link_delete` returns an
`outcome` sentence and a list of `requests` instead:

```yaml
dry_run: true
outcome: Page 12345 would be moved to the trash, then purged (deleted permanently).
requests:
- method: DELETE
  path: /wiki/api/v2/pages/12345
- method: DELETE
  path: /wiki/api/v2/pages/12345?purge=true
```

Where the delete would be refused (a trashed item without `purge`, a draft
without `draft`, `draft` on anything else, or a folder that is not current),
the dry run fails with `Deleting page 12345 would be refused` and the reason.

The dry runs of the other deletes and removals read their target too. Those of
`jira_delete`, `jira_comment_delete`, `jira_attachment_delete`,
`jira_board_delete`, `jira_sprint_delete`, `jira_version_merge`,
`jira_version_delete`, `jira_component_delete`, `jira_filter_delete`, `jira_filter_share_remove`,
`jira_worklog_delete` and `confluence_comment_delete` return the request with
an `outcome` that names the target, and fail when it does not exist:

```yaml
dry_run: true
outcome: Version 10100 (1.0) would be deleted.
method: POST
path: /rest/api/3/version/10100/removeAndSwap
body:
  moveFixIssuesTo: 10101
```

- `jira_delete` names any sub-tasks that would go with the issue, and fails as
  the delete would when there are some and `delete_subtasks` is not set.
- `confluence_comment_delete` fails for a comment with replies unless
  `orphan_replies` is set, and then its `outcome` lists them.
- `jira_version_merge` refuses a bad target before reading anything, and reads
  both versions.
- `jira_version_delete` refuses a bad move before reading anything.
- `jira_worklog_delete` says in the `outcome` what `adjust_estimate` and
  `notify_users` would do.
- `jira_filter_share_remove` with `edit: true` shows, on Jira Cloud, the `PUT`
  that writes back the other edit permissions.

`confluence_attachment_delete` and `confluence_label_remove` can send more than
one request, so their dry runs return a list of `requests`. The former fails
for an attachment already in the trash unless `purge` is set. The latter lists
one request for each name that is on the content, and its `outcome` names the
others.

On Server and Data Center, the paths in the dry runs of Confluence deletes and
removals include any context path the instance URL has.

When there is nothing to remove, the dry runs of `jira_label_remove` (the issue
has none of the labels), `confluence_label_remove` (nor has the content),
`confluence_restriction_revoke` (the restriction is not in place),
`confluence_status_clear` (there is no status), `confluence_status_set` for a
status the content has already, `confluence_access_revoke` (not listed),
`confluence_access_set` (general access is already that) and
`confluence_watcher_remove` (no such watch) return `changed: false` with an
`outcome` that says so instead of a request.

The dry runs of `jira_link_remove` and `jira_link_remote_delete` read the link
and add an `outcome` that names it
(`outcome: Link 10001 (PROJ-1 blocks PROJ-2) would be removed.`). A link that
does not exist fails the dry run (`Link 99999 does not exist, or you cannot
see it, so nothing was removed`), as a `keys` entry that names no issue fails
the dry run of `jira_bulk_delete`.

The dry runs of `jira_watcher_remove` and `jira_vote_remove` read the issue's
watchers or votes and return the `DELETE` they would send with an `outcome`
(`outcome: Watcher 5b10ac8d (A User) would be removed from PROJ-1.`). When the
user is not watching, or you have not voted, nothing would be sent, so they
return `changed: false` with an `outcome` that says so instead of a request. An
issue that does not exist fails the dry run. When Jira lists only some of an
issue's watchers, the read cannot tell whether the user is one, and the dry run
previews the removal.

A transition with a comment can send two requests, so the dry run of
`jira_transition` returns `dry_run: true`, an `outcome`, the `requests` it would
send, in order (each a `method`, `path` and `body`), and what was `not_checked`:
whether Jira accepts the transition and the comment. It needs a `transition`,
and is refused with `list: true`.

A clone creates several issues and links, so the dry run of `jira_clone`
returns `dry_run: true` and a list of `clones` instead: each issue it would
create, with its `original`, the `create` request (`method`, `path` and
`body`), the `links` it would make and the `attachments` it would copy. A
clone not yet made is named `<clone of PROJ-123>`.

A dry run also makes the read-only checks the real call makes, so it fails
where that call would fail before writing. These read from the site:

| Tool                            | What a dry run reads                                                                                                                                                                                              |
|---------------------------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `jira_create`                   | the project's issue types and the parent (and both projects, for another project's epic); the create screen, for its fields and the required ones; the user and site fields, for a document                       |
| `jira_clone`                    | the original (and each sub-task) with every field, and its edit screen; the create screens and issue types; the parent (and both projects, for another project's epic); the user and site fields                  |
| `jira_edit`                     | the edit screen, to resolve field names and values; the issue, for a description; for a `parent`, the issue and the new parent (and both projects, for another project's epic)                                    |
| `jira_write`                    | the issue, for a description; the edit screen, for string `fields` values or a `null` parent; the project, for a change of issue type; the issue and a new parent (and both projects, for another project's epic) |
| `jira_assign`                   | the current user, for `me`; the users who can be assigned the issue, and the site's users, for a name or email                                                                                                    |
| `jira_move`                     | the issues `keys` names, or `jql` matches; the project's issue types; for mappings, the issues' statuses and the project's statuses or create screens; the sub-tasks; for a dry run, the parent (and projects)    |
| `jira_bulk_transition`          | the issues `keys` names, or `jql` matches; the transitions available to the issues                                                                                                                                |
| `jira_bulk_edit`                | the issues `keys` names, or `jql` matches; the fields they can be bulk edited in, for the `*_fields` maps; the project's components or versions, for names; the versions they hold; for comments, their projects  |
| `jira_comment` (add)            | the issue's project, to warn of a comment customers can see, or to refuse an `internal` one                                                                                                                       |
| `jira_transition`               | the issue's transitions and their screen fields; the values a field names by ID; for a `comment`, the issue's project (when restricted on a screen, also the current user and newest comment)                     |
| `jira_link_parent`              | the issue and the new parent (and both projects, for another project's epic); with `remove`, the issue alone                                                                                                      |
| `jira_link_remove`              | the link, to name it                                                                                                                                                                                              |
| `jira_link_remote_delete`       | the remote link, to name it                                                                                                                                                                                       |
| `jira_link_confluence`          | the Confluence page metadata, to resolve its canonical URL and title                                                                                                                                              |
| `jira_watcher_remove`           | the issue's watchers, to name the watcher and tell whether they watch                                                                                                                                             |
| `jira_vote_remove`              | the issue's votes, to tell whether you have voted                                                                                                                                                                 |
| `jira_delete`                   | the issue and its sub-tasks                                                                                                                                                                                       |
| `jira_comment_delete`           | the comment                                                                                                                                                                                                       |
| `jira_attachment_delete`        | the attachment                                                                                                                                                                                                    |
| `jira_board_create`             | the filter, the project and the boards of that name                                                                                                                                                               |
| `jira_board_delete`             | the board, and a scrum board's sprints                                                                                                                                                                            |
| `jira_sprint_delete`            | the sprint                                                                                                                                                                                                        |
| `jira_sprint_close`             | the sprint, the board's columns and the sprint's issues; the future sprints, or the `move_to` sprint; with `board_id`, that board's active sprints                                                                |
| `jira_version_release`          | the version, any `move_unfixed_issues_to` target, and the unresolved issue count                                                                                                                                  |
| `jira_version_merge`            | both versions                                                                                                                                                                                                     |
| `jira_version_delete`           | the version                                                                                                                                                                                                       |
| `jira_component_delete`         | the component                                                                                                                                                                                                     |
| `jira_project_create`           | the current user, for `me`, or the lead; the `shared_with` project's schemes; whether the key and name are free                                                                                                   |
| `jira_project_update`           | the project; the current user, for `me`, or the new lead                                                                                                                                                          |
| `jira_project_delete`           | the project, wherever it is, with its issue count                                                                                                                                                                 |
| `jira_project_archive`          | the project, wherever it is, with its issue count                                                                                                                                                                 |
| `jira_project_restore`          | the project, wherever it is                                                                                                                                                                                       |
| `jira_workflow_copy`            | the source workflow; the transition screens the copy would share with it, or with `copy_screens` copy (`warnings`); whether the new names are free                                                                |
| `jira_workflow_create`          | the statuses the definition names by ID                                                                                                                                                                           |
| `jira_workflow_update`          | the workflow, its statuses, the projects using it                                                                                                                                                                 |
| `jira_workflow_delete`          | the workflow, and that no project or scheme uses it                                                                                                                                                               |
| `jira_workflow_scheme_create`   | the workflows and issue types                                                                                                                                                                                     |
| `jira_workflow_scheme_update`   | the scheme, the projects using it, the status moves Jira needs                                                                                                                                                    |
| `jira_workflow_scheme_delete`   | the scheme, and that Jira lists no project using it                                                                                                                                                               |
| `jira_workflow_scheme_assign`   | the project, both schemes, and that the project has no issues                                                                                                                                                     |
| `jira_archive`                  | with `jql`, the count of what it matches and the first ten issues; nothing for `keys`                                                                                                                             |
| `jira_filter_delete`            | the filter                                                                                                                                                                                                        |
| `jira_filter_share_remove`      | the filter's share or edit permissions                                                                                                                                                                            |
| `jira_label_remove`             | the issue's labels                                                                                                                                                                                                |
| `jira_worklog_delete`           | the worklog                                                                                                                                                                                                       |
| `jira_bulk_delete`              | the issues `keys` names, to take each once and to refuse a key that names none, or `jql` matches; their sub-tasks                                                                                                 |
| `jira_bulk_watch`               | the issues `keys` names, or `jql` matches                                                                                                                                                                         |
| `jira_bulk_unwatch`             | the issues `keys` names, or `jql` matches                                                                                                                                                                         |
| `confluence_create`             | the space; the pages that may hold the title; the parent                                                                                                                                                          |
| `confluence_write`              | the page; for a new title, the space's titles (see [Page Titles](specs/jfm.md#page-titles)); the inline comments, when a commented span changes; the editor's draft                                               |
| `confluence_delete`             | the page's status; with `recursive`, the space and every page and folder under the page                                                                                                                           |
| `confluence_publish`            | the page                                                                                                                                                                                                          |
| `confluence_set_owner`          | the page; the editor's draft                                                                                                                                                                                      |
| `confluence_restore`            | the page; with `version`, that version's body, when the page has inline-comment spans, and the inline comments, when the restore changes one, and the editor's draft                                              |
| `confluence_blog_create`        | the space                                                                                                                                                                                                         |
| `confluence_blog_write`         | the blog post; the inline comments, when a commented span changes; the editor's draft                                                                                                                             |
| `confluence_blog_delete`        | the blog post's status                                                                                                                                                                                            |
| `confluence_blog_publish`       | the blog post; the site's time zone and the blog posts that may hold the title                                                                                                                                    |
| `confluence_blog_restore`       | the blog post; the blog posts of its date that may hold the title; with `version`, as `confluence_restore`                                                                                                        |
| `confluence_comment_delete`     | the comment and its replies                                                                                                                                                                                       |
| `confluence_attachment_delete`  | the attachment                                                                                                                                                                                                    |
| `confluence_attachment_restore` | the attachment; the current attachments of its owning content to check for a filename clash                                                                                                                       |
| `confluence_label_remove`       | the page's or blog post's labels                                                                                                                                                                                  |
| `confluence_watcher_remove`     | the watch                                                                                                                                                                                                         |
| `confluence_restriction_grant`  | the group, when one is given; your account; the content's restrictions; a user you are to be granted ahead of; a page, blog post or folder that may be in the trash                                               |
| `confluence_restriction_revoke` | the content; the restriction; the group, when one is given; a page, blog post or folder that may be in the trash                                                                                                  |
| `confluence_access_set`         | the general access, trying each content type until one has the ID                                                                                                                                                 |
| `confluence_access_revoke`      | the general access, as above; the group, when one is given; how it is listed                                                                                                                                      |
| `confluence_comment_reanchor`   | the page (or, with `blog: true`, the blog post) and its inline comments, and its editor draft                                                                                                                     |
| `confluence_folder_create`      | the space; the folders that may hold the title; the parent                                                                                                                                                        |
| `confluence_folder_delete`      | the folder's status                                                                                                                                                                                               |
| `confluence_folder_restore`     | the folder; the folders of its space that may hold its title, found by search and under the home page                                                                                                             |
| `confluence_whiteboard_create`  | the space; the parent                                                                                                                                                                                             |
| `confluence_whiteboard_delete`  | the whiteboard's status                                                                                                                                                                                           |
| `confluence_database_create`    | the space; the parent                                                                                                                                                                                             |
| `confluence_database_delete`    | the database's status                                                                                                                                                                                             |
| `confluence_smart_link_create`  | the space; the parent                                                                                                                                                                                             |
| `confluence_smart_link_delete`  | the Smart Link's status                                                                                                                                                                                           |
| `confluence_space_create`       | spaces matching `key`, to refuse a visible duplicate                                                                                                                                                              |
| `confluence_space_update`       | the space; any new `homepage_id` page                                                                                                                                                                             |
| `confluence_space_delete`       | the space                                                                                                                                                                                                         |
| `confluence_template_update`    | the template, and its storage body when no body is given                                                                                                                                                          |
| `confluence_template_delete`    | the template                                                                                                                                                                                                      |
| `confluence_property_set`       | the space (when given by key); any existing property with `property_key` to choose `POST` vs `PUT` and the next version number                                                                                    |
| `confluence_property_delete`    | the space (when given by key); the existing property with `property_key` to resolve its property ID                                                                                                               |
| `confluence_status_set`         | the page or blog post and its status; the statuses available on it; the editor's draft                                                                                                                            |
| `confluence_status_clear`       | the page or blog post and its status; the editor's draft                                                                                                                                                          |
| `confluence_archive`            | each page, and the pages and folders directly under it                                                                                                                                                            |
| `confluence_push`               | the space and `parent_id`; for new pages, the titles in the space; for tracked pages, each page, its attachments, any changed inline-comment spans and its editor's draft                                         |
| the `confluence_bulk_*` tools   | the query; for labels, each match's; for a move, the target and the ancestors of it and of each match; for a restriction, the group or user, your account and each match's restrictions                           |

`jira_edit`, and a `jira_write` document, also read the versions the issue holds
when they set Fix versions or Affects versions
(see [archived versions](specs/jfm.md#archived-versions)).

The other dry runs make no API calls. Without credentials, `confluence_create`,
`confluence_write`, their blog post counterparts and `confluence_push` return
the preview with a warning that only the input was checked. A create's dry run then does not check
the document's `instance` against the site either. With credentials, a key or ID
given as [another site's URL](#keys-and-ids-as-urls) fails these dry runs as it
fails the call.

### `confirm: true`

Every tool that deletes, removes or revokes something refuses to run unless the
caller passes `confirm: true`, and each accepts [`dry_run: true`](#dry_run-true),
which needs none:

- Jira: `jira_delete`, `jira_comment_delete`, `jira_attachment_delete`,
  `jira_board_delete`, `jira_sprint_delete`, `jira_sprint_close`,
  `jira_version_merge`, `jira_version_delete`, `jira_component_delete`,
  `jira_project_delete`, `jira_workflow_delete`, `jira_workflow_scheme_delete`,
  `jira_filter_delete`, `jira_filter_share_remove`, `jira_watcher_remove`,
  `jira_vote_remove`, `jira_label_remove`, `jira_link_remove`,
  `jira_link_remote_delete`, `jira_worklog_delete`
- Confluence: `confluence_delete`, `confluence_blog_delete`,
  `confluence_folder_delete`, `confluence_whiteboard_delete`,
  `confluence_database_delete`, `confluence_smart_link_delete`,
  `confluence_space_delete`,
  `confluence_template_delete`, `confluence_comment_delete`,
  `confluence_attachment_delete`, `confluence_label_remove`,
  `confluence_watcher_remove`, `confluence_restriction_revoke`,
  `confluence_status_clear`, `confluence_access_revoke`,
  `confluence_property_delete`

The archiving tools `jira_archive`, `jira_unarchive`, `jira_export_archived`
and `jira_project_archive` require it too, except for a dry run.
`jira_archive` by `jql` also requires `expected_issue_count`, the `issue_count`
its dry run returned. `jira_project_restore` takes no `confirm`; restoring an
archived project needs `allow_unarchive: true`.

`confluence_archive` requires it too, as jiraiya cannot unarchive a page, and so
do `confluence_access_set`, which changes who may reach a piece of content, and
`jira_workflow_update`, which replaces a workflow for every project using it,
`jira_workflow_scheme_update`, which changes a scheme for every project using
it, and `jira_workflow_scheme_assign`, which replaces a project's scheme.

`jira_field_update`, `jira_field_trash`, `jira_field_context_create`,
`jira_field_context_update`, `jira_field_context_delete`,
`jira_field_context_add_project`, `jira_field_context_remove_project`,
`jira_field_option_add`, `jira_field_option_update`,
`jira_field_option_delete`, `jira_field_associate`,
`jira_field_scheme_assign`, `jira_field_scheme_set` and
`jira_field_scheme_remove_field` require it too, except for a dry run. A refused
call reads nothing, so call with `dry_run: true` first: it names the projects
and counts the issues the change reaches. `jira_field_associate` reaches every
project on the same field schemes, and the `jira_field_option_*` tools every
project that picks from the context. `jira_field_create` takes no `confirm`;
it needs `allow_duplicate_name: true` when a custom field of that name exists.

`confluence_set_owner` requires it too: once a page is another account's, only
that account or an administrator can change its owner back.

`jira_form_submit` and `jira_form_reopen` require it too, except for a dry run.
`jira_form_answer` takes no `confirm`; it needs `allow_field_overwrite: true`
when saving would [overwrite or empty a Jira
field](user-guide.md#forms-and-jira-fields), which its dry run lists under
`overwrites`.

The bulk changes `jira_move`, `jira_bulk_transition`, `jira_bulk_edit` and
`jira_bulk_delete`, which act on up to 1,000 issues, require it too, except for
a dry run. `jira_bulk_watch` and `jira_bulk_unwatch` do not: they change only
the caller's own watch. The same holds of the
[`confluence_bulk_*`](#confluence-bulk-changes-confluence_bulk_) tools: all but
`confluence_bulk_watch` and `confluence_bulk_unwatch` require it, and all seven
require `expected_count`, as `confluence_delete` with `recursive: true` requires
`expected_count` (the dry run's `count`).

The screen, screen scheme and issue type screen scheme writes require it, except
for a dry run, wherever they replace or remove configuration
(`jira_screen_update`, `jira_screen_delete`, `jira_screen_tab_rename`,
`jira_screen_tab_move`, `jira_screen_tab_delete`, `jira_screen_field_remove`,
`jira_screen_field_move`, `jira_screen_scheme_update`,
`jira_screen_scheme_delete` and the `jira_issue_type_screen_scheme_` `update`,
`set_default`, `map`, `unmap`, `delete` and `assign` tools).
The create tools, and `jira_screen_copy`, take none. `jira_screen_tab_add` and
`jira_screen_field_add` take `allow_broad_reach: true` instead, needed only where
the screen reaches more than one project, is the Default Screen, or what it
reaches is not known; the refusal names what it reaches.

`confirm` is optional and defaults to `false`, so leaving it out is the same as
passing `confirm: false`. Without it they return an error such as ``Refusing to
delete PROJ-1: pass `confirm: true` to authorise this irreversible
operation.`` This guards against accidental destruction during exploratory
calls. Jira refuses to delete an issue with sub-tasks unless `jira_delete` is
also passed `delete_subtasks: true`, which deletes them with it. With that flag
and credentials configured, the refusal reads the issue and names the sub-tasks
that would go too. See [ADR-0007](adrs/adr-0007.md) for the CLI counterpart
(`--force` and `--dry-run`).

### Comments on a Service Management project

In a Jira Service Management project an ordinary comment is public: the
request's customers can see it. Before `jira_comment` (add), `jira_transition`
or `jira_link_create` with a `comment`, and a `jira_bulk_edit` of the `comment`
field send anything, jiraiya reads the project type of the issue (of every
selected issue; of both linked issues). On a
service project the result carries a [warning](#warnings) that customers can
see the comment; a project type jiraiya does not recognise is warned of too;
and when the type cannot be read, nothing is sent. A `visibility` restriction
does not silence the warning. With `dry_run: true`, `jira_comment`,
`jira_transition`, `jira_link_create` and `jira_bulk_edit` read the same and warn
the same, and send no write. Who sees a comment or a file was
checked on a service project by what Jira's APIs report, **not by what a
signed-in customer sees** in the portal.

`jira_comment` (`action: "list"`) gives each comment Jira's `jsdPublic` as
`jsd_public`, where Jira gives it. `false` is what Jira reports for an internal
comment. **`true` does not mean that a customer can see the comment**: Jira also
gives it for a comment restricted to a group or role, for a comment on an issue
that is not a customer request, and in projects that are not service projects.
The updated comment `jira_comment_edit` returns has `jsd_public` too, read the
same way.

For a note to the team only, call `jira_comment` with `action: "add"` and
`internal: true`. It uses the Service Management API's create request comment
operation with `public: false`, takes plain text only and no `visibility`, and
**never posts a public comment instead** when that fails. The rules are those of
`--internal` in the [user
guide](user-guide.md#comments-on-a-service-management-project), which also says
what Jira formats in that text.

`jira_comment_edit` and `jira_comment_patch` do not change whether a comment is
internal. After the property tools set or deleted `sd.public.comment`, Jira's
APIs reported the same visibility as before; the portal was not checked, so do
not rely on the property either way. `jira_comment_edit` with `upload_images` on
an internal comment uploads the image as an attachment of the issue, and whether
a customer can see that file is not known.

### A comment with a new link (`jira_link_create`)

`comment` (JFM) adds a comment with the link, in the same request, and
`dry_run: true` shows it. Jira adds it to the `inward` issue (Atlassian's
description says the outward one) and returns no comment ID. Calling the tool
again adds the comment again, even though no second link is made, and a comment
Jira refuses with `400` may still leave the link: check with `jira_link_list`.
The rules are those of [`link create --comment`](user-guide.md#links).

### Bulk create (`jira_bulk_create`)

`jira_bulk_create` creates a set of issues and the dependency links between
them in one call, for example when decomposing an epic.

- **`issues`**: an array of specs (`project`, `summary`, optional
  `description` in JFM, `issue_type` defaulting to `Task`, and an optional
  local `alias`). Created in order. May be empty to only link existing issues.
- **`links`**: an optional array of `{ link_type, inward, outward }`. Each
  endpoint is resolved alias first, then as an issue key, so do not reuse a
  real key as an alias. Links are created after all issues.
- **`fail_fast`** (default `false`): when `false`, every record is attempted;
  when `true`, the first failure stops further calls.

The tool returns a YAML report: `issues[]` (`alias`, `ok`, `key`, `self_url`
or `error`, and `may_exist: true` for a create that [may have happened all the
same](troubleshooting.md#a-create-whose-response-is-lost)), `links[]` (`ok` or `error`, including
`skipped` when an endpoint's create failed), and a `summary` (`issues_created`,
`issues_failed`, `links_created`, `links_failed`, `stopped_early`).

There is no rollback: Jira has no cross-call transaction. The report lists
what succeeded, so a retry can send only the remainder, once any issue marked
`may_exist` has been looked for. A
[cancelled](#cancellation) call creates no further issue or link; since its
report never reaches the client, read what it created in the request log.

### Bulk changes (`jira_move`, `jira_bulk_*`)

`jira_move`, `jira_bulk_transition`, `jira_bulk_edit`, `jira_bulk_delete`,
`jira_bulk_watch` and `jira_bulk_unwatch` use Jira's bulk operations. Each acts
on the issues named in `keys`, or matched by `jql`, 1 to 1,000 of them, and
needs Jira's global bulk change permission.

The issues named in `keys` are read first, so that each is taken once, under
its current key: Jira refuses a bulk operation that names one issue twice (by
its key and its ID, or an old key beside the current one), and its bulk move
refuses an old key or a key in another case. A second name for an issue is
dropped, and a moved issue's old key replaced, each with a warning in the
result; an ID is replaced by the key too. A name that matches no issue is sent
as given, for the operation to refuse. Counts, `expected_issue_count` among
them, are of the issues so named.

- **`jira_move`** moves the issues to `project` as `issue_type` (a name or ID
  the destination offers), under `parent` when given; a subtask type needs one.
  It changes what `jira_write` cannot: the project, an issue type the edit
  screen rejects, or a sub-task into a standard issue and back. (`jira_edit`
  does not set the issue type.) Field values are kept, statuses the destination
  workflow lacks go to its initial status, and subtasks follow their parent.
  Converting an issue that has subtasks to a subtask type moves them under
  `parent` too, and converting one to an epic is not refused and can leave its
  subtasks with no parent. A move takes standard issues or subtasks, not both:
  Jira refuses a selection that mixes them, and so do the dry run and a call
  with a `subtask_*` parameter (`(<query>) AND issuetype in
  standardIssueTypes()`, with any `ORDER BY` after that, leaves subtasks out of
  `jql`). The dry run also reads `parent`
  and refuses one Jira would: one that does not exist, one of the issues moved,
  a subtask, one that is not a level above the type, for a subtask type one of
  another project, and, for a standard type, an epic of a team-managed project
  where the destination is company-managed. A confirmed call without a
  `subtask_*` parameter reads none of this; Jira refuses it before anything
  changes. A subtask that moves to another project gets a new
  key and a subtask type there, and loses its components, versions and the
  values of fields that project does not have. Jira refuses to convert an issue
  to a subtask type in another project when a subtask is in a status the
  workflow there lacks, whatever `status_map` says: map it with
  `subtask_status_map`. `status_map`
  (`{"In Review": "In Progress"}`) maps a status the issues are in to one of the
  destination workflow's, by name or ID; with any mapping, every status the
  destination lacks must be mapped. A status the destination also has cannot be
  mapped elsewhere, since Jira keeps it. It does not reach subtasks that move
  with their parent: one in a status the destination lacks goes to its initial
  status. `fields` (`{"Fix versions": "1.0"}`) gives values for the fields the
  destination requires, keyed by name or ID on its create screen: JFM for rich
  text, comma-separated values for a list field. Select options, versions,
  components and other values the screen lists are named or given by ID, and
  sent as IDs; other values as written. A field the destination does not
  require is refused, since Jira ignores it. Issues that have a value keep it,
  and only required fields some issue leaves empty need one. They do not reach
  subtasks: Jira refuses the move if one leaves a required field empty. For the
  subtasks that move to another project with the issues, `subtask_type` names
  their type there (a name or ID; without it Jira picks one),
  `subtask_status_map` maps their statuses to those of that type's workflow, as
  `status_map` does for the issues (with any, map every status it lacks among
  them; without, such a subtask goes to the initial status), and
  `subtask_fields` gives values for the fields that type requires, as `fields`
  does for the issues. Without `subtask_type` they take the destination's only
  subtask type, and are refused where it has several. Each subtask keeps its
  parent; with a subtask `issue_type` it goes under `parent` beside the issues.
  All three are refused when no subtask leaves its project, when `issue_type`
  is above a task, and when some subtask of the selected issues is already in
  the destination, since Jira takes this mapping only for every subtask of the
  issues moved.

  Its dry run reads the subtasks of the selected issues and returns, beside the
  request, an `outcome` sentence, `issue_count` (the selected issues, as the
  confirmed call reports), `subtask_count` (their subtasks, not counting any
  selected themselves) and, when there are subtasks, `subtask_notes` saying
  what happens to them: where they end up and, for a move to another project,
  the type they take, which go to an initial status, what is cleared and which
  required fields they leave empty. The notes are warnings, read from the
  destination's workflows and create screens. Jira's task counts the subtasks
  too, so `progress.total_issue_count` can exceed `issue_count`:

  ```yaml
  dry_run: true
  outcome: 1 issue (PROJ-1) and its 1 sub-task (PROJ-2) would be moved to NEW as Task.
  issue_count: 1
  subtask_count: 1
  subtask_notes:
  - Sub-task PROJ-2 moves to NEW with its parent.
  - In NEW, PROJ-2 gets a new key and the type "Sub-task".
  - Sub-task PROJ-2 keeps its status.
  - Expect Jira to clear the values of sub-task fields that NEW does not have.
  method: POST
  path: /rest/api/3/bulk/issues/move
  body:
    sendBulkNotification: true
    targetToSourcesMapping:
      NEW,3:
        inferClassificationDefaults: true
        inferFieldDefaults: true
        inferStatusDefaults: true
        inferSubtaskTypeDefault: true
        issueIdsOrKeys:
        - PROJ-1
  ```
- **`jira_bulk_transition`** resolves `transition` (a name, any case, or ID) in
  each workflow the issues use and transitions them. Only transitions that need
  no field input are offered; `jira_bulk_transition_list` shows them, grouped by
  workflow.
- **`jira_bulk_edit`** names the fields to change in `set_fields`,
  `add_fields` and `remove_fields`, maps of field name (any case) or ID to a
  text value read by the field's type, for example
  `{"set_fields": {"Priority": "High", "Due date": "2026-12-31"}, "add_fields": {"Labels": "triaged"}}`.
  `set_fields` replaces a list field's values (`a,b` or `[a, b]`), and an
  empty value (or `[]`) clears a labels, components, versions, multi-select,
  number, date or user field (not the reporter); `add_fields` and
  `remove_fields` work on labels, components and versions. Priorities, issue
  types, select options, components and versions are named or given by ID. An
  archived version given for Fix versions or Affects versions is refused, since
  Jira refuses to set or add one, and removes none. With `edits`, one that is
  set or added is refused, and so is one that is removed when none of the issues
  holds it. A call that sets, clears or removes either field
  reads those fields of the issues, in a dry run too, and warns in its result of
  each archived version they would keep (see the
  [user guide](user-guide.md#moving-issues-and-bulk-changes)).
  Rich-text fields take JFM. The names are resolved against
  `jira_bulk_fields`, which lists the fields, their IDs and the `options` they
  offer; it lists none for components and versions, so their names are looked
  up among the issues' project's components and versions. Instead of the maps, `edits` takes the API's `editedFieldsInput`
  object, for example
  `{"labelsFields": [{"fieldId": "labels", "bulkEditMultiSelectFieldOption": "ADD", "labels": [{"name": "triaged"}]}]}`,
  with the fields to change (`actions`) taken from it unless given. An ADF
  document in it that breaks the ADF schema is refused before anything is read,
  naming its field. Version IDs
  given there for Fix versions, Affects versions or a version picker custom
  field, and component IDs, are checked against the first issue's project, in a
  dry run too: an unknown version ID is refused, as are component IDs of which
  none is the project's, and an unknown component ID beside a good one is warned
  of, as is an unknown version ID beside a good one in a
  `multipleVersionPickerFields` entry of a version picker (see the
  [user guide](user-guide.md#ids-in-raw-bulk-edits)). On a picker of a single
  version Jira sets the field to what a removal there lists, so `REMOVE`, and a
  `REMOVE_ALL` that lists a version, are refused (see
  [removals from a single-version
  picker](user-guide.md#removals-from-a-single-version-picker)). A version or
  component option must be `ADD`, `REMOVE`, `REPLACE` or `REMOVE_ALL`; a number
  is refused too, though Jira takes `0` to `3` for them. An entry without its
  list, `version` or `componentId`, an `ADD`, `REMOVE` or `REPLACE` that gives
  Fix versions, Affects versions or Components no value, and on a single-version
  picker a misspelt ID, or `-1` where the field is required, are refused as
  well.

- **`jira_bulk_delete`** deletes the issues permanently; they cannot be
  restored. Sub-tasks of the selected issues go with them: Jira deletes a
  parent that has sub-tasks without refusing it. Jira's task counts only the
  selected issues (a live delete of two parents and two sub-tasks reported 2),
  so the 1,000-issue limit is applied to the selection alone; a selection whose
  sub-tasks take it past 1,000 has not been tried. The tool reads them from the
  `subtasks` field of each selected issue instead of searching for them, since
  a search misses a sub-task just created: one the caller cannot browse may
  not be listed there, and one the selection names itself is counted once. A
  selected issue that cannot be read (a key that names no issue you can see,
  or one `jql` still returns just after it was deleted) is refused, naming it,
  and nothing is deleted. Its dry run returns an
  `outcome` sentence naming up to ten of the selected issues and of their
  sub-tasks, `issue_count` (the selected issues and their sub-tasks together)
  and `subtask_count`, beside the request:

  ```yaml
  dry_run: true
  outcome: 3 issues (PROJ-1, PROJ-2, PROJ-3) and their 2 sub-tasks (PROJ-4, PROJ-5) would be deleted permanently.
  issue_count: 5
  subtask_count: 2
  method: POST
  path: /rest/api/3/bulk/issues/delete
  body:
    selectedIssueIdsOrKeys:
    - PROJ-1
    - PROJ-2
    - PROJ-3
    sendBulkNotification: true
  ```

  A `jql` selection runs again on the confirmed call, so that call also needs
  `expected_issue_count`, the dry run's `issue_count`, and deletes nothing when
  the issues and their sub-tasks now come to a different number. With `keys`
  it is optional and checked when given, against the same total, so a count of
  the keys alone is refused when they have sub-tasks. The confirmed call
  returns that total as `issue_count` too, beside `subtask_count` (both as
  found when the call was made; Jira also deletes a sub-task added after
  that), while the `total_issue_count` in its `progress` (and in
  `jira_bulk_status`) is Jira's count of the selected issues, which leaves the
  sub-tasks out. A complete delete therefore normally reports it
  `subtask_count` lower than `issue_count`:

  ```yaml
  operation: delete
  issue_count: 5
  subtask_count: 2
  task_id: '10000'
  progress:
    task_id: '10000'
    status: COMPLETE
    progress_percent: 100
    total_issue_count: 3
    invalid_or_inaccessible_issue_count: 0
    processed_issue_ids: []
  ```
- **`jira_bulk_watch`** and **`jira_bulk_unwatch`** add or remove the caller's
  watch on each issue. They send no email and need no `confirm`; their dry
  runs return `issue_count` and `outcome` too. Jira's task
  for them lists no `processed_issue_ids`, even when it changed every issue:
  a `COMPLETE` task with no `failed_issues` and no invalid or inaccessible
  issues succeeded.

Each of the others requires `confirm: true` unless `dry_run` is set, and
`send_notification` (default `true`; not on watch and unwatch) controls Jira's
bulk change email. Jira runs
the change as a background task: the tool returns `{operation, issue_count,
task_id}` (a delete adds `subtask_count`), and `jira_bulk_status` reports the task's `status`,
`progress_percent`, processed issue IDs and per-issue `failed_issues`. With
`wait: true` the tool waits up to 60 seconds for the task and adds its
`progress`, plus a `failure` message when it did not complete on every issue or
could not be waited for; the `task_id` is returned either way, so a retry never
repeats a change that was submitted.

`jira_bulk_transition` refuses issues that Jira leaves out of every workflow
group (they do not exist, or the caller cannot transition them), and
`jira_move` refuses a subtask type without a `parent`.

### Confluence bulk changes (`confluence_bulk_*`)

These make one change to every page and blog post a CQL query matches, one at a
time, as [`jiraiya confluence bulk`](user-guide.md#bulk-changes-by-cql) does,
and follow its rules. A run takes at most 500 results, refuses a query that
matches anything the tool does not take, and is for Confluence Cloud only.

| Tool                                                        | Parameters besides `cql`, `expected_count` and `dry_run`             |
|-------------------------------------------------------------|----------------------------------------------------------------------|
| `confluence_bulk_label_add`, `confluence_bulk_label_remove` | `labels`, `confirm`                                                  |
| `confluence_bulk_move`                                      | `target_id`, `allow_cross_space`, `confirm`                          |
| `confluence_bulk_delete`                                    | `confirm`                                                            |
| `confluence_bulk_restrict`                                  | `operation` (`read` or `update`), `account_id` or `group`, `confirm` |
| `confluence_bulk_watch`, `confluence_bulk_unwatch`          |                                                                      |

Call with `dry_run: true` first. It lists every match with what it would get and
returns `matched`, which the call that changes anything must pass as
`expected_count`. When the query then matches another number, nothing is
changed, so a query that has come to match more cannot act. The number does not
tell one set of matches from another of the same size: to act on exactly what
was previewed, pass `id IN (…)` as `cql`.

The result is YAML:

```yaml
operation: label add
cql: space = ENG AND label = "draft"
dry_run: false
matched: 2
failure: 'Bulk label add did not complete: of 2 matched, 1 failed'
ids:
  changed:
  - '12345678'
  failed:
  - '23456789'
results:
- id: '12345678'
  type: page
  space_key: ENG
  title: Release plan
  outcome: changed
  detail: added reviewed
- id: '23456789'
  type: blogpost
  space_key: ENG
  title: Release notes
  outcome: failed
  detail: …
```

A match that fails does not stop the rest, and the call still succeeds: check
`failure` and `ids.failed`. The exception is a restriction grant that fails
after one to the caller was made on the same match, which stops the run
(`ids.not_tried`). `ids` groups the IDs by outcome (`would_change` in a
dry run, then `changed`, `unchanged`, `failed` and `not_tried`), and `notes`
says what else a change does, such as what happens to the children of a deleted
page.

### Warnings

When a tool call loses part of what it was given, it says so in its result.
What a JFM conversion drops (an image's title, the address of an image inside a
link, and the others listed under
[conversion warnings](specs/jfm.md#conversion-warnings)), `**`, `__` or `~~` it
leaves as text where they look meant as formatting, what Confluence
will change in a create's or comment's links (a link's title, an `href` it
stores as `#`, a fragment link a comment replaces with its own address, a
relative address of a space, page or blog post that it stores in full; see
[Links](specs/jfm.md#links)) or drop from its table cells (a
[border](specs/jfm.md#cell-borders)), from its inline files (a
[border](specs/jfm.md#border-mark-on-media)) or from media in a `mediaGroup`
(a [link](specs/jfm.md#links-and-comments-on-media)), the
[media](specs/jfm.md#mediainline) Confluence will rewrite there, and a worklog
comment `jira_worklog_list` cannot render, come back as one more text content
block after the tool's own output, which is left as it is:

```yaml
warnings:
- "An image has no title in ADF, so \"img title\" is dropped from the image https://example.com/a.png"
```

Each warning is a double-quoted string. A result without warnings has no such
block. When the call fails, the same block follows the error text in its
`isError` result. Dry runs report them too.

Some tools also give warnings of their own: a create whose frontmatter an
argument overrides or that leaves part of a document out, a dry run that could
not read the site, a `jira_write` or `jira_edit` that could not read the issue
to compare its description, a page or blog post write or version restore that
leaves part of a document out, detaches inline comments or whose links (those of
media in a `mediaGroup` [among them](specs/jfm.md#links-and-comments-on-media)),
table cells, [inline file borders](specs/jfm.md#border-mark-on-media) or
[media](specs/jfm.md#mediainline) Confluence will change or drop, a blog post
create, publish or restore whose title could not be checked, and a comment
delete that leaves replies behind. A result that is a YAML document (the dry-run
previews of `confluence_create`, `confluence_blog_create`, `confluence_write`,
`confluence_blog_write`, `confluence_restore`, `confluence_blog_publish`,
`confluence_blog_restore`, `confluence_status_set` and
`confluence_status_clear`, the result of `confluence_comment_delete`, both the
dry run and result of `confluence_push`, and both
the preview and the created issue of a `jira_create` from a `document`) lists
every one of them under a first `warnings` key of that document, quoted the same
way, so it still parses as one document:

```yaml
warnings:
- "frontmatter `title` (\"Plan: draft\") was overridden by an explicit `title` argument (\"Plan\")"
- "the site was not read (...); only the input was checked"
dry_run: true
method: POST
path: /wiki/api/v2/pages
# body: the request body
```

A result that is plain text instead starts with one `warning: …` line per
warning: the ID `confluence_create` and `confluence_blog_create` return, the
`Updated …` of `confluence_write` and `confluence_blog_write`, the `Published …`
of `confluence_blog_publish`, the `Restored …` of `confluence_restore` and
`confluence_blog_restore`, and what `confluence_status_set` and
`confluence_status_clear` did. `jira_write` lists what a document write leaves
out under `warnings` after its `changes`, which name the description only when
it is sent. The conversion warnings above still come in their own block after
any of these, and so does the unchecked title of a `confluence_blog_create` that
is not a dry run.

`jira_write` sends the description only when `content` differs from it in
content, whatever its form: a JFM document, plain markdown or raw ADF. When
that leaves nothing to send, it replies `No writable changes for KEY; nothing
was sent.` with `changes: []` (`nothing would be sent` on a dry run). Raw ADF
and plain markdown are sent without being compared when the issue cannot be
read, with a [warning](#warnings). Raw ADF may be `null`, as `jira_read` gives
it for an issue with no description. A description given as a field is compared
the same way, in `jira_write`'s `fields` and in `jira_edit`'s; `jira_edit`
lists one it leaves out under `unchanged_fields`, and answers with an empty
`updated_fields` when there was nothing else to send, on a dry run too.

A raw ADF document given as an object in `fields` is checked against the ADF
schema, whatever the field, and one that breaks it is refused with nothing
written, naming the field. A valid one is sent as given, except that a task or
decision list or item without a `localId` is given `""`, as in a body, since
Jira refuses one without; a dry run shows it. A site can hold
documents the schema refuses, so the one the field holds may be sent back, and
edited as long as it breaks the schema in no new way.

### Notes

What a call did that you should know of, but that is no problem, comes back
under `notes`, not [`warnings`](#warnings): the images a JFM body's
`upload_images` uploaded to the issue or page. They are one more text content
block, after any `warnings` block:

```yaml
notes:
- "Uploaded 1 image(s) to PROJ-1: shot.png (id 10001)"
```

A call that fails after an upload carries the block too, after its error text,
since the attachments stay.

### Response size cap

Every tool caps its response, documents excepted (below): an oversized one is
truncated on a UTF-8 boundary, a `[output truncated]` marker is appended, and a
second JSON payload, `{"truncated": true, "original_bytes": N, "limit_bytes":
L}`, tells the caller what happened so it can narrow the query. The cap
defaults to 100 KB and is set by `mcp.max_response_bytes` in `settings.json`;
`0` disables it. It applies to results, not to error messages.

The lists whose newest entries matter most are cut from the other end. Over the
cap, `jira_comment` (`action: "list"`), `jira_changelog` and
`jira_changelog_many` leave out whole entries from the oldest, keep the rest
oldest first, and say so in a `#` comment on the first line; the second payload
adds `"older_entries_left_out": N`. `jira_changelog_many` keeps the same number
of newest changes for every issue, and each issue cut says how many it lost
under `older_left_out`. An entry too long by itself, or a list of issues too long
with one change each, is cut at its end as any other result is.

The cap never cuts the record of what a write did, so an answer can be longer
than the cap by that much:

| Tool                                                                                                              | Always whole                                                                                              |
|-------------------------------------------------------------------------------------------------------------------|-----------------------------------------------------------------------------------------------------------|
| `confluence_create`, `confluence_write`, `confluence_delete`, `confluence_publish`, `confluence_restore`          | what was done, such as the new ID or `Updated …`; the `warning:` lines before it can be cut               |
| `confluence_set_owner`                                                                                            | what was done; the `warning:` lines before it can be cut                                                  |
| the same five `confluence_blog_*` tools                                                                           | as above                                                                                                  |
| `confluence_status_set`, `confluence_status_clear`                                                                | what was done; the `warning:` lines before it can be cut                                                  |
| `confluence_patch`, `confluence_blog_patch`, `jira_patch`, `jira_comment_patch`                                   | `id` (and `key` or `field`) to `version`; `warnings` before and `edit`, `target`, `matches`, `diff` after |
| `jira_create`, `jira_clone`, `confluence_comment_delete`                                                          | all but the `warnings` list the answer opens with: a new key, a clone's `failed` and `clones`, the delete |
| `jira_write`                                                                                                      | the first line, such as `Updated PROJ-1.`; the changes listed after it can be cut                         |
| `jira_comment_edit`, `jira_sprint_create`, `jira_board_create`, `jira_version_create`, `jira_component_create`    | the first line, the `id`; the content echoed after it can be cut                                          |
| `jira_worklog_add`, `jira_worklog_update`                                                                         | `status` and the worklog's `id`                                                                           |
| the `confluence_bulk_*` tools, `confluence_delete` with `recursive`                                               | the report up to `results`: any `failure` and the `ids` by outcome                                        |
| `confluence_copy`                                                                                                 | all but the finished `task` of a tree copy: the new page, or `task_id` and `failure`                      |
| `confluence_archive`                                                                                              | all but the finished `task`: `task_id`, `page_ids`, `archived` and any `failure`                          |
| `confluence_push`                                                                                                 | `space_key` to `updated_ids`; the `warnings` before and `pages` after can be cut                          |
| `jira_move`, `jira_bulk_transition`, `jira_bulk_edit`, `jira_bulk_delete`, `jira_bulk_watch`, `jira_bulk_unwatch` | the report up to `progress.failed_issues`: `task_id`, any `failure` and `processed_issue_ids`             |
| `jira_filter_create`, `jira_filter_update`, `jira_filter_favourite`                                               | the filter's `id`                                                                                         |
| `jira_filter_share_add`                                                                                           | first, YAML comments saying the share was added, or why not; the permission list can be cut               |
| every other tool that writes to the site, such as `jira_bulk_create`, `jira_transition` or `jira_delete`          | the whole answer                                                                                          |

Each reason in `jira_bulk_create`'s `error`s, a clone's `failed` and the
`failure` of a copy or an archive is shortened to 2,000 bytes. A dry run writes
nothing, so its preview is capped like any other result, and so are the listings
of `jira_comment` and `jira_transition`. The tools that only write local files
(`jira_read_to_file`, `confluence_read_to_file`, `confluence_blog_read_to_file`,
`jira_attachment_download`, `jira_attachment_images`,
`jira_workflow_export_to_file`, `confluence_attachment_download` and
`confluence_download`) are capped like reads.

`jira_read`, `jira_read_many`, `jira_comment_read`, `jira_workflow_export`,
`confluence_read`, `confluence_blog_read`, `confluence_template_read` and
`atlassian_convert` return a document whole,
since one cut short and written back would delete the rest of the issue, workflow
or page.
A rendered read (`rendered: true`, see [Rendered reads](#rendered-reads)) or
storage-format read (`format: "storage"`, see
[Storage-format reads](#storage-format-reads)) is never written back, so it is
capped like the other tools (on Server and Data Center a storage-format read is
written back, so it is returned whole). To keep a large
document out of the assistant's context, use `jira_read_to_file`,
`jira_workflow_export_to_file`, `confluence_read_to_file` or
`confluence_blog_read_to_file` (with
`overwrite: true` to refresh a file written earlier), and ask searches and
listings for fewer results with `limit`.

## Troubleshooting

- **Logs go to stderr.** MCP uses stdin and stdout for the protocol, so
  tracing goes to stderr. Check your client's MCP log, or run the binary in a
  terminal.
- **Verbose tracing.** `RUST_LOG=debug jiraiya-mcp` turns on debug logging;
  module filters such as `RUST_LOG=jiraiya::mcp=trace` work too. For a
  persistent default use `mcp.log_level` in `settings.json`.
- **Binary not found.** Confirm it was built with `--features mcp` and that
  the directory it was installed to (usually `~/.cargo/bin`) is on the `PATH`
  your MCP client uses, or give the client an absolute path.
  `jiraiya-mcp --version` prints the version and the commit it was built
  from; `jiraiya-mcp --help` lists the environment variables it reads.
- **The server exits at once with `unexpected argument`.** `jiraiya-mcp` takes
  no arguments other than `--help` and `--version`, and any other one is an
  error (exit status 2). Remove the `args` list from the client
  configuration, and set options such as the profile through its `env` block
  (`JIRAIYA_PROFILE`, not `--profile`).
- **The server exits at once with `settings.json cannot be read` (or `cannot
  be looked for`).** The lines under it name the file and what is wrong. Make the file and the directories
  above it readable, repair the symbolic link, save it as UTF-8, or remove the
  file. With `Not a directory`, or `cannot be looked for` in place of
  `cannot be read`, set `HOME` in the client's `env` block to a directory.
  See [A settings file that cannot be
  loaded](#a-settings-file-that-cannot-be-loaded).
- **The server exits at once with `settings.json cannot be loaded` (or `cannot
  be searched`).** The lines under it name the file, the kind of mistake and
  its line and column. Correct it, or remove the file; an empty file is not a
  missing one. A mistake anywhere in the file does this, in credentials too.
  See [A settings file that cannot be
  loaded](#a-settings-file-that-cannot-be-loaded).
- **The server exits at once with `where the server does not read it` (or `the
  section is named mcp`).** `settings.json` puts a tool selection where it has
  no effect. Move it into the top-level `mcp` section, or remove it. See
  [A selection in the wrong place](#a-selection-in-the-wrong-place).
- **Profiles or settings have no effect.** `settings.json` may have stopped
  loading since the server started. Look for the warning on stderr, or for
  `settings_error` in `atlassian_auth_status`; see
  [A settings file that cannot be loaded](#a-settings-file-that-cannot-be-loaded).
- **Authentication errors.** Call `atlassian_auth_status` to see which
  credentials the server process can see, without resolving secrets. Its
  `instance_url` is the site requests go to and `instance_source` names the
  variable that set it (`JIRAIYA_INSTANCE` overrides
  `ATLASSIAN_INSTANCE_URL`); `instance_url_error`, when present, says why
  every tool would refuse that URL. `profiles` shows what each profile a
  call can select with `profile` holds. Variables exported in your shell
  are not visible unless the client launched the server from that shell; use
  `settings.json` or the client's `env` block instead.
- **Every call is logged.** Each tool call writes an invocation record with
  its scrubbed arguments (`mcp_arguments`, secrets redacted and
  content-bearing bodies omitted by default) and its HTTP requests to the
  [request log](log.md) with `source: mcp`; `jiraiya log --query 'source:mcp'`
  shows them.

## See also

- [User guide](user-guide.md): what each command, and so each tool, does
- [Troubleshooting](troubleshooting.md)
- [Adding an MCP tool](contributing/adding-an-mcp-tool.md)
- [JFM specification](specs/jfm.md), also served as `jiraiya://specs/jfm`
- [Why JFM?](why-jfm.md)
- [Configuration](configuration.md)
- [Secret sources](secret-commands.md)
