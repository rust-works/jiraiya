# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Entries are not added here directly: each pull request adds a fragment under
[`changelog.d/`](changelog.d/README.md), and the release assembles them with
`scripts/changelog.py collect`.

## [Unreleased]

## [0.2.0] - 2026-12-23

Before upgrading from 0.1.0, check these:

- `confluence push` now uploads only image files that a page names, and fails on
  other files, large files and absolute paths
  ([#896](https://github.com/rust-works/jiraiya/issues/896)).
- `jira workflow show` and `jira workflow list --transitions` change the shape of
  a transition's rules in `json`, `yaml` and `jsonl`
  ([#955](https://github.com/rust-works/jiraiya/issues/955)).
- A write of a document now sends its Team field, where it was skipped
  ([#516](https://github.com/rust-works/jiraiya/issues/516)).
- The library API has breaking changes: new struct fields, and
  `ConfluenceLongTask::finished` is now an `Option<bool>`.

### Added
- **Jira Server and Data Center rich text, as wiki markup** ([#372](https://github.com/rust-works/jiraiya/issues/372)): under a personal access token, `jira read`, `write`, `create` and `comment list/read/add/edit` take `--format wiki`, and the MCP `jira_read`, `jira_read_to_file`, `jira_write`, `jira_create`, `jira_comment`, `jira_comment_read` and `jira_comment_edit` tools `format: "wiki"`. The body is sent and returned byte for byte and nothing is converted ([ADR-0012](docs/adrs/adr-0012.md)). Without it these calls are still refused. Tested against a mock server only.
- **Confluence Server and Data Center bodies, in storage format** ([#372](https://github.com/rust-works/jiraiya/issues/372)): under a personal access token, `confluence read`, `write`, `create`, `blog read/write/create` and `comment list/add/reply/edit` take `--format storage`, and the MCP tools `format: "storage"`. The body is sent and returned byte for byte and nothing is converted. A write of a page or blog post needs `--expected-version` (MCP: `expected_version`) or `--ignore-version`. Cloud still only reads storage format. Without it these calls are still refused. Tested against a mock server only.
- **Confluence search, user lookups and task status on Server/Data Center** ([#379](https://github.com/rust-works/jiraiya/issues/379)): with a personal access token, `confluence search` (and the Confluence half of `jiraiya search`), `confluence user get`, `confluence watcher --account-id` and `confluence long-task status`, and their MCP tools, now call the v1 REST API instead of being refused. Users are named there by user name, or `key:` and a user key. A task's `finished` field is left out, since Server and Data Center do not say. Discarding a draft stays refused. In the library, `ConfluenceLongTask::finished` is now an `Option<bool>`, `ConfluenceUserRecord` has `name` and `key`, and `ConfluenceServerDcGap` has a `DraftDelete` variant.
- **User names for transition user fields, notifications and changelog authors on Jira Server/Data Center** ([#392](https://github.com/rust-works/jiraiya/issues/392)): with a personal access token, `jira transition execute --set-field` (MCP `jira_transition` `custom_fields`) now sets single and multi-user custom fields by user name, sent as `{"name": …}`, and `jira notify --user` (MCP `jira_notify` `users`) emails users named that way; both were refused before. `jira changelog` (MCP `jira_changelog`, `jira_changelog_many`) gives each author's user name as `author_name` in JSON and YAML there. Jira Cloud requests and output are unchanged. Tested against mocks only, not a Server or Data Center instance.
- **Sprint report** ([#450](https://github.com/rust-works/jiraiya/issues/450)): `jira sprint report` (MCP `jira_sprint_report`) says what an active or closed Jira Cloud sprint committed to, completed, added, removed and carried over, with estimates by status category and each issue's detail. It is rebuilt from the issues' histories, says what it cannot know, and marks a partial answer `complete: false`.
- `jiraiya-mcp` offers MCP prompts for five read-only workflows: `standup`,
  `sprint_summary`, `release_notes`, `backlog_triage` and `comment_summary`.
  A prompt is listed only while the server's tool selection exposes the tools
  it needs ([docs/mcp.md](docs/mcp.md#prompts)).
- **Sprint lifecycle helpers** ([#470](https://github.com/rust-works/jiraiya/issues/470)): `jira sprint close` (MCP `jira_sprint_close`) closes an active sprint and moves the issues that are not in the board's done column to the board's next sprint, to a sprint you name or to the backlog, with a confirmation and a dry run. `jira sprint swap` (MCP `jira_sprint_swap`) exchanges two sprints' places in the backlog.
  `jira sprint read` and `jira sprint issues` (and their MCP tools) also take a board's current, previous or next sprint in place of a sprint ID, and sprints now report `complete_date` and `origin_board_id`.
- **Board create and delete, and a board's quick filters, versions and projects** ([#471](https://github.com/rust-works/jiraiya/issues/471)): `jira board create` (MCP `jira_board_create`) creates a scrum or kanban board over a saved filter, with a dry run that checks the name, filter and project by reading. `jira board delete` (MCP `jira_board_delete`) deletes one after a confirmation that names the sprints created on it, which Jira keeps.
  `jira board quick-filters`, `jira board versions` and `jira board projects` (and their MCP tools) list what a board holds.
- **Projects can be created, updated, deleted and restored** ([#472](https://github.com/rust-works/jiraiya/issues/472)):
  `jira project create`, `update`, `delete` and `restore` (MCP `jira_project_create`,
  `jira_project_update`, `jira_project_delete`, `jira_project_restore`), each with a dry run, on Jira
  Cloud. A delete moves the project to the trash, where it can be restored for 60 days; `--permanent`
  (MCP `permanent: true`) deletes it for good. The CLI asks first unless `--force`, and the MCP tool
  requires `confirm: true`. `jira project archive` (MCP `jira_project_archive`) archives a project,
  and `restore` also brings an archived one back, asking first (`--force` skips; MCP
  `allow_unarchive: true`). Archiving needs a Jira Premium or Enterprise plan, and neither archiving nor
  restoring from the archive has been run against a site.
- **A Confluence page tree or space can be exported to HTML** ([#477](https://github.com/rust-works/jiraiya/issues/477)): `confluence download --format html` (MCP: `confluence_download` with `format: "html"`) writes each page as it shows, to open in a browser, with links between the exported pages and an `index.html` listing them. With `--include-attachments` the raster images attached to the pages (not SVG) work offline. The pages hold no scripts, event handlers, forms or frames and load nothing from the network; an export is read-only and goes into its own directory, not one holding a JFM or ADF download. There is no PDF or Word export, as the Confluence Cloud REST APIs have no operation for either.
- `jira form list`, `get`, `answer`, `submit` and `reopen` (MCP `jira_form_list`,
  `jira_form_get`, `jira_form_answer`, `jira_form_submit` and `jira_form_reopen`,
  toolset `jira-forms`) read and answer the Jira Forms (ProForma) on an issue.
  Answers are checked against the form first, and a submitted or locked form is
  not changed. A save shows what each linked Jira field holds, and asks before
  overwriting or emptying a field.
- **`--set-field` sets the Team field** ([#516](https://github.com/rust-works/jiraiya/issues/516)): give a team's ID or its whole name, on `jira write`, `jira create`, `jira clone` and `jira transition execute`, on their MCP tools (`jira_edit` among them) and in a document's `custom_fields:`. A name is refused when no suggested team or more than one has it, or when Jira's list of teams for it may be cut off. `jira move --field` takes the ID only, and `jira bulk edit` refuses the field, which Jira's bulk edit cannot set.
  - **Behaviour change:** a create from a document, `jira clone` and a document write now send the team, where they skipped it with a warning. Writing a document read earlier sets back the team it holds, over a change made since, and an emptied `Team:` entry clears it.
  - `--set-field Team=` clears the team on a write, and leaves a new issue or clone without one.
  - A team given by ID in a document of another site is skipped with a warning.
  - A sub-task has its parent's team: Jira refuses an edit of it, and ignores a team given on a create, which is warned of.
- **`jira filter create --dry-run`, and `filter share add --share SPEC`** ([#517](https://github.com/rust-works/jiraiya/issues/517)): the dry run (MCP: `jira_filter_create` with `dry_run: true`) creates nothing, and reads Jira to check the name, the JQL and who may be shared with, failing with each reason Jira would refuse the filter and listing what it could not check. `filter share add` now takes `--share SPEC` and `--editor SPEC`, as `filter create` and `update` do; its `--project`, `--role`, `--group`, `--group-id`, `--user`, `--authenticated`, `--global` and `--edit` flags still work.
- **MCP `confluence_download` takes `resume`** ([#518](https://github.com/rust-works/jiraiya/issues/518)):
  as `confluence download --resume` does, it skips the pages an earlier download
  left in `output_dir`, which it needs, and restores deleted ones. The result
  counts and marks the skipped pages, and warns of a `manifest.json` that is not
  a download manifest, from which nothing is resumed.
- **Blog posts are MCP resources** ([#518](https://github.com/rust-works/jiraiya/issues/518)):
  `confluence://blogpost/{id}` reads a blog post as JFM, and
  `confluence://blogpost/{id}.adf` its body as ADF JSON. Both are served while
  `confluence_blog_read` is exposed.
- **`jira board open ID` opens an agile board in the web browser** ([#548](https://github.com/rust-works/jiraiya/issues/548)): the ID or the board's URL, with `--print` to print the address instead. It opens the address Jira redirects to the board's page, wherever the board is, so it sends no request.
- **A rendered Confluence read shows single Jira issues and page trees** ([#569](https://github.com/rust-works/jiraiya/issues/569)): `confluence read --rendered`, `confluence blog read --rendered` and the MCP `rendered: true` reads now add the summary and status of single-issue Jira macros (and of Smart Links to issues), and list the pages of page tree macros, which Confluence fills in only in a browser. What is added says it was added by jiraiya, and what could not be added says why. It is bounded: 100 issue keys, 200 tree entries, 5 tree roots and 20 seconds a read, and only the site you are signed in to is asked. An MCP server whose tool selection hides `jira_read` reads no issues for it. A read makes these extra requests to Jira and Confluence; an OAuth login needs `read:jira-work` for the issues and `read:hierarchical-content:confluence` for the trees.
- **The request log records abandoned requests** ([#583](https://github.com/rust-works/jiraiya/issues/583)): a request that jiraiya stops waiting for, such as one in flight when a read-only MCP call is cancelled, used to leave no record, so a hung or slow request could not be traced. It is now recorded with how long it was waited for and the error `abandoned before the response was complete`, and `jiraiya log --query 'error:abandoned'` finds it.
- **`jira write`, `jira edit` and `jira comment edit` take `--no-notify`** ([#761](https://github.com/rust-works/jiraiya/issues/761)): the `jira_write`, `jira_edit` and `jira_comment_edit` MCP tools take `notify_users: false`. Both send `notifyUsers=false` with the edit. Jira need not honour it: Atlassian documents that an issue edit is silenced only for a Jira or project administrator and that the flag is otherwise ignored, and users report a 403 instead. See [editing without notifying](docs/user-guide.md#editing-without-notifying).
- **Issues can be archived, unarchived and exported** ([#770](https://github.com/rust-works/jiraiya/issues/770)):
  `jira archive` (by key or `--jql`), `unarchive`, `archive-status` and `export-archived` (MCP
  `jira_archive`, `jira_unarchive`, `jira_archive_status`, `jira_export_archived`), on Jira Cloud.
  Writes ask first, have a dry run and, over MCP, need `confirm: true`. Issues Jira refuses are
  reported and fail the command, a query says what it reaches before anything is archived, and the
  export is emailed by Jira: no file is written. Jira offers this on Premium and Enterprise plans;
  none of it has been run against a site.
- **Transition dry run** ([#780](https://github.com/rust-works/jiraiya/issues/780)): `jira transition execute --dry-run` and MCP `jira_transition` with `dry_run: true` show the requests the transition would send, with their bodies, and give the same warning of a comment that customers may see, without sending any write. Whether Jira accepts them is not checked.
- **`jsdPublic` on listed comments** ([#780](https://github.com/rust-works/jiraiya/issues/780)): `jira comment list` and MCP `jira_comment` show Jira's `jsdPublic` where Jira gives it (`jsd_public` in JSON and YAML, also in the comment `jira comment edit` returns; a `JSD PUBLIC` column after `BODY` in `csv` and `plain`). `false` is what Jira reports for an internal comment. `true` does not mean a customer can see the comment: Jira also gives it for restricted comments, for issues that are not customer requests and in projects that are not service projects.
- **MCP invocation records now log scrubbed tool arguments** ([#863](https://github.com/rust-works/jiraiya/issues/863)): `jiraiya-mcp` records each tool call's arguments (including refused and cancelled calls) in `mcp_arguments` on `kind: "invocation"` log records, keeping identifiers, flags, queries and paths while redacting secret-bearing keys and URLs and omitting content-bearing bodies unless `JIRAIYA_LOG_BODIES=1` is set.
- **Images embed in Jira and Confluence bodies without looking up media IDs** ([#869](https://github.com/rust-works/jiraiya/issues/869)): `![alt](attachment:<id or filename>)` in the JFM body of `jira comment add`/`edit`, `jira write`, `confluence write` and `confluence comment add`/`add-inline`/`edit` (MCP: `jira_comment`, `jira_comment_edit`, `jira_write`, `confluence_write`, `confluence_comment_add`, `confluence_comment_add_inline`, `confluence_comment_edit`) embeds an attachment of the issue or page as an image, and with `--upload-images` (`upload_images`) a local image path is uploaded and embedded, reusing an attachment of the same name and size. Only an image file (by extension, at most 25 MiB) inside the body file's directory is uploaded: an absolute path, a symbolic link or a path leading out of the directory is refused, and `jira write` and `confluence write` list the files and ask before uploading them unless `--force`. An unknown attachment fails before anything is sent. `jira attachment upload` (`jira_attachment_upload`) adds each attachment's `media_id`, `collection` and `jfm` image, read from the attachment-content redirect without following it, and `confluence attachment upload` (`confluence_attachment_upload`) its `jfm` image.
- **Images embed in blog posts and comment replies too** ([#890](https://github.com/rust-works/jiraiya/issues/890)): `confluence blog write` and `confluence comment reply` (MCP: `confluence_blog_write`, `confluence_comment_reply`) embed `![alt](attachment:<id or filename>)` as an attachment of the blog post or page, and with `--upload-images` (`upload_images`) upload and embed local image paths, as the other Confluence writers do, checking the whole write before anything is uploaded. A reply takes `--page-id` (`page_id`), the page or blog post the comment is on, as a comment edit does. `page_id` of `confluence_comment_edit` now also takes a blog post's URL, and the messages of a blog post's write or new comment name it a blog post rather than a page.
- **`patch` and an interactive `edit` embed attachments** ([#937](https://github.com/rust-works/jiraiya/issues/937)): `jira patch`, `jira comment patch`, `confluence patch`, `confluence blog patch`, `jira edit`, `confluence edit` and `confluence blog edit`, and the MCP tools `jira_patch`, `jira_comment_patch`, `confluence_patch` and `confluence_blog_patch`, embed `![alt](attachment:<id or filename>)` as an attachment of the issue, page or blog post, where they refused it. With `--upload-images` (MCP: `upload_images`) they also upload and embed local image paths, checking the whole edit before anything is uploaded; for `edit` a path is relative to the directory of the document being edited, which is deleted when the session ends, so copy the image there. A reference that matches no attachment fails with nothing written, except one the content holds already, which is left as it is. `create` still refuses them.
- **A project's schemes** ([#953](https://github.com/rust-works/jiraiya/issues/953)): `jira project schemes` (MCP `jira_project_schemes`) names the workflow, issue type, issue type screen, field, permission and notification schemes a company-managed Jira Cloud project uses, and each issue type's workflow and create, edit and view screens. `jira workflow-scheme list` and `show` (MCP `jira_workflow_scheme_list` and `jira_workflow_scheme_get`) read the site's workflow schemes. All are read-only and need the Administer Jira permission.
- **A new project can share another's schemes** ([#954](https://github.com/rust-works/jiraiya/issues/954)): `jira project create --shared-with PROJ` (MCP `jira_project_create` with `shared_with`) makes the project use a company-managed Jira Cloud project's workflow, issue type, issue type screen, field, permission, notification and issue security schemes (not its priority scheme, which the create does not take), and `--workflow-scheme` and the other `--*-scheme` flags name existing schemes by ID. Sharing is not copying: a later change to a shared workflow or screen changes both projects, which the output and `--dry-run` say. A scheme of the source that cannot be read stops the create, and the new project's schemes are read back afterwards. `--template` cannot go with `--shared-with` or a workflow, issue type, issue type screen or field scheme.
- **`jira project schemes` names the issue security scheme** ([#954](https://github.com/rust-works/jiraiya/issues/954)), and notes when a project has none (MCP `jira_project_schemes`: `issue_security_scheme`).
- **`jira workflow export` and `jira workflow capabilities`** ([#955](https://github.com/rust-works/jiraiya/issues/955)):
  `export` writes one workflow as `POST /rest/api/3/workflows` returns it, as
  JSON with every field Jira sent; `capabilities` lists the rules a workflow, or
  a project and issue type, may use. MCP has `jira_workflow_export`,
  `jira_workflow_export_to_file` and `jira_workflow_capabilities`. Jira Cloud only.
- **Writing workflows** ([#956](https://github.com/rust-works/jiraiya/issues/956)): `jira workflow copy`,
  `create`, `update`, `validate` and `delete` (MCP `jira_workflow_copy`, `jira_workflow_create`,
  `jira_workflow_update`, `jira_workflow_validate` and `jira_workflow_delete`). `create` and `update`
  take the document `jira workflow export` writes. `update` shows what changes and names the projects
  using the workflow before it asks, and refuses a stale export; `--dry-run` calls Jira's validation
  endpoint. Existing statuses are sent only as the site has them, since Jira would otherwise change
  them for every workflow. Jira Cloud only.
- **Writing workflow schemes** ([#957](https://github.com/rust-works/jiraiya/issues/957)): `jira workflow-scheme
  create`, `update`, `delete` and `assign` (MCP `jira_workflow_scheme_create`,
  `jira_workflow_scheme_update`, `jira_workflow_scheme_delete` and `jira_workflow_scheme_assign`).
  `update` names the projects using the scheme before it asks, takes `--move-status` for the status
  moves Jira needs, and reports the update as done only when Jira's task has moved every issue.
  `assign` gives a company-managed project a scheme while it has no issues. Every write has
  `--dry-run`. Jira Cloud only.
- **Edit screens and screen schemes** ([#958](https://github.com/rust-works/jiraiya/issues/958)):
  `jira screen create|update|delete`, `jira screen tab`, `jira screen field`,
  `jira screen-scheme` and `jira issue-type-screen-scheme` (with `assign` to a
  company-managed project) change Jira Cloud screen configuration, each with a
  matching MCP tool. Every write has `--dry-run`, names the schemes, workflows
  and projects it reaches, and asks before it replaces or removes configuration
  or reaches more than one project. They need the Administer Jira permission.
  `screen field add` puts the field on the screen only, without changing any
  project's field configuration, so issue views do not show it until it is
  associated there.
- **Custom fields, their contexts and options, and field schemes can be written**
  ([#959](https://github.com/rust-works/jiraiya/issues/959)): `jira field
  create`, `update`, `trash` and `restore` manage custom fields; `jira field
  context` and `jira field option` manage their contexts and options; `jira field
  associate` and `jira field scheme` put fields in projects and make them
  required, naming the other projects each change reaches. Cloud only, with
  `--dry-run` on every write, and matching MCP tools.
- **Two boards' settings can be compared** ([#960](https://github.com/rust-works/jiraiya/issues/960)): `jira board compare --board-id A --with B` (MCP `jira_board_compare`) reads two boards and reports where their type, columns, status mapping, column limits, sub-query, estimation, rank field and quick filters differ. It never reports a match: it names what Jira's public API does not expose, such as swimlanes and card layout, and whatever could not be read. `jira board create --help` now says that every setting beyond the name, type, filter and location is left at Jira's default.
- **`jira assign` and `jira_assign` work on Jira Server and Data Center** ([#979](https://github.com/rust-works/jiraiya/issues/979)): with a personal access token the command sends `PUT /rest/api/2/issue/{key}/assignee` with the user name (`{"name": ...}`, `null` to unassign, `"-1"` for the default assignee) instead of refusing. A display name or email is looked up among the users who can be assigned the issue and the match's user name is sent, `me` is the current user's user name, and an ambiguous name is refused with the candidates' user names listed. The output gives `user_name` where Cloud gives `account_id`. Jira Cloud behaviour is unchanged. The Server/Data Center request shapes follow Atlassian's REST reference and are not verified against a real instance ([#388](https://github.com/rust-works/jiraiya/issues/388)).
- **`confluence push` uploads a local image among text** ([#980](https://github.com/rust-works/jiraiya/issues/980)):
  `text ![a](x.png) more` was a link to the path with a warning, and only an image on a line of its
  own was uploaded. `push` now uploads the file and writes an inline image (`mediaInline`) in the
  line, as `--upload-images` does, under the rules of an image on its own line: an image
  extension, a regular file inside the pushed folder, at most 25 MiB, no absolute path. A path that
  breaks them, or names a file that is not there, now stops the push, where it was a link before. An
  image inside a link stays its alt text, and a second push of an unchanged folder uploads and
  writes nothing.
- **Copy a screen** ([#987](https://github.com/rust-works/jiraiya/issues/987)): `jira screen copy SCREEN_ID --name NAME [--description TEXT] [--dry-run]` (MCP `jira_screen_copy`) makes a new screen with the source's tabs, in order, and the fields on each tab, in order. Jira Cloud has no call that copies a screen, so jiraiya reads the source (which it does not change) and makes the copy with the calls of `screen create`, `tab add` and `field add`; `--dry-run` reads the source and prints the plan and the requests, and sends no write. The request is several, so if one fails part-way the error names the screen, tabs and fields it made and how to remove them (`screen delete`); nothing is deleted for you. The copy is read back afterwards, and a difference in the tabs or the field order is printed as a warning. The steps under "Writing workflows" in the user guide, and what `jira workflow copy` and `jira_workflow_copy` say about separating the shared transition screens, now use it.
- **`jira workflow copy --copy-screens` gives the copy its own transition screens** ([#992](https://github.com/rust-works/jiraiya/issues/992)): a copy keeps the source's transition screens, so editing one changes both workflows. With the flag (`copy_screens` for `jira_workflow_copy`), each screen is copied once, named `<source screen> (<new workflow name>)`, and the new workflow's transitions are updated to show the copies. A new name already in use is refused before anything is written, `--dry-run` lists the screens and transitions, and a failure part-way names what was made and how to delete it. Without the flag nothing changes.

### Changed
- **The MCP tool parameter structs have new fields** ([#372](https://github.com/rust-works/jiraiya/issues/372)):
  this breaks the library API. The fields are public, so code that builds one of
  these with a struct literal must now give them, and `None` keeps what it did:
  `format` of `JiraCreateParams`, `JiraCommentEditParams`,
  `ConfluenceCommentAddParams`, `ConfluenceCommentReplyParams` and
  `ConfluenceCommentEditParams`, and `expected_version` of
  `ConfluenceWriteParams` and `ConfluenceBlogWriteParams`. The tools themselves
  take the calls they took before.
- **`JiraChangelogEntry` has an `author_name` field** ([#392](https://github.com/rust-works/jiraiya/issues/392)):
  this breaks the library API. The struct's fields are public, so code that
  builds one with a struct literal must now give `author_name`, `None` for a
  Jira Cloud author.
- **Bold text reads back tidier** ([#567](https://github.com/rust-works/jiraiya/issues/567)): a read wrote a text's bold, italic and link marks in the order the server stores them, so a page with bold `a ` then bold italic `b` came back as `**a\ **_**b**_`, and a link inside bold as `**see\ **[**docs**](url)**\ now**`. They now come back as `**a *b***` and `**see [docs](url) now**`, and bold italic on its own as `***b***` rather than `_**b**_`. The order of these three marks carries no meaning, and `write`, `patch`, `edit` and `diff` already ignore it, so writing a read back reports no change; a document converted from that JFM can list them in another order than the one read. No mark changes places with any other, such as strikethrough, underline or a colour.
- **Signing in again revokes the OAuth login it replaces** ([#852](https://github.com/rust-works/jiraiya/issues/852)): `jiraiya login` and `jiraiya auth login` over a saved OAuth login left it valid at Atlassian and printed a note about it. After saving the new credentials, they now revoke the replaced refresh token, which ends that login only: copies of its tokens, in a backup of `settings.json` or on another machine, stop working, and other logins of the same account and app keep working. When it cannot be revoked (no plain refresh token in `settings.json`, the app's client ID or secret missing, or Atlassian refusing or not answering within 30 seconds), the new credentials are still saved and the note says why.
- **`jira workflow show` gives each rule's parameters** ([#955](https://github.com/rust-works/jiraiya/issues/955)):
  it and `jira_workflow_get` now say what a rule checks, not only its key, and
  show conditions as a tree of `ALL` and `ANY` groups, with screen rules,
  transition properties, custom events and the version ID. In `json`, `yaml` and
  `jsonl` (also `jira workflow list --transitions` and `jira_workflow_list`), a
  transition's `validators`, `actions` and `triggers` change from lists of rule
  keys to lists of `id`, `rule_key` and `parameters`, and `conditions` from a
  flat list to a tree of `operation`, `conditions` and `condition_groups`.
- **Internal groundwork: a document's `assignee:` is planned by user name on Server and Data Center** ([#986](https://github.com/rust-works/jiraiya/issues/986)): the `jira write` and `jira create` planners (and the `jira_write` and `jira_create` MCP tools) look the assignee up as `jira assign` does and send `{"name": "<user name>"}`, and refuse `assignee_account_id:` and `reporter_account_id:` there, which Server and Data Center have no form for. This is not reachable yet: document writes and creates there are still refused as rich text, before the lookup, so nothing a Server or Data Center user can do changes. Cloud requests and output are unchanged. The request shapes follow Atlassian's documentation and are not checked against a real instance ([#388](https://github.com/rust-works/jiraiya/issues/388)).

### Fixed
- **A bracket in formatted text no longer turns into a link or a span** ([#567](https://github.com/rust-works/jiraiya/issues/567)): a read escapes a `]` at the edge of bold, italic or struck text where the formatting needs it, and could then leave an earlier `[` of the text to pair with a later `](` or `]{`. Text such as `[x`, bold `]`, `](u)` was written as a link to `u`, so writing it back lost the brackets and what followed them, or underlined the text between. That `[` is now escaped too.
- **Text reading `:date[…]` no longer makes a read unusable** ([#567](https://github.com/rust-works/jiraiya/issues/567)): a `:date` that names no day is refused rather than read as text, but a read did not escape its colon. Text such as `:date` ahead of a link came back as `:date[docs](…)`, which `write` then rejected as not a date. It now comes back as `\:date[docs](…)`.
- **What jiraiya says of Service Management comments is checked against a real project** ([#779](https://github.com/rust-works/jiraiya/issues/779)): `jira comment add --internal` was tried there, with an API token and with OAuth.
  Who sees a comment was checked by what Jira's APIs report, not by what a signed-in customer sees.
  Jira reads the text of an internal comment as wiki markup and formats it, which the docs, help and refusals said was not verified.
  `comment edit` and `comment patch` leave an internal comment internal, so they need no warning.
  `jiraiya login --scope` no longer warns that `read:servicedesk-request` and the other scopes of the Jira Service Management API are not published by Atlassian.
- **A lost answer to some writes that are not creates says so** ([#786](https://github.com/rust-works/jiraiya/issues/786)):
  `jira notify`, a Confluence version restore, a bulk operation submit (`jira bulk transition`, `edit`,
  `delete`, `watch`, `unwatch` and `jira move`) and a version delete that moves issues now say, as a
  create does, that the write may have happened and what to check before trying again, when the request
  got no response, a success could not be read, or the answer was `500`, `502` or `504`. The MCP tools
  say the same. None of these is sent again. All but the version delete, which finds no version when
  repeated, can have an effect again. Filter shares and edit grants say nothing new: repeating one on
  Jira Cloud adds no second grant.
- **`jira bulk edit --edits` refuses more of what Jira refuses** ([#789](https://github.com/rust-works/jiraiya/issues/789)): a `bulkEditMultiSelectFieldOption` given as a number skipped the version and component checks, on a real edit as well as in a dry run, although Jira takes `0` to `3` for `ADD`, `REMOVE`, `REPLACE` and `REMOVE_ALL`. A version or component option must now be one of those names. Refused too, in the MCP tool `jira_bulk_edit` as well, are an entry without its `versions`, `version` or `components`, a component without a `componentId`, an `ADD`, `REMOVE` or `REPLACE` that gives Fix versions, Affects versions or Components no value, and on a version picker of one version an unknown ID beside only blank, negative or misspelt ones, a misspelt ID alone (`1.0`, or one with a space beside it), and a negative one such as `-1` where the field is required.
- **`cargo install jiraiya` no longer installs the ADF schema maintainer tools** ([#856](https://github.com/rust-works/jiraiya/issues/856)): `jiraiya-adf-schema-codegen` and `jiraiya-adf-schema-drift` are now built only with the new `dev-tools` feature, so a plain install puts only `jiraiya` on your `PATH`, and `--features mcp` adds only `jiraiya-mcp`. `--all-features` still builds all four.
- **Task lists that JFM could not spell now read back unchanged** ([#865](https://github.com/rust-works/jiraiya/issues/865), [#866](https://github.com/rust-works/jiraiya/issues/866), [#867](https://github.com/rust-works/jiraiya/issues/867)): a `taskList` holding a `blockTaskItem`, or starting with a nested `taskList`, is written as `adf-unsupported` JSON instead of being flattened or refused when read back, and a nested `taskList` after an empty `taskItem` reads back as a sibling list instead of the item's sub-items.
- **`convert from-adf` keeps an attribute or field it does not model** ([#871](https://github.com/rust-works/jiraiya/issues/871)): a paragraph, heading, list, status, mention or other node, or a bold, colour or comment mark, with an attribute Atlassian's schema does not list, or with a field beside its attributes, is written as `adf-unsupported` JSON, as a panel or a link already was, where the attribute or field was dropped without a warning. Only that node is JSON, except that a list, task or decision item is written as part of its list, which is then JSON as a whole. A node with just the attributes the schema lists is written as JFM as before. `jira read` and `confluence read` convert the same way, so they keep these too.
- **`confluence move` reads the space of a whiteboard, database or Smart Link under OAuth** ([#873](https://github.com/rust-works/jiraiya/issues/873)): the space read ahead of a move (and of a bulk move's target) asks the whiteboard, database and embed reads after the page and folder ones, instead of going straight to the v1 read, which answers `410 Gone` to an OAuth login. A login with their scopes can now move them. One without, as the default login is, is told which scopes it lacks and that `--allow-cross-space` (MCP `allow_cross_space`) moves it without them, dropping the cross-space check. After a move, only the read of the moved type is asked.
- **A template written in storage format keeps its variables** ([#875](https://github.com/rust-works/jiraiya/issues/875)): Confluence drops an `<at:var>` that no `<at:declarations>` declares from the template's ADF, so `confluence create --template ... --var` said the template had no variables and a page made from it had blanks. `template create` and `template update` now declare each undeclared variable of a storage body as text (a metadata-only `template update` repairs a template already stored without them), `template read` and `create --template` warn about a template that has undeclared variables, and `create --template` refuses a `--var` for one with the repair, instead of "the template has no variables". A variable in an ADF or JFM template body with no `parameters.type`, which made Confluence answer with a `NullPointerException` (HTTP 400 or 500), is given the type `text`.
- **A refused ID of another content type has one error cause** ([#876](https://github.com/rust-works/jiraiya/issues/876)): when a Confluence command is given the ID of content that is not the type it takes, such as `confluence archive` or the `confluence_archive` tool given a blog post's ID, the error says what the ID is and stops there. It no longer adds the 404 of the lookup made for the wrong type beneath it (`Page <ID> not found ... HTTP 404`), which read as if the first lookup had failed too. Where the other type is only possible, the failed request stays beneath the advice.
- **The unit tests no longer read your Atlassian credentials** ([#879](https://github.com/rust-works/jiraiya/issues/879)): with `ATLASSIAN_*` exported, `cargo test` signed in as you and read your site, and in a parallel run a test that took no lock picked up the credentials another test had set. Those tests now inject what they need, the test build removes exported `ATLASSIAN_*` and `JIRAIYA_*` variables (except `JIRAIYA_TEST_*`), and a test that reads an `ATLASSIAN_*` variable without the environment lock fails. Only the tests change.
- **Task items indented under an empty task item are a nested list** ([#882](https://github.com/rust-works/jiraiya/issues/882)): `- [ ]` followed by indented `- [ ]` or `- [x]` items converts to an empty `taskItem` followed by a nested `taskList`, as it does under an item with text, instead of a `taskItem` holding the indented items. That form is refused by the ADF schema, and by Confluence and Jira, so the text could not be written. A `taskItem` holding `taskItem`s read from ADF is written the same way and reads back as the valid list. The JFM written for a nested list after an empty item no longer ends in a forced attributes line.
- **`confluence move` names the page or folder read scope a login lacks** ([#887](https://github.com/rust-works/jiraiya/issues/887)): under an OAuth login without `read:page:confluence` or `read:folder:confluence` (one made with an older default scope set, or narrowed with `login --scope`), a move failed with the raw `410 Gone` answer of the v1 read. It now names the scope and says to run `jiraiya login` again, and so does the warning of a move allowed into another space. The refusal no longer suggests `--allow-cross-space` (MCP `allow_cross_space`) for these two scopes, which logging in again gets. Which moves are refused is unchanged. A v1 `410 Gone` is summarised as `Gone (the v1 endpoint was removed)` instead of quoting its JSON body.
- **`confluence move` no longer repeats reads that cannot succeed** ([#888](https://github.com/rust-works/jiraiya/issues/888)): a read the OAuth login's scopes refused is asked once in a move, and when they leave the type of what moves unread, with no read failing for another reason, nothing is read back after the move but, after a refused page read, its ancestors. A space's key, once read, is not looked up again in that move, where a move within one space looked it up three times.
- **A successful image upload is a note, not a warning** ([#889](https://github.com/rust-works/jiraiya/issues/889)): the CLI prints `note: Uploaded …` in place of `warning: Uploaded …`, and an MCP result lists it under `notes`, apart from `warnings`. When `jira write` or `confluence write` has uploaded images, the question before the write now says how many were uploaded and that they stay if the answer is no.
- **`--upload-images` uploads nothing for a write that is then refused** ([#891](https://github.com/rust-works/jiraiya/issues/891)): the images were uploaded before the rest of the input was checked, so a body without frontmatter, a failed validation, a stale or mismatched document, a missing anchor or a comment that could not be edited left attachments behind. `jira write`, `confluence write`, the Jira and Confluence comment commands and the MCP tools (`upload_images`) now check the body and read the issue, page or comment first, and upload only once the write is accepted. For Confluence that includes a file name the page already has, one two of the images share, and one it cannot store, none of which uploads any of the other images. What Jira or Confluence refuses only when it is sent still leaves the upload behind, and when a Confluence upload of several files fails part way, the error now names those already on the page.
- **Windows image paths are shown without the `\\?\` prefix** ([#892](https://github.com/rust-works/jiraiya/issues/892)): the question `--upload-images` asks before uploading, its dry-run warning, the refusal of an image that resolves outside the body file's directory and the errors of reading a file to upload show `C:\docs\img\a.png` rather than `\\?\C:\docs\img\a.png`. Only the messages change: the same resolved path is compared against the directory, and opened and uploaded.
- **`comment reply` and `comment edit` embed images only from the comment's own page** ([#912](https://github.com/rust-works/jiraiya/issues/912)): `--page-id` (MCP: `page_id` of `confluence_comment_reply` and `confluence_comment_edit`) was not checked, so another page's ID uploaded the image to that page, whose audience can differ, and `attachment:` could name a file there.
  Such an ID is now refused, naming the right one, before anything is looked up there, uploaded or changed.
  A comment on an attachment takes the page or blog post holding the attachment, and a comment that Confluence does not place on any content takes no images.
- **`confluence move` names the space read scope a login lacks** ([#913](https://github.com/rust-works/jiraiya/issues/913)): under an OAuth login without `read:space:confluence` (one narrowed with `login --scope`, or made without it), a move that needs both spaces failed with the `410 Gone` answer of the v1 read. It now names the scope and says to run `jiraiya login` again, without suggesting `--allow-cross-space` (MCP `allow_cross_space`). A move allowed into another space warns with the same scope, still reports the title, parent and ancestors of what moved, and now refuses content in the trash without sending the move. `confluence bulk move` (MCP `confluence_bulk_move`) names the scope for its target too, and with `--allow-cross-space` no longer fails reading that target. The refused space read is asked once in a move.
- **ADF documents inside Jira field values are validated** ([#914](https://github.com/rust-works/jiraiya/issues/914)): a document given as an object in the `fields` of `jira_write`, in the edits of `jira bulk edit --edits` or `jira_bulk_edit`, or as a mapping for a field that is not rich text was sent to Jira without being checked against the ADF schema. It is now refused before anything is written, naming the field. A valid one is sent as given. Because a field can already hold a document the schema refuses, the `fields` of `jira_write`, and a mapping for a field that is not rich text given to `jira_edit` or in the `custom_fields` of a document that `jira write` or `jira_write` writes back, may send that document back, and edit it without breaking the schema in a new way. Nothing else may: a raw bulk edit, a transition and a create refuse it, and a rich-text field named by `jira_edit`, `jira write --set-field` or a document's `custom_fields` is still validated in full.
- **An `attachment:` image is no longer sent as a broken external image** ([#915](https://github.com/rust-works/jiraiya/issues/915)): `jira create`, `confluence create`, `patch`, `push`, an interactive `edit`, an ADF body, a field value, a template body and the matching MCP tools sent `![a](attachment:a.png)` (in storage format, `<ri:url ri:value="attachment:a.png" />`) as an external image whose URL is `attachment:a.png`, which shows nothing. A write that does not embed attachments now refuses such an image before writing anything, naming it and saying what to do instead. So does `jira clone` of an issue whose description or rich-text field holds one. An image of this kind that content holds already may still be written back by a section edit, an interactive edit, a push, an ADF body, a `jira write --set-field`, `jira_edit` or `jira_write` field value, a template update and a re-anchor, so the content can be repaired; a bulk edit, a transition and anything that creates content refuse it even then. `attachment:` references are now embedded whatever the case of the scheme.
- **`--upload-images` reads percent-encoded image paths** ([#916](https://github.com/rust-works/jiraiya/issues/916)): `![s](my%20shot.png)` failed with `--upload-images` (MCP: `upload_images`), for Jira and Confluence, when the file is `my shot.png`, though `confluence push` accepted it. Both now read such a path the same way: a relative path that as written has an image extension and names something is taken as written; otherwise it is decoded once, and the decoded path is used if it is rooted, or has an image extension and names something. Every rule for local images applies to the path so read. So an encoded path that leads outside the directory, an encoded absolute path and a path that decodes to another extension are still refused, unless something there has the encoded name itself, ending in an image extension.
- **`confluence push` shows Windows image paths without the `\\?\` prefix** ([#929](https://github.com/rust-works/jiraiya/issues/929)): the refusal of a page that names two different local files with one attachment filename, and the errors of reading an image to hash it or of resolving the pushed directory again, show `C:\docs\img\a.png` rather than `\\?\C:\docs\img\a.png`. Only the messages change: the same resolved path is compared, read and uploaded.
- **`confluence push` and `--upload-images` read `?` and `#` in image paths alike** ([#936](https://github.com/rust-works/jiraiya/issues/936)): a local image
  path that names a file is taken as written, so a file named `shot#2.png` uploads
  from both. Only otherwise is a query or fragment dropped, so `shot.png?v=2`
  means `shot.png` to `--upload-images` too, which refused it. An encoded `%3F`
  or `%23` is part of a name, and every rule for what may be uploaded applies to
  the path so read. A target starting with `#` that ends like an image, or does
  so before a later `?` or `#` (`#fig.png`, `#/a/b.png`), is now read as a file
  and not an anchor: `--upload-images` sent it as written, and now fails when
  there is no such file ("does not exist", or "Cannot resolve" for an inline or
  stdin body).
- **Attachment images are matched and uploaded only as written** ([#937](https://github.com/rust-works/jiraiya/issues/937)): an `attachment:` reference is matched by the name the content holds, so one JFM writes with escapes, as `screenshot \(1\).png`, is found, and a title on it is dropped with a warning. `jira write` and `jira_write` with `--upload-images` no longer upload the images of a body section they do not write, such as that of a field the edit screen lacks.
- **`confluence move` reports why a space could not be read** ([#938](https://github.com/rust-works/jiraiya/issues/938)): when the lookup of a space's key failed for another reason than a missing scope (such as HTTP 403, 404 or 500), and the v1 read was then gone (`410 Gone`) or refused, the move reported the v1 read's answer. It now reports the failed space lookup, and still sends nothing when it needs both spaces. A move allowed into another space (`--allow-cross-space`, MCP `allow_cross_space`) warns of that failure, still reports the title, parent and ancestors of what moved, and now refuses content in the trash without sending the move. `confluence bulk move` (MCP `confluence_bulk_move`) reports it for its target too, and with `--allow-cross-space` no longer fails reading that target.
- **A task or decision in a raw Jira field document is sent with a `localId`** ([#939](https://github.com/rust-works/jiraiya/issues/939)): in an ADF document given as an object in the `fields` of `jira_write`, in the edits of `jira bulk edit --edits` or `jira_bulk_edit`, or as a mapping for a field that is not rich text, a task or decision list or item without a `localId` was sent without one, and Jira refused the write with an error that did not say why. It is now given `""`, as in a body, and a dry run shows it.
- **`*_to_file` results show Windows paths without the `\\?\` prefix** ([#940](https://github.com/rust-works/jiraiya/issues/940)): the `path` that `jira_read_to_file`, `confluence_read_to_file` and `confluence_blog_read_to_file` report reads `C:\docs\page.md` rather than `\\?\C:\docs\page.md`. It keeps the full form where the shorter one may not open the same file: a name ending in a dot or a space, a device's name (`NUL`, `CON` and the like), or a path of 260 UTF-16 units or more, which a program without long path support cannot open.
- **An image that shares its line with other text is no longer written as junk**
  ([#947](https://github.com/rust-works/jiraiya/issues/947)). An `attachment:`
  image that is embedded, an uploaded local image or a
  `![alt](){type=file id=…}` beside text, in a heading, a pipe table cell or a
  task item was sent as `!`, a link with no address and the braces as text. It
  is now written as an inline image (`mediaInline`), with a warning, and reads
  back as `:media-inline[]{…}`. A caption, which holds no image, gets the alt
  text of a file, `attachment:` or local image in it, with a warning, and
  nothing is uploaded for it. An `attachment:` image among text that nothing
  embeds, as in `jira create` or `confluence push`, is still sent as a link to
  `attachment:…`, now with a warning. Among text, a stray `![` no longer
  takes a later link or image for its own. An image on a line of its own is now also
  embedded, or uploaded, where a space sets off its `{…}` or its alt text holds
  a link, as the conversion reads it.
- **Text in a caption that only looks like an image stays as it is**
  ([#947](https://github.com/rust-works/jiraiya/issues/947)). `![a](b)` in the
  text of a mention, placeholder or status in a caption was taken for an image
  and replaced by its alt text. A link on or around an image of
  a file in a caption is also kept, and shows its address where the image has
  no alt text.
- **A workflow that does not exist is reported as not found** ([#956](https://github.com/rust-works/jiraiya/issues/956)):
  `jira workflow show`, `export` and `capabilities` (and their MCP tools) failed with Jira's bare
  `HTTP 404`, and now name the workflow.
- **A workflow update that left issues behind is reported as failed** ([#957](https://github.com/rust-works/jiraiya/issues/957)):
  `jira workflow update` and `jira_workflow_update` reported success when Jira's task completed but
  could not move every issue to its new status.
- **`confluence download` no longer writes `download.log` through a symbolic link** ([#978](https://github.com/rust-works/jiraiya/issues/978)): the log was appended by opening the path directly, so a link left there sent the run's text to the file it pointed at. Every other file the command writes already replaced a link. The log now replaces one, and still appends to a log that is a regular file. An earlier log that holds text that is not UTF-8 is no longer discarded when the next run appends to it.
- **`jira workflow copy` says which transition screens the copy shares with the source** ([#981](https://github.com/rust-works/jiraiya/issues/981)): a copy keeps the source's transition screens by ID, so editing one changes both workflows. `copy` and `copy --dry-run` (MCP `jira_workflow_copy`, as `shared_screens`, `screens_note` and, in a dry run, `warnings`) now list each transition that shows a screen, or say there is none, and the user guide's "Writing workflows" gives the steps that separate them. The request sent is unchanged.
- **`confluence push` no longer rewrites a page each time when one file is shown as several block images** ([#988](https://github.com/rust-works/jiraiya/issues/988)):
  when the same file was two or more images on lines of their own, one sized (`{width=20}`) and one not, the push took the file as sized throughout, so the dimensions Confluence adds to the unsized one made the stored page differ from the pushed one, and every push wrote the page again. The images are now matched by their place among those of the file, as inline images are, so a second push changes nothing, while a changed size, or an image added or removed, is still a change.

### Security
- **`confluence download` does not follow a `manifest.json` link** ([#518](https://github.com/rust-works/jiraiya/issues/518)):
  a symbolic link in the output directory was read, and a target that was not a
  manifest was copied under `.backups/`. A `manifest.json` that is a link, or is
  not a regular file, now fails the command and the MCP tool before anything is
  requested.
- **`confluence push` uploads only image files that a page names** ([#896](https://github.com/rust-works/jiraiya/issues/896)): any regular file inside the pushed directory that a page named as an image was attached to the page, so a page written by someone else could publish a file such as `.env` that happened to sit in the folder. `push` (MCP: `confluence_push`) now applies the rules of `--upload-images`, and an image that breaks one fails the whole push, dry runs included, before anything is uploaded or written. These used to be uploaded and are now refused:
  - a file without one of the extensions `png`, `jpg`, `jpeg`, `gif`, `webp`, `svg`, `bmp`, `tif`, `tiff`, `ico`, `avif` or `heic`, such as `![spec](spec.pdf)`, a video, a text file, a file with no extension, or an image named `photo.jfif` or `photo.heif`;
  - a file over 25 MiB, including one an earlier push already attached;
  - an absolute path, including one to a file inside the pushed directory.
  Links such as `[spec](spec.pdf)` upload nothing, as before. To attach another kind of file or a larger one, use `confluence attachment upload`.
- **What is uploaded from a document is the file that was checked** ([#930](https://github.com/rust-works/jiraiya/issues/930)): with `--upload-images` (MCP `upload_images`) and in `confluence push`, an image replaced after it was checked was uploaded in its place, including a link leading outside the directory, or a directory replaced by one. Each image is now read from one file, opened where it was checked: a link put in the way since is refused. `--upload-images` sends what it read before asking to upload, and refuses an image once the body file's directory has been replaced by a link while the command runs. `push` refuses an image that no longer holds what it planned to upload, ending the push there, and running it again carries on. The 25 MiB limit holds on the bytes sent. `--upload-images` now holds all the new images of a body in memory until they are uploaded, where it streamed each from disk, so it needs as much memory as they total. A hard link, a file system mounted inside the directory, or a directory moved into the place of another is still not told apart from the files that were there.
- **`confluence push` reads the pages it walked** ([#935](https://github.com/rust-works/jiraiya/issues/935)): the `.md` files and `manifest.json` were checked and later read by path, so one replaced in between by a link, or below a directory replaced by one, could put the text of a file outside the pushed directory into a Confluence page. Each is now read from where the walk found it, and a link put in the way since ends the push before anything is sent (MCP `confluence_push` too). A page swapped for a link while the folder is still being walked can still be read from another file inside the pushed directory; one leading outside is refused. `manifest.json` is also no longer written once the pushed directory has been replaced by a link while the push runs; what the push wrote on Confluence by then is not recorded. A link put there in the instant between that check and the write is still followed. A push that fails or is cancelled now says when it could not write `manifest.json`, and names the pages it created and updated, where a cancelled one said they were recorded.

### CI/CD
- **The release workflow publishes the crate without rebuilding it** ([#857](https://github.com/rust-works/jiraiya/issues/857)): `publish-crates` runs `cargo publish --locked --no-verify`, so dependencies' build scripts and procedural macros no longer run in the job that can publish. The build of the package is the earlier `cargo publish --dry-run` check of the same commit.
- **The release workflow publishes to crates.io with Trusted Publishing** ([#858](https://github.com/rust-works/jiraiya/issues/858)): `publish-crates` exchanges its GitHub OIDC identity for a temporary token with `rust-lang/crates-io-auth-action`, instead of using the long-lived `CARGO_REGISTRY_TOKEN` secret. A crate owner must add the trusted publisher (repository `rust-works/jiraiya`, workflow `release.yml`) on crates.io before the next release.
- **Every CI job has a time limit** ([#917](https://github.com/rust-works/jiraiya/issues/917)): a hung test or step ran until GitHub's default of 360 minutes. Each job in every workflow now sets `timeout-minutes`, with room above its usual run time. Two local image path guards that no test would have missed, on a rooted path and on a Windows short name, now have tests.

### Documentation
- **`docs/why-jfm.md` says what jiraiya guarantees and what it does not** ([#872](https://github.com/rust-works/jiraiya/issues/872)): the comparison with other MCP servers, which had gone out of date, is removed, and so are the "lossless" and "correct by construction" claims, which were stronger than the code and its tests support.
- **ADRs are numbered without gaps** ([#893](https://github.com/rust-works/jiraiya/issues/893)): the decision records in `docs/adrs/` are now ADR-0000 to ADR-0011. Older issues, pull requests and releases use the previous numbers; [the ADR index](docs/adrs/README.md#renumbering) maps them.
- **Decision records match the code again** ([#898](https://github.com/rust-works/jiraiya/issues/898)): dated amendments to the ADRs on the schema validator, the catalogue cache, destructive commands and secrets record what has changed since each decision, factual slips are fixed, and [the secrets guide](docs/secret-commands.md) lists all five secrets jiraiya reads, the OAuth ones included.
- **Round-trip check for real ADF bodies**: `tests/jfm_corpus_round_trip_test.rs` round-trips a directory of saved bodies (`JIRAIYA_ROUND_TRIP_CORPUS`, ignored without it) and fails on any content change; `docs/why-jfm.md` reports the result for the test site.
- **The round-trip claim says what is tested**: `docs/why-jfm.md` and ADR-0008 now state the guarantee as unchanged-write content equality for every schema node, and a new schema-driven test (`tests/jfm_schema_round_trip_test.rs`) enforces it.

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

[Unreleased]: https://github.com/rust-works/jiraiya/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/rust-works/jiraiya/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/rust-works/jiraiya/releases/tag/v0.1.0
