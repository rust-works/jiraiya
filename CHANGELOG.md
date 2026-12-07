# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Entries are not added here directly: each pull request adds a fragment under
[`changelog.d/`](changelog.d/README.md), and the release assembles them with
`scripts/changelog.py collect`.

## [Unreleased]

## [0.1.0] - 2026-12-07

Initial release of jiraiya, a command-line tool and MCP server for Jira and
Confluence, extracted from [omni-dev](https://github.com/rust-works/omni-dev).

If you used `omni-dev atlassian`, read
[migrating from omni-dev](docs/migrating-from-omni-dev.md) before you write
anything: configuration moves, and several commands and tools now refuse or
change what omni-dev did silently.

### Added

- **`jiraiya jira`**: read, write, create, clone, move and bulk-edit issues;
  search and check JQL; transitions, comments, links, attachments and
  worklogs; boards, sprints, epics, backlogs, versions, filters and dashboards.
- **`jiraiya confluence`**: read, write, create, move, copy and download pages
  and blog posts; search; inline and page comments; labels, attachments,
  spaces, templates, permissions and page analytics.
- **`jiraiya search` and `jiraiya activity`**: one search, or a standup report,
  across Jira and Confluence.
- **JFM**: issues, pages and comments as Markdown, converted to and from ADF
  and validated against Atlassian's schema. `jiraiya convert` does this
  offline.
- **`jiraiya-mcp`** (Cargo feature `mcp`): a Model Context Protocol server over
  stdio, with a read-only mode and tool selection.
- **Authentication**: Cloud API tokens, OAuth 2.0 (`jiraiya login`), named
  profiles, and token sources from files, commands or other variables.
- **Server and Data Center**: a subset of commands with personal access tokens.
  This has been tested against mock servers only, not a real instance.
- **Request log** (`jiraiya log`) and shell completions.

Release archives are provided for Linux (x86-64 and arm64), macOS (arm64) and
Windows.

[Unreleased]: https://github.com/rust-works/jiraiya/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/rust-works/jiraiya/releases/tag/v0.1.0
