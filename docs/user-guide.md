# User Guide

How to use `jiraiya` with Jira and Confluence. `jiraiya help-all` prints every
command and flag.

Related documents: [configuration](configuration.md) (credentials, profiles,
environment variables), the [JFM specification](specs/jfm.md) (the Markdown
format), the [MCP server](mcp.md), [troubleshooting](troubleshooting.md) and
[shell completion](shell-completion.md).

- [Common behaviour](#common-behaviour)
- [Authentication](#authentication)
- [Jira](#jira)
- [Confluence](#confluence)
- [Combined search](#combined-search)
- [Activity report](#activity-report)
- [Offline conversion](#offline-conversion)

## Common behaviour

### Input, output and the target site

- A command that takes a `[FILE]` reads standard input when the file is omitted
  or is `-`. `jira write` is the exception described under
  [updating fields alone](#updating-fields-alone).
- Listing commands accept `-o table|json|yaml|yamls|jsonl|csv|plain`. The
  default is `table`, except `confluence compare run`, which prints YAML. See
  [CSV and plain output](#csv-and-plain-output).
- `--instance <URL>` on `jira`, `confluence`, `search`, `activity` and
  `auth status` (or `JIRAIYA_INSTANCE`) changes the site for one command. It can
  go after `jira`/`confluence` or after the last subcommand. The credentials
  stay the same.
- `--profile <NAME>` selects a [credential profile](configuration.md#profiles).

### CSV and plain output

`-o csv` and `-o plain` write a command's rows as data, for spreadsheets and
shell pipelines:

```bash
jiraiya jira search --project PROJ -o csv > issues.csv
jiraiya confluence search --space ENG -o plain | cut -f1,5
jiraiya jira search --project PROJ -o plain | awk -F'\t' '$2 == "Done" {print $1}'
```

Both have the table's columns, in the table's order, and the same ones whatever
the data holds (see below), with these differences in the values:

- Values are whole. Where the table shortens one (a search excerpt, a worklog
  comment, a create field's allowed values, a date), `csv` and `plain` carry all
  of it, with timestamps as the site sends them. Attachment sizes are in bytes.
- A missing value is an empty field, where the table shows `-`. A mark such as
  `DEFAULT`, `SUBTASK` or `FAV` is `yes` or `no` (`DEFAULT` is empty where the
  site does not mark one).
- Lines that are not rows (the next page's cursor, "showing N of M", vote and
  watcher counts) go to stderr, so stdout holds only data.
- A note the table adds to a value, such as `[folder]`, `(disabled)` or
  `(can edit)`, is part of the value.

The columns do not depend on the data, so a position in `plain` means the same
from one run of a command to the next. These are there, empty where unused, even
when the table leaves them out: `DEFAULT` (priorities and resolutions on Server
and Data Center), `PARENT` (field options) and `VISIBLE TO` (worklogs).
Confluence search has `EXCERPT` too, which the table shows under each result,
and `search` has `URL` and `EXCERPT` (shown on indented lines under each result
in the table).
What a command is asked for does change the columns: `--fields` adds one for each
field. Such a column is headed by the field's name where a result has the field,
and otherwise by what you typed, so give `--fields` names, not IDs, to read it by
its header.

**`csv`** follows [RFC 4180](https://www.rfc-editor.org/rfc/rfc4180): a header
row, lines ending in CRLF, and double quotes (with quotes inside doubled) around
a field that holds a comma, a quote or a line break. A first header that starts
with `ID` is quoted too, as Excel would otherwise take the file for a SYLK file.
The output is UTF-8 without a byte order mark, and control characters other than
tab, CR and LF are removed.

Most values are written by other users of the site, and a spreadsheet runs a
cell that starts like a formula. Following OWASP's guidance on
[CSV injection](https://community.owasp.org/attacks/CSV_Injection), a field
(header names too) that starts with `=`, `+`, `-`, `@`, a tab, CR, LF or one of
the full-width `＝` `＋` `－` `＠` is written with a leading `'` and in quotes
(`=1+1` is written `"'=1+1"`). The one exception is a negative number such as
`-1` or `-2.5`, which a spreadsheet reads as that number. The `'` is part of the
value to a program reading the file: use `-o json` where it needs values
exactly. The protection assumes the file is read as comma-separated. Importing it
with another delimiter, such as the `;` some locales default to, can split a
field and expose a formula.

**`plain`** writes one line for each row, its values separated by tabs, with no
header, colour or truncation; an empty listing prints nothing. A tab or line
break inside a value becomes a space, and other control characters and the
[bidirectional controls](#text-from-the-site-in-your-terminal) are removed, so
text from the site cannot break a row or send escape sequences to your terminal.
Formulas are not neutralised, so open `csv`, not `plain`, in a spreadsheet. Split lines on single tabs, as `cut` and `awk -F'\t'` do: the shell's
`read` merges the tabs around an empty field.

Where the table view is not one table, the rows are as below. A single item is
what `jira project read`, `jira project role`, `jira workflow show`, `jira workflow-scheme show`, `jira screen show`, `jira sprint read`, `jira version show`, `jira filter
show`, `jira bulk status`, `confluence space get`, `confluence space create`,
`confluence space update`, `confluence folder get`, `confluence whiteboard get`,
`confluence database get`, `confluence smart-link get`,
`confluence status get`, `confluence task get` and `confluence long-task status`
show.

| Command                                                              | Rows and columns                                                                                                 |
|----------------------------------------------------------------------|------------------------------------------------------------------------------------------------------------------|
| A single item (see below)                                            | `FIELD`, `VALUE`: a row for each field, and for each entry of a list in it                                       |
| `jira search --count`, `jira filter share default`                   | The one value, as `COUNT` or `SCOPE`                                                                             |
| `jira rank`, `jira backlog add`, `jira board add`, `jira sprint add` | `ISSUE`, `OK`, `ERRORS`: a row for every issue                                                                   |
| `jira sprint close`                                                  | `ISSUE`, `NOW IN`: a row for each open issue (with `--dry-run`, `ISSUE`, `GROUP`: for every issue)               |
| `jira sprint swap`                                                   | `ID`, `NAME`: a row for each of the two sprints                                                                  |
| `jira sprint report`                                                 | A row for each issue; the summary is in `table` and the serialized formats only                                  |
| `jira comment list`, `confluence comment list` and `replies`         | A row for each comment, with its whole body                                                                      |
| `confluence comment audit`                                           | A row for each inline comment                                                                                    |
| `jira project schemes`                                               | `KIND`, `ISSUE TYPE`, `ID`, `NAME`: a row for each scheme, then for each issue type's workflow and screens       |
| `jira changelog`                                                     | `KEY`, `DATE`, `AUTHOR`, `FIELD`, `FROM`, `TO`: a row for each changed field                                                                        |
| `jira time-in-status`                                                | `KEY`, `CURRENT_STATUS`, `LEAD_TIME_SECONDS`, `CYCLE_TIME_SECONDS`, `STATUS`, `CATEGORY`, `DURATION`, `SECONDS`, `VISITS`, `CURRENT`: one row per issue and status |
| `jira board config`                                                  | The board's columns: `COLUMN`, `MIN`, `MAX`, `STATUSES`. The other settings are in `json` and `yaml`             |
| `jira board compare`                                                 | `RESULT`, `SETTING`, `BOARD`, `WITH`, `NOTE`: the outcome, each difference and each setting not compared         |
| `jira dev`                                                           | One table of every kind, named in `TYPE`: `pullrequest`, `branch`, `repository` and `commit`                     |
| `jira bulk transitions`                                              | `ISSUES`, `ID`, `NAME`, `TO STATUS`: a row for each transition of each workflow                                  |
| `confluence children --recursive`                                    | `ID`, `STATUS`, `TITLE`, `PARENT`: a row for each page, parents first                                            |
| `confluence compare run`                                             | `PATH`, `CHANGE`, `HEADING`, `SUMMARY`, `CURSOR`: a row for each changed section (`--detail summary` lists none) |

`jiraiya log` has [formats of its own](log.md).

### Text from the site in your terminal

Titles, names, comments and error messages are often written by other people, and
a terminal acts on the control characters in them: an escape sequence in a summary
could clear the screen, retitle the window or rewrite a question you are about to
answer. Text that jiraiya prints for you to read has these removed:

- every control character (C0, DEL and C1), except the tabs and line breaks of
  text that has several lines, such as a comment body or a diff. A carriage
  return becomes a line break;
- the Unicode bidirectional controls (`Bidi_Control`: U+061C, U+200E, U+200F,
  U+202A to U+202E and U+2066 to U+2069), which can show text in another order
  than it has. Hebrew, Arabic and other right-to-left text still reads in its own
  direction; only the extra direction hints are lost, and only on screen.

In a table cell, and in a title or name shown on a line of its own, a tab or line
break becomes a space. Other invisible characters, such as the joiners inside an
emoji, and letters that look like other letters are left as they are.

This covers `-o table` and the other views read on screen, `-o plain`,
confirmation questions, dry runs, progress, warning and error messages, logs on
stderr, `download.log`, the names of downloaded attachments and
`jiraiya log --output oneline`.

Data is left as it is, so that what you save or pipe is what the site holds.
Serialized output and documents printed on a terminal are written so that the
terminal does not act on them. By output:

| Output                                                                        | Control characters                                                          |
|-------------------------------------------------------------------------------|-----------------------------------------------------------------------------|
| `-o json` and `jsonl`, into a pipe or a file                                  | C0 escaped as JSON requires; DEL, C1 and bidirectional controls as-is       |
| `-o yaml` and `yamls`, and the YAML that writes report, into a pipe or a file | Escaped by YAML, except the bidirectional controls                          |
| `-o json`, `jsonl`, `yaml`, `yamls` and that YAML, printed on a terminal      | All escaped, DEL, C1 and bidirectional controls too, so it is the same data |
| `-o csv`                                                                      | Removed, except tab, CR and LF; bidirectional controls kept                 |
| JFM, ADF and storage format into a pipe or `--out-file`                       | As-is                                                                       |
| JFM and storage format printed on a terminal                                  | Removed, as in text read on screen, with a warning on stderr                |
| ADF printed on a terminal                                                     | As in a dry run: `\u` escapes, so it is the same JSON                       |
| Content of downloaded files, `manifest.json`, `meta.json`                     | As-is                                                                       |
| Names jiraiya gives downloaded attachments                                    | Removed, with the bidirectional controls; tab and line breaks spaced        |
| `download.log`                                                                | Removed, with the bidirectional controls; each entry on one line            |
| The request log file                                                          | As-is                                                                       |
| `jiraiya log --output json` and `full`                                        | As `-o json`, into a pipe or a file and on a terminal                       |
| MCP tool results and resources                                                | As-is: they go to a program, not a terminal                                 |

Two MCP results share their wording with the command line, so they are sanitised
too: the short name a dry run gives the target of a delete or removal, such as
`version 10001 (1.0)`, and `log_search` in its `oneline` format.

In a dry run, the JSON of a request or document shows DEL, C1 and bidirectional
characters as `\u` escapes rather than leaving them out, so it is still the JSON
that would be sent. In a view of labelled lines, such as `jira version show`, the
later lines of a long value are indented under it.

On a terminal, serialized output keeps its format: JSON writes each of the
characters as a `\u` escape, and YAML writes a string that holds a
bidirectional control between double quotes, with the same escape. A copy taken
from the screen therefore reads back as the same data.

A document, from `jira read`, `confluence read`, `blog read`, `template read` or
`convert`, is data into a pipe or a file and text to read on a terminal. Saved
with `--out-file`, redirected or piped, it holds exactly what the site holds, so
writing it back changes nothing. Printed on a terminal, ADF is the same JSON with
DEL, C1 and bidirectional characters as `\u` escapes, while JFM and storage
format have the characters removed and a warning on stderr says how many. A copy
taken from the screen then lacks them, so save or pipe a document you mean to
write back. A `--rendered` read is not such a document: it is a
[read-only view](#reading-a-page-as-it-shows), with these characters removed
wherever it goes.

### Keys, IDs and URLs

Wherever a command takes a Jira issue key, project key, or filter, board or
sprint ID, or a Confluence page, folder, blog post or space, it also takes the
address a browser shows for it, so a link can be pasted as it is:

| Argument                     | URL forms taken                                                                                                                                                                                                           |
|------------------------------|---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Issue key                    | `https://example.atlassian.net/browse/PROJ-123`; a board or search URL with `?selectedIssue=PROJ-123`; `.../issues/PROJ-123`                                                                                              |
| Page, folder or content ID   | `https://example.atlassian.net/wiki/spaces/SPACE/pages/123456/Title`; `.../pages/edit-v2/123456`; `.../folder/123456`; `.../whiteboard/123456`; `.../database/123456`; `.../embed/123456`; `viewpage.action?pageId=123456` |
| Blog post ID                 | `https://example.atlassian.net/wiki/spaces/SPACE/blog/2026/01/31/123456/Title`; `.../blog/edit-v2/123456`; `viewpage.action?pageId=123456`                                                                                |
| Page, folder or blog post ID | a tiny link, `https://example.atlassian.net/wiki/x/AbCd` (`/x/AbCd` on Server/Data Center)                                                                                                                                |
| Space key                    | `https://example.atlassian.net/wiki/spaces/SPACE`, or any page or blog post URL in it; `/display/SPACE/...`; `?spaceKey=SPACE`                                                                                            |
| Board ID                     | `https://example.atlassian.net/jira/software/projects/PROJ/boards/42` (and its `/backlog` and other views, except to `board delete`); `RapidBoard.jspa?rapidView=42`                                                      |
| Sprint ID                    | a board or sprint report URL with `?sprint=17`                                                                                                                                                                            |
| Filter ID                    | `https://example.atlassian.net/issues/?filter=10000`, or any URL with `?filter=`; `?filterId=` or `?requestId=` on a `.jspa` URL                                                                                          |
| Project key                  | `https://example.atlassian.net/jira/software/projects/PROJ`, or any board, queue or settings page under it; `/projects/PROJ`; `/browse/PROJ`; `/plugins/servlet/project-config/PROJ`; `?projectKey=PROJ` on a `.jspa` URL |

A comma-separated list of issue keys (`--issues`, `jira read`,
`jira changelog`), of projects (`jira user assignable --project`) or of spaces
(`confluence space list --keys`) may mix keys and URLs. In one, a comma after a
URL's query or fragment is refused unless another URL follows it, since it may
be the URL's own: write a comma in a URL as `%2C` (one in its path splits the
list as any other does), and where it separates two items, leave out the query
and fragment or give the key. A command that takes a page or a blog post ID
with `--blog` takes either kind of URL; one that takes only a page refuses a
blog post's URL, and the reverse.

A filter's URL names the saved filter alone: its other parameters, such as a
`jql=` edited but not saved, are not read, and `?filter=-4` and the other
negative numbers are Jira's built-in searches, which are refused. An issue's
`/browse/PROJ-123` URL is not taken for its project, while a URL with the
project in its path (`/projects/PROJ/issues/PROJ-123`) names that project,
except to [`jira project delete`](#managing-projects), which takes only the
project's own URL. In a share target of `jira filter create` or `jira filter
update`, the URL stands for the key: `--share project:<URL>`, or `--share
project:<URL>:ROLE` for one role. With a role, the URL cannot have a query or
fragment, and the role cannot hold `:`, `/`, `?` or `#`; give the key where one
does. Keys written in an input file, such as a document's frontmatter or a `jira
bulk create` file, are not read as URLs.

The key or ID is read from the URL on your machine. A tiny link is decoded
rather than followed, and no request goes to the URL's host. The URL must be
on the site the command uses (`--instance`, the profile or the configured
instance), compared by scheme, host and port, and for Server/Data Center by
the context path too. A URL for another site is refused before any request is
sent, so a key from one site is never used on another. A dry run refuses it
too, even one that could otherwise go on without reading the site; only without
usable credentials, with no site to compare, is the URL taken as its key:

```text
Error: `https://other.atlassian.net/browse/PROJ-1` is on https://other.atlassian.net, not on https://example.atlassian.net, the site this request goes to; nothing was sent. ...
```

A URL that names no key or ID of the kind wanted, such as a space's overview
given for a page, or a Server/Data Center `/display/SPACE/Title` link (which
names the page only by its title), is refused with the forms taken. Only text
that starts with `http://` or `https://` is read as a URL; anything else is
used as given, as before.

### Opening in the browser

`jira open`, `jira board open` and `confluence open` open an issue, a board, or
a page or blog post, in the web browser; `--web` on the read and search commands
opens what the command would have output:

```bash
jiraiya jira open PROJ-123
jiraiya jira board open 3                            # a board, by ID or URL
jiraiya confluence open 123456                       # a page or a blog post
jiraiya jira read PROJ-1 PROJ-2 --web                # one issue search for both
jiraiya jira search --project PROJ --status Open --web
jiraiya jira search --filter 10000 --web             # the saved filter's search
jiraiya confluence search --space SPACE --title Roadmap --web
jiraiya jira open PROJ-123 --print                   # print the URL instead
```

| Command                                                                           | Opens, under the instance URL                                                                |
|-----------------------------------------------------------------------------------|----------------------------------------------------------------------------------------------|
| `jira open KEY`, `jira read KEY --web`                                            | `/browse/KEY`                                                                                |
| `jira board open ID`                                                              | `/secure/RapidBoard.jspa?rapidView=ID`, which Jira Cloud redirects to the board              |
| `jira read KEY KEY... --web`                                                      | `/issues/?jql=...`, the issue search for `key in (...)`                                      |
| `jira search ... --web`                                                           | `/issues/?jql=...`, or `/issues/?filter=ID` for `--filter`                                   |
| `confluence open ID`, `confluence read ID --web`, `confluence blog read ID --web` | `/wiki/pages/viewpage.action?pageId=ID`, which Confluence redirects to the page or blog post |
| `confluence search ... --web`                                                     | `/wiki/search?cql=...`, the search for the CQL the command would run                         |

The URL is built from the site the command uses (`--instance`, the profile or
the configured instance), with the key, ID or query percent-encoded. No request
is sent, but the command needs credentials, as every Jira and Confluence command
does. With a personal access token, Confluence's two addresses are
`/pages/viewpage.action?pageId=ID` and `/dosearchsite.action?cql=...` (Server
and Data Center have no `/wiki`).

A board's page is at a different path for a team-managed project, a
company-managed one and a board of your own. `jira board open` opens the one
address Jira Cloud redirects from, so it does not read the board first; for the
ID of a board that does not exist, Jira shows that it was not found.

A board, page, blog post or filter ID must be a number. A URL over 8,000 bytes
(about 350 keys given to `jira read --web`) is refused, since Jira Cloud answers
a much longer one with an error. `--web` cannot be combined with the flags that shape
the output (`--out-file`, `--format`, `--fields`, `--version`, `--limit`, `-o`
and the like).

The URL is opened with `open` on macOS, `xdg-open` on Linux and the other Unix
systems, and the URL protocol handler (`rundll32 url.dll,FileProtocolHandler`)
on Windows, each run directly with the URL as its argument, never through a
shell. jiraiya waits up to three seconds for the opener to fail, then leaves it
running. The URL is printed to standard output instead:

- with `--print` (or its alias `--no-browser`);
- when there is no display to open it on: in an SSH session on macOS or
  Windows, and on Linux when neither `DISPLAY` nor `WAYLAND_DISPLAY` is set;
- when the opener fails, after a warning. The Windows handler does not report
  a failure; the message on standard error that a browser is being opened shows
  the URL there too.

### Limits

Commands fetch as many pages of results as `--limit` needs. `--limit 0` fetches
everything. When `search`, `jira search`, `jira board list`, `jira board issues`,
`jira sprint list`, `jira sprint issues`, `jira project list`, `jira label list`,
`confluence search`, `confluence group search` or `confluence property list` stops at the limit with more
results left, the table ends with a line saying so, and YAML or JSON output has
`has_more: true`.

| Command                                                                             | Default `--limit` |
|-------------------------------------------------------------------------------------|-------------------|
| `search`, `activity` (per section)                                                  | 25                |
| `jira search`, `jira board list`, `jira board issues`, `jira board backlog`         | 50                |
| `jira sprint list`, `jira sprint issues`, `jira project list`, `jira worklog list`  | 50                |
| `jira changelog` (entries per issue)                                                | 50                |
| `jira time-in-status --jql`                                                         | 50                |
| `jira filter list`, `jira dashboard list`, `jira epic progress`, `jira label list`  | 50                |
| `jira group search`, `jira group members`                                           | 50                |
| `jira workflow list`, `jira workflow-scheme list`, `jira screen list`               | 50                |
| `jira comment list`                                                                 | 0 (everything)    |
| `jira user search`, `jira user assignable`                                          | 25                |
| `confluence search`, `confluence user search`, `confluence group search`            | 25                |
| `confluence comment list`, `confluence comment replies`                             | 25                |
| `confluence history`                                                                | 20                |
| `confluence property list`                                                          | 50                |
| `confluence space list`, `confluence space pages`, `confluence attachment list`     | 25 per page       |
| `confluence template list`                                                         | 25 per page       |

The last four return one page of results and a `next_cursor` (1 to 250 for the
first three); pass it back with `--cursor` for the next page, or use
`--limit 0` for all of them.

### Commands that ask first

These commands ask for confirmation:

| Jira                       | Confluence                      |
|----------------------------|---------------------------------|
| `jira write`               | `confluence write`              |
| `jira patch`               | `confluence patch`              |
| `jira comment patch`       | `confluence blog patch`         |
| `jira delete`              | `confluence delete`             |
| `jira comment delete`      | `confluence comment delete`     |
| `jira worklog delete`      | `confluence comment reanchor`   |
| `jira version merge`       | `confluence label remove`       |
| `jira version delete`      | `confluence attachment delete`  |
| `jira component delete`    | `confluence watcher remove`     |
| `jira sprint delete`       | `confluence restriction revoke` |
| `jira sprint close`        | `confluence access set`         |
| `jira link remove`         | `confluence access revoke`      |
| `jira link remote delete`  | `confluence status clear`       |
| `jira label remove`        | `confluence archive`            |
| `jira watcher remove`      | `confluence bulk`               |
| `jira vote remove`         | `confluence push`               |
| `jira attachment delete`   | `confluence property delete`    |
| `jira move`                |                                 |
| `jira bulk transition`     |                                 |
| `jira bulk edit`           |                                 |
| `jira bulk create`         |                                 |
| `jira bulk delete`         |                                 |
| `jira filter delete`       |                                 |
| `jira filter share remove` |                                 |
| `jira project delete`      |                                 |
| `jira board delete`        |                                 |
| `jira form answer`         |                                 |
| `jira form submit`         |                                 |
| `jira form reopen`         |                                 |
| `jira archive`             |                                 |
| `jira unarchive`           |                                 |
| `jira export-archived`     |                                 |
| `jira project archive`     |                                 |
| `jira field create`        |                                 |
| `jira field update`        |                                 |
| `jira field trash`         |                                 |
| `jira field context`       |                                 |
| `jira field option add`    |                                 |
| `jira field option update` |                                 |
| `jira field option delete` |                                 |
| `jira field associate`     |                                 |
| `jira field scheme`        |                                 |

`jira form answer` asks only when saving would [overwrite or empty a Jira
field](#forms-and-jira-fields). `jira project restore` asks only for an
[archived project](#managing-projects).

Under `jira field context`, `update`, `delete`
and `remove-project` ask, and `create` and `add-project` ask only when the
projects would stop using the field's global context (`create --all-projects`
included). Under `jira field scheme`, `assign`, `set` and `remove-field` ask.
`jira field create` asks only when a custom field of that name exists, and
`jira field option add` only when a project picks from the context. See
[Creating and changing custom
fields](#creating-and-changing-custom-fields).

```text
Delete PROJ-123 (Fix login)? [y/N]
```

- Only `y` (in either case) goes ahead. Any other answer prints `Cancelled.`,
  changes nothing and exits successfully.
- Input that ends without an answer is an error, so a script, or a command that
  read its document from standard input, must pass `--force`.
- `--force` skips the question.
- `--dry-run` shows what would happen and changes nothing. It wins over
  `--force`. Every command that deletes, removes or revokes something reads it
  first, for the question and for `--dry-run` alike, names it
  (`Delete version 10001 (1.0)? [y/N]`, `Would delete comment 10001 on PROJ-123
  (by A User, 2026-11-01).`), and stops with an error, nothing deleted, when it
  does not exist or you cannot see it. So `jira version`, `component`,
  `comment`, `worklog`, `attachment`, `filter` and `sprint delete`,
  `jira link remove` and `link remote delete`, and `confluence comment` and
  `attachment delete` read the item (`jira version merge` reads both versions); `jira watcher remove` and
  `jira vote remove` read the issue's watchers or votes, and say so, removing
  nothing and asking nothing, when the user is not watching or you have not
  voted; `confluence comment delete` also refuses
  a comment of the other `--kind`, and
  [one that has replies](#comments-1). `jira bulk delete` reads the selected
  issues and their sub-tasks, and names any it cannot read. `confluence label remove` reads the labels
  and leaves out, naming them, those not on the page; `confluence watcher
  remove` and `confluence restriction revoke` read whether the watch or the
  restriction is there, and say so, removing nothing, when it is not.
  `jira delete` and `confluence delete` also check the sub-tasks or the status,
  and `confluence attachment delete` the status.
  `--force` without `--dry-run` skips these reads, as it skips the question,
  except that `jira project delete` always reads the project, to stop a delete
  of one that is archived or already in the trash (`jira project archive` and
  `restore` read it too), except that `jira archive --jql` always runs the
  query and says what it reaches, and except the status read of
  a Confluence delete, which stops a delete of what is already in the trash and
  says what a purge has to send, and the read of a label command's content that
  says what it is (a blog post, or a folder that is refused): `confluence
  delete`, `blog delete` and `attachment delete` always make the status read. `confluence comment delete` makes all its checks
  either way, and `confluence bulk` makes all its reads with or without
  `--force`.
  Dry runs of `jira write`, `confluence write` and `confluence comment
  reanchor` read from the site where there is something to check. So do dry
  runs of `jira move`, `jira bulk transition`, `jira bulk edit` and
  `jira bulk delete`, which run `--jql` and read the issue types, transitions,
  fields, statuses, components or versions they resolve names against (`jira
  move` also reads [what happens to
  sub-tasks](#moving-issues-and-bulk-changes)), and
  a dry run of `confluence restriction revoke` for a group, which looks the
  group up. `confluence status clear` and `confluence archive` read what they
  change with or without `--force`, dry run included, and after a `y` read it
  again, changing nothing if the [status](#page-statuses) or the
  [pages](#archiving-pages) changed while the question waited. A dry run of
  [`confluence bulk`](#bulk-changes-by-cql) runs the query. `confluence access
  set` and `access revoke` read in every case, `--force` included, to find what
  the ID is, and send nothing when there is nothing to change. The other commands
  in the table preview without calling the API.
  [`jira sprint close`](#closing-a-sprint) reads the sprint, its board and its
  issues whether or not it asks.
- After a `y` to one of these deletes, to `jira sprint close` or to one of the
  archive commands below, the target is read again, and nothing is deleted,
  closed or archived if it changed while the question waited: run the command
  again to be asked about it as it is. Of these, only an archive and a project
  moved to the trash can be undone.

  | Command                     | Refused after the `y` when this changed                                                       |
  |-----------------------------|-----------------------------------------------------------------------------------------------|
  | `jira delete`               | the key or summary, a sub-task's summary, or a sub-task was added                             |
  | `jira bulk delete`          | the key or summary of an issue or sub-task, or a sub-task was added                           |
  | `jira comment delete`       | the body                                                                                      |
  | `jira worklog delete`       | the time spent, start time or comment                                                         |
  | `jira version merge`        | either version's name, description or dates, or whether it is released or archived            |
  | `jira version delete`       | the name, description or dates, or whether it is released or archived                         |
  | `jira component delete`     | the name, description, lead or default assignee                                               |
  | `jira board delete`         | the name or type, or the sprints created on it, their names or states                         |
  | `jira sprint delete`        | the name, state, goal or dates                                                                |
  | `jira sprint close`         | the name, where the open issues would go, or which issues are open, completed or sub-tasks    |
  | `jira project delete`       | the key, name, description, lead, or whether it is in the trash                               |
  | `jira filter delete`        | the name, description or JQL                                                                  |
  | `jira archive --jql`        | how many issues Jira counts for the query, or, up to 1,000 matches, which issues they are     |
  | `jira project archive`      | the key, name, description, lead, or whether it is in the trash or archived                   |
  | `jira link remote delete`   | the title, URL, summary or relationship                                                       |
  | `confluence comment delete` | the body (resolving or reopening alone does not stop it; replies are as [below](#comments-1)) |

  What Jira computes, and what others add around an item (the issues of a
  version, component or sprint, a filter's shares), is not compared. A sub-task
  that is gone does not stop an issue delete. A Jira attachment cannot be
  changed, and an issue link cannot be edited. Page, blog post and attachment
  purges and draft discards have rules of their own, given with those commands.
  With `--force` nothing is asked, and there is nothing to compare. Atlassian
  offers no conditional delete here, so a change made between that last read and
  the delete is still not seen; a bulk delete runs as a task, later still.

`jira edit` and `confluence edit` ask through their
[editor menu](configuration.md#editor) instead. Other commands that change data,
such as transitions, sprint updates, page moves, uploads and setting a page's
status, do not ask. The MCP tools that delete, remove or revoke, and
`confluence_archive`, require [`confirm: true`](mcp.md#confirm-true).

### Exit status

`0` means success. A failed command exits with a non-zero status and prints the
reason to standard error; an invalid command line exits with `2`. A command
whose output is closed before it finishes, as in
`jiraiya jira search --project PROJ | head -1`, exits with `141`.

A create that exits non-zero may still have happened, when its [response was
lost or was a server or gateway
error](troubleshooting.md#a-create-whose-response-is-lost); the error then says
so and what to check. The same goes for some [writes that are not
creates](troubleshooting.md#writes-that-are-not-creates), such as `jira notify`.

## Authentication

```bash
jiraiya auth login                        # instance URL, email, API token
jiraiya auth login --auth-mode bearer     # instance URL, personal access token
jiraiya login                             # Cloud, in the browser (OAuth 2.0)
jiraiya auth status                       # sign in to Jira and show who you are
jiraiya auth status --service confluence
jiraiya auth logout
```

- **`login`** prompts for the values and saves them in
  `~/.jiraiya/settings.json`, in the active profile's `env` map or in the base
  one. It does not contact the site; run `auth status` afterwards. An OAuth
  login it replaces is [revoked](oauth.md#replacing-a-login). Create a
  Cloud API token at
  <https://id.atlassian.com/manage-profile/security/api-tokens>. For what login
  replaces and when it refuses, see
  [what login and logout change](configuration.md#what-login-and-logout-change).
- **`jiraiya login`** (without `auth`) signs in to Atlassian Cloud with OAuth 2.0
  in the browser, for an OAuth app you register once and keep the client ID and
  secret of. The tokens are kept in `settings.json` and refreshed on their own.
  It takes `--site`, `--scope`, `--port`, `--timeout` and `--no-browser`; see
  [signing in with OAuth](oauth.md) for the app, the scopes and what OAuth
  cannot do (`jira dev`, Server and Data Center).
- **`status`** calls the current-user endpoint of the chosen service with the
  credentials in effect, and fails if they are not accepted. For an OAuth login
  it first shows the site, the scopes, when the access token expires and whether
  it is refreshed automatically, never a token. It ends with the names of the
  [profiles](configuration.md#profiles) in `settings.json`, marking the selected
  one, also when the credentials are missing or refused.
- **`logout`** removes `ATLASSIAN_INSTANCE_URL`, `ATLASSIAN_EMAIL`,
  `ATLASSIAN_API_TOKEN` and `ATLASSIAN_PAT`, with the `_FILE`, `_COMMAND` and
  `_ENV` companions of those two secrets, from the active profile's `env` map (the
  base map when no profile is active). Other settings and other profiles are left
  alone. Variables exported in your shell stay set. An API token or a PAT is
  not revoked at Atlassian. An OAuth login is: its refresh token is revoked
  first (as far as Atlassian allows, see [oauth.md](oauth.md#what-is-not-verified)),
  and its tokens are removed with the rest, their companions too; the app's client ID and secret stay,
  as they are your own configuration. When the revocation cannot be done, logout
  says so and where to remove the app's access. The same command is
  `jiraiya logout`.

Environment variables take precedence over the settings file. For Server and
Data Center, and the limits of personal access token support, see
[configuration](configuration.md#server-and-data-center-personal-access-tokens).

## Jira

### Reading issues

```bash
jiraiya jira read PROJ-123                          # JFM to standard output
jiraiya jira read PROJ-123 --out-file issue.md
jiraiya jira read PROJ-123 --format adf             # the description as ADF JSON
jiraiya jira read PROJ-123 --fields "Due date,customfield_10016"
jiraiya jira read PROJ-123 --all-fields             # every field with a value
jiraiya jira read PROJ-1 PROJ-2 PROJ-3              # several issues (or PROJ-1,PROJ-2)
```

`--fields` takes field IDs or names. A document keys a custom field by its ID
rather than its name when the site has another field of that name. See
[reading custom fields](specs/jfm.md#reading-custom-fields).

Given several keys, `jira read` fetches them together with Jira Cloud's bulk
read, up to 100 issues per request. The JFM output is each issue's document in
turn, separated by a blank line; each frontmatter gives the issue's `key`.
`--format adf` gives a JSON array of `{key, adf}`, where `adf` is what reading
that one issue prints. `--fields`, `--all-fields` and `--out-file` apply to the
whole batch. A key that does not exist, or that you cannot see, does not stop
the others. The issues that were read are output, and the command then exits
non-zero with an error naming each such key; in ADF output the key also has a
`{key, error}` entry. A key in another case, an issue ID or a moved issue's old
key comes back under the issue's current key, in the place of the key asked for.
An issue asked for by two keys, such as its old key and its current one, is
output in the place of each. A key repeated exactly is read once.

Jira's bulk read does not say which old key an issue answers, and returns an
issue once however many of the keys name it. When that leaves it unclear, further
requests are made. With two or more moved issues, say, each old key is asked for
in a request of its own. Where a key was left out and nothing else came back for
it, as for a missing key or an old key beside the current one, the keys left out
are first asked for together, in one more request for each 100 keys that have any,
and one at a time only if that returns something. Nothing more is asked where
none of the 100 returned an issue.
Several keys need Jira Cloud; with a personal access token, read one issue at a
time. The `jira_read_many` MCP tool reads several issues in one call.

The frontmatter names the assignee and the reporter and gives each one's account
ID (`assignee_account_id`, `reporter_account_id`), the form `jira write
--assignee`, the watcher commands and `jira user get` take. Changing
`assignee_account_id` and writing the document back reassigns the issue, and
changing `reporter_account_id` sets its reporter, which needs Jira's Modify
Reporter permission. A changed `reporter` name alone is not looked up. A
user-valued custom field (a user picker) reads as the person's `name` and
`account_id`, or a list of them for a multi-user picker. Changing its
`account_id` sets it; a display name is never looked up. See
[writing a JIRA document back](specs/jfm.md#writing-a-jira-document-back) and
[setting user fields](specs/jfm.md#setting-user-fields).

### Writing issues

```bash
jiraiya jira write PROJ-123 issue.md --dry-run   # list what would change
jiraiya jira write PROJ-123 issue.md             # asks first
jiraiya jira write PROJ-123 issue.md --force
```

The body becomes the description, and every writable frontmatter field that
differs from the issue is sent too. The description is sent only when the body
differs from it in content, so writing back an unchanged read sends nothing
and the issue's history stays clean; an empty body leaves an issue with no
description without one. A key you remove is left alone. A changed or emptied
read-only value such as `status` produces a warning, and unknown keys are
rejected, as is a document whose `key` names another issue, or an issue on
another site. The document is compared with the issue as it is now. So that
this does not undo someone else's edit, the write is refused when a field it
would send has changed since `jira read` (the document's `digest:` lines record
what it held); `--overwrite-changed-fields` writes over it. A comment or a
transition does not count, and a document without a `digest` is written with a
warning. See [stale documents](specs/jfm.md#stale-documents). Changing the `parent:` line moves the
issue to another epic or parent, as [`jira link parent`](#links) does, and
emptying it (`parent: ''`) takes the issue out of its epic. A `--dry-run`
reads a new parent, and refuses one that does not exist or cannot hold the
issue. The full rules are in
[writing a Jira document back](specs/jfm.md#writing-a-jira-document-back).

`--format adf` writes a raw ADF document as the description. The issue is read
first here too, and a body equal to the description in content is not sent; with
nothing else to change, the command says `No writable changes for KEY; nothing
was sent.` If the issue cannot be read, a warning says so and the body is sent
anyway. `--dry-run` says what would happen to the description, or warns that it
could not compare it.

To read only one section of the description (or of a rich-text custom field or
`Environment` with `--field`), use `jira read --section`, as for
[a page](#reading-one-section). To change one section without rewriting the
rest, use `jira patch` (add `--field <FIELD>` to edit a rich-text field instead
of the description), as [`confluence patch`](#editing-one-section) edits a
page. Only the edited field (`description` or `--field`) is sent. Jira cannot
make an update conditional, so that field is read again just before the update,
and the edit is refused if it has changed since. A change made between that read
and the update is still overwritten. Putting back a section read earlier is also
[refused if that section has changed](#reading-one-section) since the read.

```bash
jiraiya jira patch PROJ-123 steps.md --section Steps --dry-run
jiraiya jira patch PROJ-123 ac.md --field "Acceptance Criteria" --section Criteria
jiraiya jira patch PROJ-123 --find "v1.2" --replace "v1.3" --all --force
```

#### Updating fields alone

With `--assignee`, `--reporter` or `--set-field` and no file, the description is
not touched and standard input is not read. Pass `-` as the file to read a
document from standard input as well, with `--force`, because the confirmation
cannot be asked then. `--no-content` says explicitly that no description is
wanted.

```bash
jiraiya jira write PROJ-123 --assignee ACCOUNT_ID
jiraiya jira write PROJ-123 --reporter ""
jiraiya jira write PROJ-123 --set-field "Story Points=5" --set-field "Due date=2027-01-31"
jiraiya jira write PROJ-123 --set-field "Labels=triage,backend" --dry-run
```

A description set this way (`--set-field 'Description=…'`) is sent only when it
differs from the issue's in content, as a body is; the other values are sent as
given.

`--assignee` and `--reporter` take an Atlassian account ID, which
[`jira user assignable --issue PROJ-123`](#users) (only the users Jira lets be
assigned the issue) or `jira user search` finds. `""` clears the field;
`--assignee -1` assigns automatically.

Every account ID jiraiya is given is checked before anything is sent. It must
have one of the forms Atlassian accounts use: a number, a colon and a UUID
(`123456:00000000-0000-0000-0000-000000000000`); 24 hexadecimal digits
(`0123456789abcdef01234567`); or `qm:` followed by a Jira Service Management
customer's ID. Anything else, such as a display name or an email address, is
refused with that description. The check covers `--assignee` and `--reporter`,
a document's account IDs and user fields, `--set-field` and `jira bulk edit`,
the watcher commands, `jira notify --user`, filter shares (`user:ID`,
`--user`) and `filter list --owner`, `jira user get` and
`jira user assignable --account-id`, Confluence's `watcher`, `restriction`
and `user get` (`--account-id`), and the MCP tools that take the same values. Only `--assignee` (MCP: `assignee`) also takes `-1`,
and `""` clears `--assignee` and `--reporter`. A user lookup (`user get`) does
not fail: each value that is not an account ID gets a record with an `error`,
and the others are looked up. With a personal access token (Server or Data
Center), where users have no account IDs, the watcher, filter-share, user,
`notify --user` and `transition execute --set-field` user values are user names
and are [not checked for a shape](#jira-server-and-data-center), and the
Confluence commands are refused for that reason before the check, apart from
Confluence's `watcher` and `user get`, which take a
[user name or key](#confluence-server-and-data-center) there; `jira write`,
which is refused there anyway, checks `--assignee` and `--reporter` first.

#### `--set-field`

`--set-field "NAME=VALUE"` sets one field and may be repeated. It works with
`jira write`, `jira create` and `jira transition execute`.

- **Name.** Everything before the first `=`, with surrounding spaces removed. It
  is a field ID (`customfield_10016`, `labels`) or the exact, case-sensitive
  field name. The field must be on the relevant screen: edit, create or
  transition. An unknown name fails and lists the fields that are; an ambiguous
  name lists the matching IDs. Giving one field twice is refused: the same name
  again, or its name and its ID, naming both.
- **Value.** Everything after the first `=`, taken as text exactly as written,
  so `'Description=# Heading'` sets a heading and `'Summary=Fix: the bug'` sets
  that summary. An empty value (`'Team='`) clears the field: it is sent as
  `null`, or as `[]` for a list field. The field's type decides how
  the text is read: a number field takes a number (`Story Points=5`), and the
  forms below cover lists, rich text and issue links. Check with `--dry-run`,
  and use a document for longer text.
- **Shape.** The value is sent in the form the field's type takes: option fields
  as `{"value": …}`, components and versions as `{"id": …}`, a parent or
  issue link as `{"key": …}`, a number as a number. A date field takes
  `YYYY-MM-DD`; a date-time field takes a date and time with a UTC offset
  (`2026-12-24T10:00+11:00`, or `Z`), sent as `2026-12-24T10:00:00.000+1100`.
  A value outside a field's listed options, a date in another form, and a label
  containing a space are rejected before the request.
- **Lists.** Array fields (labels, components, versions, multi-selects) take a
  YAML flow list or a comma-separated string: `Labels=a,b,c` and `Labels=[a, b, c]`
  are the same. `Labels=["a,b"]` keeps a comma inside one value. A decimal in a
  flow list must be quoted (`Fix versions=["2.10"]`): unquoted, it is read as a
  number (`2.1`) and refused. Other spellings, such as `0x10`, `+5` and `True`,
  are taken as written; see
  [quoting numbers](specs/jfm.md#quoting-numbers-in-field-values). The value
  **replaces** the field; `Labels=[]` empties it. To add or remove single
  labels, use [`jira label`](#labels-components-and-versions).
- **Rich text.** Rich-text fields, including `Description`, take JFM Markdown.
  A value that is a YAML mapping with `type: doc` is sent as a raw ADF document.
  It is checked against the ADF schema first and refused when it breaks it, as
  a document given to any other field or in the file of
  `jira bulk edit --edits` is. In each, a task or decision list or item without a
  `localId` is sent with `""`, as in a body, since Jira refuses one without.
  `jira write` sets `Description` this way only without a document (no file, or
  `--no-content`): a document's body is the description, so giving both is an
  error.
  `jira create` sets `Description` this way only when the document body is
  empty: the body is the description, so giving both is an error.
- **Summary.** `jira create --set-field 'Summary=...'` gives the summary without
  `--summary`, and overrides a document's `summary:` with a warning. Giving it
  together with `--summary` is an error, as both are explicit.
- **Issue links.** A parent or issue-link field takes an issue key (a parent's
  URL is refused), or a YAML mapping: `{key: PROJ-1}`, or `{id: '10001'}` alone. A mapping that has a
  `key` is sent as that key, whatever else it holds.
- **Version pickers.** A single version picker takes a version's name or ID
  (`'Target version=2.0'`). The name is looked up among the versions the screen
  offers, exactly and then in any case, and the version is sent as
  `{"id": …}`. A name the screen does not list is refused before the request.
  See [setting version pickers](specs/jfm.md#setting-version-pickers).
- **Components and versions.** Components, Fix versions, Affects versions and
  multi-version pickers take a list of names or IDs, each looked up the same way
  (`'Fix versions=1.0,2.0'`). An ID the screen does not list, as an archived
  version's may not be, must be one of the project's. An edit can keep an
  [archived version](specs/jfm.md#archived-versions) in Fix versions or Affects
  versions, naming it or giving its ID, but cannot add or remove one. See
  [setting components and versions](specs/jfm.md#setting-components-and-versions).
- **Users.** A user-valued custom field takes an account ID:
  `Reviewer=123456:00000000-0000-0000-0000-00000000000a`. A multi-user field
  takes several, comma-separated or as a list, and replaces the field's users.
  A display name is refused, never looked up; `jira user search` finds the ID.
  See [setting user fields](specs/jfm.md#setting-user-fields). On Jira Server
  and Data Center, `transition execute` takes [user
  names](#jira-server-and-data-center) instead.
- **Time tracking.** Time tracking takes a mapping with `originalEstimate` and/or
  `remainingEstimate` (or `original_estimate` / `remaining_estimate`):
  `'Time tracking={originalEstimate: 2h, remainingEstimate: 1h}'`. An empty
  value clears both estimates, and `null` or `""` for one key clears that
  estimate alone. Read-only keys returned on read (`timeSpent`, `*Seconds`) are
  ignored alongside an estimate.
- **Cascading selects.** A cascading select takes a parent option string
  (`'Region=Europe'`), a mapping with `value` and optional `child`
  (`'Region={value: Europe, child: France}'` or
  `'Region={value: Europe, child: {value: France}}'`), or option IDs
  (`'Region={id: "10100", child: {id: "10101"}}'`). Omitting `child` (or
  `child: null`) keeps the parent with no child; an empty value clears the
  field. Values and IDs are checked against the screen's allowed options and
  children before the request.
- **Sprints.** The Sprint field takes a positive numeric sprint ID
  (`'Sprint=42'`), or a sprint object / read sprint list with an active or
  future sprint, and sends it as an integer; an empty value (or `[]`) sends
  `null` to clear it. Use `jira sprint list` to find sprint IDs, or
  [`jira sprint add`](#boards-and-sprints) to move multiple issues at once.
- **Teams.** Jira's Team field takes a team's ID
  (`'Team=00000000-0000-4000-8000-000000000000'`) or its whole name
  (`'Team=Platform'`), and sends the ID, in lower case; an empty value clears
  it. A name is looked up among the values Jira suggests for the field, which
  needs no scope beyond `read:jira-work`: an exact match first, then one in any
  case. It is refused when no suggested team has it, or more than one does,
  naming the teams and their IDs. Jira documents that it suggests 15 values by
  default and 50 at most, and does not say what it leaves out, so a name is also
  refused, even one listed once, when Jira suggests exactly 15 teams for it, or
  50 or more. A team created minutes ago may not be suggested yet, a second team
  of a name included: until it is, the name can still pick the older one. The ID is the sure form; `jira jql suggest
  'cf[<number>]' TEXT` (the number of the field's `customfield_` ID) lists
  teams. An ID is not checked before the request, and Jira refuses one it does
  not know, so a dry run accepts it.
  - **Documents.** A `custom_fields:` entry takes the same, or the mapping a
    read gives, whose `id` decides: to change the team, edit the `id` or replace
    the entry with a name. A create from a document,
    [`jira clone`](#cloning-issues) and a document write all send the team, so
    writing a document read earlier sets back the team it holds, over a change
    or clearing made since. An emptied `Team:` entry clears the team, and a
    document without the entry leaves it alone. When the document's `instance`
    is another site, a team given by ID is skipped with a warning, as the site
    may be of another organisation; a name is looked up on the site written to.
  - **`--set-field Team=`** clears the team on `jira write`, over a document's
    entry. On `jira create` and `jira clone` it leaves the new issue without
    one, over the document's or the copied team.
  - **Sub-tasks** have their parent's team. Jira refuses an edit of a sub-task's
    team, so remove a `Team:` entry that differs from the parent's before
    writing a sub-task's document. On a create it takes any value and ignores
    it, which is warned of when the value was asked for.
  - `jira move --field` takes the ID only, and `jira bulk edit` cannot set a
    team, as Jira's bulk edit has no entry for one.
- **Other types.** The assignee and reporter, attachments and other
  structured fields cannot be set this way, and are refused before the request;
  use `--assignee`, `--reporter` or `jira attachment upload`.

`--set-field` overrides a document's value for the same field (a
`custom_fields:` entry, body section or frontmatter key such as `labels`),
whether the two give its name or its ID. A `warning:` names the value that was
not applied: from `jira create` for any value but an empty one, from `jira write`
for one that differs from the issue's, and not from
[`jira clone`](#cloning-issues). A create dry run without credentials cannot
match a name with an ID, so it warns only where the two are spelled alike (a
frontmatter key in any letter case). `--set-field` needs `--format jfm`.

### Editing in your editor

```bash
jiraiya jira edit PROJ-123
```

Fetches the issue, opens it in your editor and offers to accept, show, edit or
quit. Only what you changed is sent: respelling the description's markdown is
not a change. When someone else changed one of those fields while the editor
was open, nothing is written; `--overwrite-changed-fields` writes over it. See
[editor](configuration.md#editor) for the editor variables and
what happens to the file when a change fails or is applied only in part.

`![alt](attachment:<id or filename>)` typed into the description embeds an
attachment of the issue. With `--upload-images`, an image given by a local path
is uploaded and embedded, after you are asked. The path is relative to the
directory of the document being edited, which `edit` prints: copy the image
there first (`![shot](shot.png)`), since that directory is deleted, with
everything in it, when the session ends. `confluence edit` and
`confluence blog edit` do the same with the attachments of the page or blog
post. Nothing is uploaded for a change that would be refused.

### Editing without notifying

```bash
jiraiya jira write PROJ-123 issue.md --no-notify
jiraiya jira edit PROJ-123 --no-notify
jiraiya jira comment edit PROJ-123 10010 revised.md --no-notify
```

`--no-notify` (MCP: `notify_users: false` on `jira_write`, `jira_edit` and
`jira_comment_edit`) asks Jira not to email the issue's watchers about the
edit, by sending `notifyUsers=false`. It is a request that Jira does not have to
honour, and holding the permissions below has not been shown to guarantee it:

- For an issue edit, Atlassian documents that suppressing the email needs the
  Administer Jira or Administer Projects permission, and that without it the
  flag is ignored: the edit is made and the watchers are emailed. An ignored
  flag does not show in Jira's answer.
- Users also report Jira refusing such an edit with HTTP 403, `To discard the
  user notification either admin or project admin permissions are required.`
  jiraiya shows that message and does not send the edit again without the flag.
- For a comment edit, Atlassian documents no permission either way.

jiraiya has been tried only with an administrator's account, and whether an
email was withheld has not been checked. To see which permissions you hold:

```bash
jiraiya jira permissions --project PROJ --permission ADMINISTER,ADMINISTER_PROJECTS
```

The confirmation and `--dry-run` of `jira write` say when the flag is set.

It covers the edit alone. Images that `--upload-images` (MCP: `upload_images`)
attaches are added by requests of their own, which do not carry it and which
Jira may email watchers about. They are attached before the edit, and stay if
you then answer no. To withhold what you can, attach nothing with the edit.

What it does to the notification of a mention in the
text, or to automation rules, has not been checked. `jira patch` and `jira
comment patch` do not take it.

### Searching

```bash
jiraiya jira search --jql 'project = PROJ AND status = "In Progress" ORDER BY created DESC'
jiraiya jira search --project PROJ --status "In Progress"
jiraiya jira search --assignee "Alice Smith" --limit 0 -o json
jiraiya jira search --project PROJ --fields "Due date,parent,Story Points"
jiraiya jira search --project PROJ --count            # a count, nothing fetched
```

`--project`, `--assignee` and `--status` are combined with `AND` and sent as
literal values. `--jql` is sent as written, and cannot be combined with them:
put those conditions in the query. `--filter <ID>` reads a [saved
filter](#saved-filters) and runs its JQL; it cannot be combined with the other
four, and an ID that does not exist or is not shared with you is an error. At
least one of the five is required. [`jira project statuses`](#projects) lists a
project's status names. The table shows key, status, assignee and summary. When
the limit cuts the results short, `total` in YAML or JSON output is Jira's
count of every match (approximate on Jira Cloud), and the table says how many it
shows of how many; otherwise `total` is the number of issues returned. For
`jira board issues` and `jira sprint issues` with a Server or Data Center
personal access token, `total` is the count Jira reports; on Jira Cloud their
API reports no count, so `total` is the number returned and `has_more` (and the
table's closing line) says when the limit cut the listing.
For `jira board list`, `jira sprint list` and `jira project list` it is the
count Jira reports when the limit cuts the list (the number returned if Jira
reports none), and otherwise the number returned, which is then every match.

`--fields` adds fields to every issue, without reading each one: the table gets
a column per field, and YAML or JSON lists them under each issue's
`custom_fields` with their ID, name and raw value. It takes field IDs or names,
like `jira read --fields`, and also works on `jira board issues` and
`jira sprint issues`. A name that matches no field, or several, is an error.

`--count` prints how many issues match instead of listing them. On Jira Cloud
it is an estimate, and Jira refuses a query with no restriction here, such as a
bare `ORDER BY created`. On Server and Data Center it is the exact count.

On Jira Cloud the query is checked before it is searched or counted
(`POST /rest/api/3/jql/parse?validation=strict`), so a query that names an
unknown field, project or value, or an issue key or sprint that does not exist,
is an error with Jira's message:

```text
Error: Jira rejected the JQL query: Field 'bogus' does not exist or you do not have permission to view it.
```

Jira's search itself answers such a query with no issues (and a count of 0),
and a query like `project = PROJ OR bogus = 1` with the unknown clause dropped.
The check costs one more request per search. A user or label that matches
nothing is not an error: this check does not report it
([`jira jql check`](#writing-jql) warns of such a user). If the check itself
fails, the search runs as before, with a warning. `jira bulk --jql` and the MCP
`jira_search` and bulk tools check their query the same way. Server and Data
Center have no parse endpoint, so there the query is sent as before; their
search validates it itself (`validateQuery`, on by default), and answers an
unknown name with an error.

### Entity properties

```bash
jiraiya jira property list --issue PROJ-123
jiraiya jira property get --issue PROJ-123 my.app.meta
jiraiya jira property set --project PROJ my.app.config --value '{"enabled":true}'
jiraiya jira property set --comment 10001 my.app.tag --file value.json --dry-run
jiraiya jira property delete --user me my.app.pref --force
```

`jira property` lists, reads, sets, and deletes Jira entity properties on an
issue (`--issue`), project (`--project`), comment (`--comment`), or user
(`--user`). `--issue` and `--project` also accept a pasted Jira URL.
`--user me` resolves the authenticated user's account ID on Jira Cloud (user
properties are Cloud-only).

`property set` takes valid JSON via `--value` or `--file` (`-` reads standard
input); plain strings must be JSON-quoted (for example `'"hello"'`). Pass
`--dry-run` to preview the `PUT` path and payload without writing.
`property delete` prompts for confirmation unless `--force` is passed, and
supports `--dry-run`.

### Forms

```bash
jiraiya jira form list PROJ-123
jiraiya jira form get PROJ-123 FORM_ID
jiraiya jira form answer PROJ-123 FORM_ID --answer summary="Laptop" --answer urgency=High --dry-run
jiraiya jira form answer PROJ-123 FORM_ID --answer 'platforms=macOS' --answer 'platforms=Linux' \
  --other 'reason=Replacing a broken one'
jiraiya jira form submit PROJ-123 FORM_ID
jiraiya jira form reopen PROJ-123 FORM_ID
```

`jira form` works with the forms attached to an issue (Jira Forms, formerly
ProForma), a Jira Cloud feature. Atlassian's Forms API documentation says it
covers every edition of Jira Cloud (in business projects, the "advanced forms"
only). It reads and answers forms that are already on
the issue; adding a form to an issue and editing form templates are done in
Jira. The MCP tools are `jira_form_list`, `jira_form_get`, `jira_form_answer`,
`jira_form_submit` and `jira_form_reopen`.

`answer` names each question by its ID, key or label, as `get` shows them:

| Question                        | Value                                                           |
|---------------------------------|-----------------------------------------------------------------|
| Text, email, URL                | The text                                                        |
| Paragraph                       | Markdown (JFM)                                                  |
| Number                          | A number                                                        |
| Date, time, date and time       | `YYYY-MM-DD`, `HH:MM`, `YYYY-MM-DD HH:MM`                       |
| Dropdown, radio buttons         | A choice's label or ID                                          |
| Multiselect, checkboxes         | One `--answer` per choice                                       |
| Cascading dropdown              | One `--answer` per level, from the top                          |
| User, users                     | An account ID (`jira user search`) or `me`, one `--answer` each |
| A choice with an "other" option | `--other QUESTION=TEXT`                                         |
| Attachment, Assets object       | Not supported: answer in Jira                                   |

An empty value (`--answer date=`) or a blank paragraph clears an answer.
Questions you do not name keep their answers. In the MCP tool, `answers` is an
object from question to a string, number or array, and `other` an object from
question to text.

`--other` alone on a multiselect or checkboxes adds "other" to the choices
already made. On a dropdown or radio buttons it replaces the choice. Choosing
the "other" choice again with `--answer` keeps the text it had.

The checks are jiraiya's own, because Jira saves a choice the question does not
have, two choices for a single-choice question and an account ID nobody has
without complaint, and lets the answers of a submitted or locked form be
changed. jiraiya refuses all of these, so reopen a form before changing it.
Where a question's choices cannot be listed, its values are sent unchecked,
with a warning.

#### Forms and Jira fields

A question can be linked to a Jira field, which `get` names, along with what
the field holds where that differs from the answer. Know this before answering:

- Saving **any** answer writes **every** answer the form holds for a linked
  question to its field, including over an edit made to the field since, and
  including an empty answer left by a submit or by clearing. A question never
  answered is not written.
- Saving an answer to a linked question changes the issue at once, before the
  form is submitted, and clearing it empties the field.
- `answer` shows what each field it writes holds before the save. It asks first
  (`--force` skips the question; the MCP tool needs
  `allow_field_overwrite: true`) where the save would:
  - overwrite the field of a question you did not name;
  - empty a field that holds something;
  - change a field edited since the form was answered, whether you send the old
    answer again or a new one;
  - write to a field whose value Jira did not say, as for an Assets question
    whose field reports none.
- A first answer to a question replaces what its field holds without asking.
  The preview and the result show what that was.
- Submitting takes what each linked field holds then as the question's answer.
- When a linked field refuses a value, Jira reports an error but can keep the
  answer in the form; read the form back with `get`.

#### Submitting and reopening

`submit` and `reopen` ask first (`--force`; MCP `confirm: true`), and both have
`--dry-run`. Jira validates the answers when a form is submitted. A form can be
set to **lock** on submit, after which only a project admin can reopen it, and
to attach a **PDF** of itself to the issue, which reopening does not remove.
The dry run says which of these apply. Saving answers cannot be undone: Jira
keeps no earlier answers. If the form or a linked field changes while `answer`,
`submit` or `reopen` waits at its question, nothing is sent.

When a save, submit or reopen gets no response, or HTTP 500, 502 or 504, the
error says that it **may** have been done; after a success whose response
cannot be read, it says that it was. Read the form back with `get` before
trying again.

In a Service Management project a form can be **external**, so that customers
read it in the portal; `get` shows this and `answer` and `submit` warn of it.

### Picking issues

`jira pick` calls Jira Cloud's issue picker (`GET /rest/api/3/issue/picker`) to
suggest issues from partial text or a key, grouped into sections (such as
History Search and Current Search):

```bash
jiraiya jira pick "login bug"
jiraiya jira pick --project PROJ --jql 'status != Done' "auth"
jiraiya jira pick --exclude-issue PROJ-12 --no-subtasks
jiraiya jira pick -o yaml
```

Omit the query to see recent history suggestions. `--project` accepts a project
key (resolved to its numeric ID) or a numeric project ID. Jira Cloud only;
mirrors the `jira_pick` MCP tool.

### Writing JQL

```bash
jiraiya jira jql check 'project = PROJ AND assignee = nobody'   # errors and warnings, no search
jiraiya jira jql fields --search status        # fields a query can name, and their operators
jiraiya jira jql functions --search sprint     # functions it can call
jiraiya jira jql suggest status                # values for a field
jiraiya jira jql suggest labels back           # those matching "back"
```

`jql check` asks Jira's parser about a query without running it. It lists the
errors that `jira search` would refuse the query for, and Jira's warnings, which
a search does not report, such as one for a user that does not exist:

```text
SEVERITY  MESSAGE
--------  -----------------------------------------------------------
warning   The value 'nobody' does not exist for the field 'assignee'.
```

It exits non-zero when there is an error, and also when Jira cannot be asked.
Warnings alone do not make it fail. A syntax error names its line and character.
`-o json` or `-o yaml` gives `{query, valid, errors, warnings}`. A label that
nothing carries is neither an error nor a warning. Jira Cloud only.

`jql fields` lists each field as a query writes it (`FIELD`), the name Jira
shows for it, its type, the operators it takes, whether `ORDER BY` can name it
(`SORT`) and whether Jira says it has suggestions (`SUGGEST`). The names are
those of JQL; [`jira field list`](#fields) gives the field IDs that writing an
issue uses. `jql functions` lists the functions, and marks those that return a
list, for `in` and `not in`. `--search` keeps the rows containing the text, in
any case.

`jql suggest FIELD [TEXT]` lists values for a field, written as a query takes
them, quoted where they need to be. `FIELD` is a field as `jql fields` writes it
(`status`, `cf[10016]`, `'"Epic Status"'`), with or without its quotes. For a
field that holds people the value is an account ID (a user name on Server and
Data Center), shown beside the person's name. Jira Cloud gives 15 values at most
and does not say whether there are others, so narrow them with `TEXT`, which
Jira usually matches against the start of a value. There are no suggestions when
nothing matches `TEXT`, and for a field Jira does not know or one that offers
none.

### Saved filters

```bash
jiraiya jira filter list                         # every filter you can see
jiraiya jira filter list --name bugs             # names containing "bugs"; also --owner ACCOUNT_ID
jiraiya jira filter list --mine                  # or --favourite
jiraiya jira filter show 10000                   # name, owner, description, JQL, URL and shares
jiraiya jira filter create --name "Open bugs" --jql 'project = PROJ AND type = Bug' --favourite
jiraiya jira filter create --name "Team bugs" --jql 'type = Bug' --share project:PROJ --editor project:PROJ:Developers
jiraiya jira filter create --name "Team bugs" --jql 'type = Bug' --share group:NAME --dry-run   # creates nothing
jiraiya jira filter update 10000 --jql 'project = PROJ AND type = Bug ORDER BY priority'
jiraiya jira filter update 10000 --share project:PROJ --share group-id:GROUP_ID   # replaces every share
jiraiya jira filter update 10000 --private --no-editors   # removes every share and every editor
jiraiya jira filter favourite 10000              # or unfavourite
jiraiya jira filter delete 10000
jiraiya jira search --filter 10000
```

Sharing:

```bash
jiraiya jira filter share list 10000                                # share IDs and who they share with
jiraiya jira filter share add 10000 --share project:PROJ            # SPEC, as filter create takes it
jiraiya jira filter share add 10000 --editor project:PROJ:Developers
jiraiya jira filter share add 10000 --project PROJ                  # the whole project
jiraiya jira filter share add 10000 --project PROJ --role Developers
jiraiya jira filter share add 10000 --group-id GROUP_ID             # or --group NAME, --user ACCOUNT_ID
jiraiya jira filter share add 10000 --authenticated                 # every logged-in user; also --global
jiraiya jira filter share remove 10000 20002
jiraiya jira filter share list 10000 --edit                         # who else can edit it
jiraiya jira filter share add 10000 --project PROJ --role Developers --edit
jiraiya jira filter share remove 10000 20003 --edit
jiraiya jira filter share default                                   # your default for new filters and dashboards
jiraiya jira filter share default --set private                     # or authenticated, global
```

- `list` shows ID, name, owner, a `*` for your favourites, and JQL. `--mine`,
  `--favourite` and `--name`/`--owner` choose different lists and cannot be
  combined. `--owner` takes an account ID, which
  [`jira user search`](#users) finds.
- A filter name must be unique among your filters. A new filter gets your
  default share scope (`filter share default`) unless `create` names its
  shares; `filter share` changes who it is shared with afterwards.
- `--share` and `--editor` take a target as `SPEC`: `project:KEY` (a key or
  ID), `project:KEY:ROLE` (a role name, in any case, or ID), `group:NAME`,
  `group-id:ID`, `user:ACCOUNT_ID`, and for `--share` also `authenticated`
  (every logged-in user) or `global` (everyone). Repeat the flag for more. On
  `update` they replace the filter's current shares or editors; `--private`
  and `--no-editors` remove them all. To add one share and keep the rest, use
  `filter share add`.
- `create --dry-run` creates nothing. It reads Jira to check what a create
  would be refused for, and fails with every reason it finds: a blank name, one
  over 255 characters or one a filter of yours already has (compared exactly,
  case and spaces included); JQL Jira's parser rejects; a project or role that
  does not exist; a group you are not in; a role you are not in; a user that
  does not exist; `authenticated` or `global` shared along with another share;
  and an editor that is `authenticated` or `global`. What it cannot check it
  lists as `Not checked`: what it cannot read, whether the site allows `global`
  shares and, for an account without the "Share dashboards and filters"
  permission, whether Jira lets it set shares or editors. On Server and Data
  Center it checks only the name's form, the credentials and the JQL (with a
  search that returns no issues).
- `share add` takes exactly one target, as `--share SPEC` or `--editor SPEC`
  (the same as `--share SPEC --edit`), or with a flag for its kind:
  `--project` takes a key or ID, and `--role` a role name (in any case) or ID
  of that project. Sharing with `authenticated` or `global` replaces the
  filter's other shares, without asking; its editors are kept. Only the owner
  can
  change a filter's shares, sharing with a role needs you to be in that role,
  and a site can turn off group or public sharing; Jira's refusal is shown as
  it comes. `share add` prints the filter's shares afterwards. Jira answers
  some adds with success and adds nothing, as when an edit permission already
  lets the target see the filter; `share add` then says that no share was
  added. On Cloud, `share add --edit` for a target that can already edit the
  filter sends nothing and says so.
- Jira renumbers all of a filter's share IDs whenever one is added or
  removed, and answers a removal of an ID the filter does not have as if it
  worked. So `share remove` reads the current shares first, refuses an ID that
  is not among them, and names the share in its question. After you answer, it
  checks the ID still names that share before removing it. Run `share list`
  again for the current IDs.
- `show` lists the shares and the edit permissions, each with its ID.
- `--edit` makes `share list`, `share add` and `share remove` work on who can
  edit the filter instead of who can see it. An editor can also see the filter,
  and Jira then lists that target among the editors only: letting a project
  edit a filter shared with it replaces the share, and removing the edit
  permission later leaves the project with neither. Edit permissions go to a
  project, project role, group or user, not to every logged-in user or
  everyone.
- Jira has no request that adds or removes one edit permission, so `--edit`
  reads the filter's edit permissions and writes back the whole list with one
  added or removed. `share remove --edit` refuses an ID the filter does not
  have, and after you answer, checks it still names the same permission. If
  the filter has an edit permission jiraiya cannot write back (one for a
  project you cannot see), it changes nothing and says so.
- On Server and Data Center (a personal access token) a share carries both who
  can see the filter and whether they can edit it, and `share list` shows
  `view` and `edit` for each (the table marks a share that lets edit). `--edit` lists
  the shares that let edit, `share add --edit` adds a share that lets edit,
  and `share remove --edit` deletes that share, so the target can no longer
  see the filter either: share with them again to let them see it. Likewise
  `share remove` of a share that lets edit takes the edit with it. `--user`
  takes a user name, which is looked up for the key Jira needs; `--group-id`
  is refused (groups have only names there). `create` and `update` cannot set
  shares or editors there: Jira sets them one at a time.
- `update` changes only the fields given and keeps the others;
  `--description ""` clears the description. Only the owner can update a
  filter, and only the owner or a Jira administrator can delete one.

### Dashboards

```bash
jiraiya jira dashboard list                      # every dashboard you can see
jiraiya jira dashboard list --name sprint        # names containing "sprint"; also --owner ACCOUNT_ID
jiraiya jira dashboard list --mine               # or --favourite
jiraiya jira dashboard show 10000                # metadata, shares, editors and gadgets
jiraiya jira dashboard gadgets 10000             # gadgets on the dashboard as a table
```

- `list` shows ID, name, owner, a `*` for your favourites, and description.
  `--mine`, `--favourite` and `--name`/`--owner` choose different lists and
  cannot be combined. `--owner` takes an account ID, which
  [`jira user search`](#users) finds.
- `show` and `gadgets` accept a dashboard's web URL
  (`https://<site>/jira/dashboards/<id>` or
  `https://<site>/secure/Dashboard.jspa?selectPageId=<id>`) as well as its ID.
- Jira Cloud only.

### Creating issues

```bash
# Everything from flags; the file is the description
jiraiya jira create body.md --project PROJ --type Story --summary "Fix login"

# From a JFM document; flags override its frontmatter
jiraiya jira create issue.md
jiraiya jira create issue.md --summary "Fix login" --set-field "Story Points=3"

# From raw ADF
jiraiya jira create body.json --format adf --project PROJ --summary "Fix login"

# Preview
jiraiya jira create issue.md --dry-run
```

Prints the new issue key. Frontmatter is optional. The project and summary are
required, from flags or frontmatter (the project can also come from the prefix
of `key:`); the issue type defaults to `Task`. The `summary`, the `labels` and
the other text fields read as they are written, unquoted too: `summary: 2024` is
`2024`, `summary: 0x10` is `0x10`, and `labels: [2024, 0x10]` is `2024` and
`0x10`.

The frontmatter `instance` never chooses the site. A document whose `instance`
names another site than the one the issue is created on is refused when it
gives the `parent`, since an issue key names an issue only on its own site:
pass the parent with `--set-field parent=<KEY>` (the field's ID, which every
site has), or change or remove the `instance` and `parent` lines. Without a
parent from the document it is created, with a warning. A `--dry-run` without
credentials does not know the site, so it says that the `instance` was not
checked.

A document's `priority`, `assignee` (or `assignee_account_id`, which is used in
its place), `parent`, `labels`, `reporter_account_id` and custom fields are
applied, `key`, `status` and a `reporter` name alone produce a warning, and
unknown keys are rejected. The reporter is set only when the create screen has
the Reporter field, which needs the Modify Reporter permission; otherwise it is
skipped with a warning. So
a sub-task read with `jira read` is created again under its parent, and a
document from `jira read --all-fields` can be created again: its custom fields
that the create screen lacks, or that a document cannot express, are skipped with
a warning. A value is not put into another field that shares its name, and on
another site a value given only by a custom field ID is skipped. See
[creating from frontmatter](specs/jfm.md#creating-from-frontmatter), and
[projects](#projects) to find out which fields a project requires.

With credentials, `--dry-run` also refuses a type the project does not have, a
sub-task without a parent, a parent Jira would not take, and a field the create
screen requires that would be left empty (see
[creating from frontmatter](specs/jfm.md#creating-from-frontmatter)). The type
is named in any case.

### Cloning issues

```bash
# The clone gets "CLONE - " before the summary, and a Cloners link
jiraiya jira clone PROJ-123

# With the sub-tasks, the issue links and the attachments
jiraiya jira clone PROJ-123 --with-subtasks --with-links --with-attachments

# Into a project that wants another sub-task type and a field on each sub-task
jiraiya jira clone PROJ-123 --project OTHER --with-subtasks \
  --subtask-type "Sub-task" --set-field "Severity=High" --subtask-field "Severity=High"

# Into another project and type, keeping the summary, with a field changed
jiraiya jira clone PROJ-123 --project OTHER --type Bug --summary-prefix "" \
  --set-field "Story Points=3"

# Preview: the create requests, links and attachments
jiraiya jira clone PROJ-123 --with-subtasks --dry-run
```

A clone copies what the target's create screen accepts, the way a `jira read
--all-fields` document given to `jira create` is created: the description,
labels, priority, assignee, reporter (when the create screen has it, which
needs the Modify Reporter permission), the parent, and the custom fields. A
field the original has a value in, and that people set (it is on the
original's edit screen), but that the create screen lacks or that cannot be
set from a value (such as an app's custom field), is named in a
warning on standard error. Jira's own fields (created, updated, status, rank and
the like) are not copied and not reported. Time tracking estimates, cascading
selects and an active or future sprint are copied when the create screen has
them; closed-only sprint history is skipped with a warning, and logged
`timeSpent` without estimates is omitted.

- **Summary.** The original's, after `CLONE - ` (as in Jira's own clone).
  `--summary-prefix TEXT` changes the prefix, and `--summary-prefix ""` keeps
  the summary as it is; `--summary TEXT` replaces it.
- **Project, type and fields.** `--project` and `--type` default to the
  original's. The parent (an epic, or a sub-task's parent) is copied, unless
  `--project` moves the clone to another project. `--set-field NAME=VALUE`
  sets a field over the copied value, as on [`jira create`](#--set-field),
  without a warning that the copied value was replaced. A
  copied value the target rejects, such as a version another project does not
  have, stops the clone before anything is created and names the field: clear
  it with `--set-field "Fix versions="` to leave it out (of the sub-tasks'
  clones too). Components and versions are matched by name. An archived version
  the create screen leaves out is matched by its ID when the clone stays in the
  original's project; into another project it is matched by name like the rest.
  Jira takes no [archived version](specs/jfm.md#archived-versions) in the Fix
  versions or Affects versions of a new issue, so such a clone is refused until
  the field is set without it.
- **Links.** The clone *clones* the original (a `Cloners` link).
  `--with-links` makes each of the original's issue links again with the clone
  in its place, of the same type and in the same direction, except its own
  `Cloners` links: what the original was cloned from or into is not so of the
  clone. A link between two issues being cloned (the issue and a sub-task, or
  two sub-tasks) joins their clones instead, and is made once.
- **Attachments.** `--with-attachments` downloads each attachment to a
  temporary directory and uploads them to the clone. One that cannot be
  downloaded is listed under `failed:`; the others are still copied.
- **Sub-tasks.** `--with-subtasks` clones each sub-task under the clone,
  keeping its summary and, where the project has a sub-task type of that name,
  its type. Where it has none (a `Subtask` cloned into a project that calls it
  `Sub-task`), the clone takes the project's only sub-task type, and a warning
  says so; where there are several, the clone is refused until
  `--subtask-type` names one, which then applies to every sub-task's clone.
  `--subtask-field NAME=VALUE` sets a field on each sub-task's clone, over the
  copied value, as `--set-field` does on the clone, except that a description
  given this way replaces the copied ones; it cannot set the parent, project or
  type. `--with-links` and `--with-attachments` apply to the
  sub-tasks too; `--summary`, `--type` and `--set-field` do not, but a field
  `--set-field` clears is left out of them too (unless `--subtask-field` gives
  it).

Comments, worklogs, history, watchers, votes and remote (web) links are never
copied, and the clone starts in its workflow's first status.

Every issue is checked against its create screen before anything is created, as
is its type and parent: a clone that would be a sub-task (or an epic) cannot
take `--with-subtasks`; a sub-task cloned as a standard issue must drop the
parent it keeps (`--set-field parent=`); and a sub-task cloned into another
project needs a parent there (`--set-field parent=<KEY>`). A field a create
screen requires that a clone would leave empty stops the clone too: give it with
`--set-field` for the clone, or `--subtask-field` for the sub-tasks' clones.

Prints a YAML report: each clone's `original`, `key`, `self_url`, the `links`
made and the `attachments` copied. Jira has no transactions, so a failure
after the clone is created (a link, an attachment, a sub-task) does not undo
it or stop the rest: it is listed under `failed:`, and the command exits
non-zero. `--dry-run` prints `dry_run: true` and, for each clone, the `create`
request, the `links` and the `attachments`, with `<clone of PROJ-123>` for the
key it does not have yet; it reads the original and the create screens and
creates nothing.

### Assigning issues

```bash
jiraiya jira assign PROJ-123 me
jiraiya jira assign PROJ-123 "Alice Example"        # display name, any case
jiraiya jira assign PROJ-123 alice@example.com
jiraiya jira assign PROJ-123 123456:00000000-0000-0000-0000-000000000000
jiraiya jira assign PROJ-123 none                   # unassign
jiraiya jira assign PROJ-123 default                # the project's default assignee
jiraiya jira assign PROJ-123 "Alice Example" --dry-run
```

`jira assign` sets an issue's assignee with Jira's assign call
(`PUT /rest/api/3/issue/{key}/assignee`, with `{"accountId": …}`), which needs
the Assign Issues permission. A display name or email is
looked up among the users who can be assigned the issue, matched in full and
ignoring case, as a document's `assignee:` is (an app account that can be
assigned is found too). A name that matches nobody is refused, and one that
several users match is refused with each of them listed (name, email when Jira
shows it, and account ID): give their account ID instead. An email matches only
where Jira shows it to you; many users hide theirs. A value with the
[shape of an account ID](#updating-fields-alone) is sent as written. `me`,
`none` and `default` are keywords in any case; give someone whose name is one
of them by email or account ID. `default` leaves the choice to Jira, which uses
the project's default assignee (the project lead, or nobody).

`--dry-run` prints the request (`PUT` path and JSON body) without sending it.
It still looks up a name, email or `me`, but with an account ID, `none` or
`default` it makes no request, so it does not check that the issue exists. Like a
transition, it does not ask first. The MCP `jira_assign` tool takes `key`,
`user` and `dry_run`.

On Jira Server and Data Center (with a personal access token) the call is
`PUT /rest/api/2/issue/{key}/assignee` with the user name, `{"name": …}`
(`{"name": null}` for `none`, `{"name": "-1"}` for `default`), and the output
gives `user_name` where Cloud gives `account_id`. A display name, email or user
name is looked up among the users who can be assigned the issue
(`/rest/api/2/user/assignable/search`, with `issueKey`), matched in full and
ignoring case, and the match's user name is sent; when one user's user name is
the value given, that user is the match even if other users' display names or
emails read the same. Any other ambiguous name is refused with the candidates'
user names listed, and a match for which Jira sends no user name is refused
rather than sent empty. There is no shape to tell a user name from a display
name, so a value is always looked up and none is sent as written. `me`, `none`
and `default` are keywords there too, so a user whose user name is one of them
cannot be assigned by name with `jira assign`. `me` is the current user's user
name. These request shapes follow Atlassian's
Jira Server/Data Center REST reference and have not been checked against a
real instance ([#388](https://github.com/rust-works/jiraiya/issues/388)).

### Transitions

```bash
jiraiya jira transition list PROJ-123
jiraiya jira transition list PROJ-123 --include-fields   # screen fields, required flags, allowed values
jiraiya jira transition execute PROJ-123 "In Progress"   # name, any case
jiraiya jira transition execute PROJ-123 21              # or ID
jiraiya jira transition execute PROJ-123 Done \
  --resolution Done --set-field "Severity=High" --comment "Released in 1.4"
jiraiya jira transition execute PROJ-123 Done --comment "Note for admins" \
  --visibility-type role --visibility-value Administrators
jiraiya jira transition execute PROJ-123 Done --comment "Released" --dry-run
```

`transition list --include-fields` expands each transition's screen
(`expand=transitions.fields`) and shows its fields, `required` flags, schema
types and allowed values (and `operations` and `default_value` in `-o json`,
`-o yaml` and `-o jsonl`), sorted required-first; transitions without screen
fields still appear so every available transition stays visible. The MCP
`jira_transition_list` tool takes `include_fields: true` for the same data.

On an issue of a Service Management project a transition's comment is public,
and no restriction is known to change that: see [comments on a Service
Management project](#comments-on-a-service-management-project).

`transition execute --dry-run` (MCP `jira_transition` with `dry_run: true`)
prints the writes the command would send, in order, each with its `POST` path and
JSON body, and sends none. It makes the reads the command makes before its first
write, so it refuses a transition, field, resolution or comment that the command
refuses before writing, and gives the same warning of a comment customers may see. On a transition
without a screen the comment is its own request, listed after the transition, or
before it when restricted. It cannot tell whether Jira will accept the requests:
a workflow condition or validator, a required field, your permission to comment
and a restriction's role or group are checked only when they are sent, as the
output says.

`--resolution` and `--set-field` are resolved against the transition's screen,
before anything is sent. An unknown field name lists the fields the screen has,
and a resolution must be one the screen allows (matched ignoring case).
[`jira resolution list`](#priorities-and-resolutions) lists the resolution names.
A transition without a screen (`has_screen: false` in `transition list -o yaml`)
cannot set fields or a resolution: set them with `jira write --set-field` before
or after the transition.
`--comment` takes JFM Markdown. `--comment ""` adds no comment; one that is
otherwise [blank](#comments), such as spaces alone, is refused before anything
is sent. When the transition has a screen
(`has_screen: true`), the comment travels in the transition request, whatever
fields the screen shows, so Jira applies both or neither: if it refuses the
transition, the issue keeps its status and gets no comment. A transition
without a screen would drop a comment sent with it, so there the comment is
added as a separate comment after the transition, and the output names it.
The [comment visibility flags](#comments) (`--visibility-type` with
`--visibility-value` or `--visibility-id`) restrict that comment on either path,
and the output reports the restriction Jira applied. A restricted comment on a
transition without a screen is added just before the transition instead, so a
restriction Jira refuses (an unknown role, or one you are not in) fails before
the issue changes. Jira's answer to a transition does not include its comment,
so a restricted comment that travelled with the transition is looked up among
the issue's 100 newest comments afterwards (one by you, with the same text,
newer than the newest before); an unrestricted one is not looked up and the
output does not name it. A restriction Jira dropped or changed, or a comment
that cannot be found, is an error that says whether the issue was transitioned.

### Comments

```bash
jiraiya jira comment list PROJ-123
jiraiya jira comment read PROJ-123 10010
jiraiya jira comment read PROJ-123 10010 --section Notes --out-file notes.md
jiraiya jira comment add PROJ-123 comment.md
echo "Looks good" | jiraiya jira comment add PROJ-123
jiraiya jira comment add PROJ-123 body.json --format adf
jiraiya jira comment add PROJ-123 note.md \
  --visibility-type role --visibility-value Administrators
jiraiya jira comment add PROJ-123 note.md --dry-run
jiraiya jira comment add SUP-123 note.md --internal   # Service Management only
jiraiya jira comment edit PROJ-123 10010 revised.md
jiraiya jira comment edit PROJ-123 10010 revised.md \
  --visibility-type group --visibility-id 00000000-0000-0000-0000-000000000000
jiraiya jira comment edit PROJ-123 10010 revised.md --clear-visibility
jiraiya jira comment edit PROJ-123 10010 revised.md --no-notify   # see Editing without notifying
jiraiya jira comment patch PROJ-123 10010 notes.md --section Notes --dry-run
jiraiya jira comment patch PROJ-123 10010 --find "v1.2" --replace "v1.3" --force
jiraiya jira comment delete PROJ-123 10010
```

`add` and `edit` refuse a blank body, naming the file, before any request: one
with no content, or nothing but empty paragraphs, whitespace and line breaks.
`comment read` outputs one comment as JFM or `--format adf`, or one `--section`
of it as a marked section view; `comment patch` edits one section or replaces
text in place, keeping the comment's visibility restriction as it is and
refusing an edit that leaves the body blank.

`comment list` shows the IDs that `read`, `edit`, `patch` and `delete` take, and
the group or role a restricted comment is limited to. With `-o json` or
`-o yaml`, each comment also has its author's account ID (`author_account_id`).

It also shows Jira's `jsdPublic` where Jira gives it: `jsdPublic` in the
`table` view, the `JSD PUBLIC` column of `csv` and `plain`, and `jsd_public` in
the other formats and in the MCP `jira_comment` list. `false` is what Jira
reports for an internal comment of a Service Management request, so it shows
that Jira holds the comment as internal. **`true` does not mean that a customer can see
the comment**: Jira also gives it for a comment restricted to a group or role,
for a comment on an issue that is not a customer request, and in projects that
are not service projects. Whether a restricted comment shows in the portal has
not been checked. The updated comment `comment edit` prints (and
`jira_comment_edit` returns) has `jsd_public` too, read the same way.

`--visibility-type role|group` restricts a comment to a project role or a group
as it is added, or changes the restriction on `edit`; `edit --clear-visibility`
removes it, so everyone who can see the issue can read the comment, and an
`edit` with neither keeps the current one. Name the role or group
with `--visibility-value`, or give a group's ID with `--visibility-id`
(Atlassian prefers IDs for groups, since a group can be renamed; a role is
always given by name). `comment add` prints the new comment's ID and the
restriction Jira applied, and fails if Jira did not apply the one asked for (no
restriction, or a different group or role); `comment edit` likewise fails if
Jira's answer does not show the restriction asked for (missing, or a different
group or role) or still shows one asked to be removed.
Jira refuses a role you do not hold, and a group restriction when the site has
turned off group-level comment visibility.

`comment add --dry-run` prints the request (`POST` path and JSON body) that
would add the comment, and sends nothing. It reads the issue's project type,
and warns and refuses as the real call does.

#### Comments on a Service Management project

In a Jira Service Management project an ordinary comment is **public**: the
request's customers can see it. Before it adds a comment, jiraiya reads the
type of the issue's project (one more request).

What this section says about who sees a comment or a file was checked on a
Service Management project by what Jira's APIs report, **not by what a signed-in
customer sees** in the portal.

| Project type                                | An ordinary comment                                        |
|---------------------------------------------|------------------------------------------------------------|
| `service_desk` (Service Management)         | is added, with a warning that customers can see it         |
| `software`, `business`, `product_discovery` | is added                                                   |
| any other                                   | is added, with a warning that jiraiya does not know        |
| cannot be read                              | **is not added**: jiraiya does not send it without knowing |

This covers every way jiraiya adds a comment to an issue:

- `jira comment add`, also with `--dry-run`;
- `jira transition execute --comment`: when the project type cannot be read,
  neither the transition nor the comment is sent. `--dry-run` reads the type
  and warns in the same way, sending neither;
- [`jira link create --comment`](#links), also with `--dry-run`. It reads the
  projects of **both** linked issues, since Jira was seen to add the comment to
  the inward one and Atlassian describes it as added to the outward one, warns
  when either has customers, and sends nothing when either cannot be read;
- a [bulk edit](#moving-issues-and-bulk-changes) of the `comment` field with
  `--edits`, also with `--dry-run`, which reads the projects of all the
  selected issues;
- the MCP tools `jira_comment`, `jira_transition`, `jira_link_create` and
  `jira_bulk_edit`.

A `--visibility-type` restriction does not silence the warning: whether it
hides a comment from customers is not known, and Jira's API still marks a
restricted comment as public (`jsdPublic`).

`comment edit` and `comment patch` add no comment and are not checked. They do
not change whether a comment is internal: an internal comment stays internal
when it is edited, restricted or unrestricted, and customers can see the new
text of a public one.

After the `sd.public.comment` property was set or deleted with [`jira
property`](#entity-properties), Jira's APIs reported the same visibility as
before, so the property and `jsdPublic` can disagree. The portal was not
checked: do not rely on the property either way, neither to hide a comment nor
to tell whether it is hidden.

`comment edit --upload-images` (MCP `jira_comment_edit` with `upload_images`)
on an internal comment uploads the image as an attachment of the issue. The
comment stays internal, but **whether a customer can see the attached file is
not known**: Jira's APIs do not say, and the portal was not checked. Do not
upload anything a customer must not see; the same applies to a file added with
[`jira attachment upload`](#attachments). `comment add --internal` uploads
nothing.

For a note to the team only, add an **internal** comment:

```bash
echo "Customer is on the legacy plan." | jiraiya jira comment add SUP-123 --internal
```

`--internal` posts through the Service Management API's [create request
comment](https://developer.atlassian.com/cloud/jira/service-desk/rest/api-group-request/#api-rest-servicedeskapi-request-issueidorkey-comment-post)
operation with `public: false`, and only that way:

- **It never falls back to a public comment.** If Jira refuses the request (an
  issue that is not a customer request, such as one made with `jira create`, a
  missing permission or OAuth scope), nothing is posted. If Jira does not
  answer, or answers with a server error, the message says to check the issue
  before adding the comment again. If its answer does not say the comment is
  internal, the command fails, naming the comment to check; it deletes nothing.
- **The body is plain text**, since the operation takes a string rather than
  ADF: paragraphs, line breaks, bare URLs and `:emoji:` names. Headings, lists,
  bold text, code, mentions, links with their own text and anything else are
  refused before anything is sent.
- **Jira reads that string as wiki markup.** A `[~` mention and a macro such as
  `{code}` or `{color:red}` are refused. Other wiki markup is sent as written
  and Jira formats it: `*bold*`, `-struck-`, `_italic_`, `h1.` and `bq.` at the
  start of a paragraph, lines starting `#` or `||`, `[text|address]`, smilies
  such as `:)`, two backslashes as a line break, and `!name!` as an embedded
  file, which shows as missing when the issue has no such attachment. In JFM, a
  backslash keeps a character as text for jiraiya's Markdown and is not sent to
  Jira. jiraiya adds no wiki escapes, since Jira honours only some of them.
- It takes no visibility restriction, and is refused for an issue of a
  `software`, `business` or `product_discovery` project, which has no
  customers.
- It has no form on `transition execute`, `link create` or a bulk edit: make the
  change without the comment, then add the note with `comment add --internal`.
- With an OAuth login it needs a scope `jiraiya login` does not ask for: see
  [OAuth](oauth.md#jira-service-management-internal-comments).

### Notifications

```bash
echo "The release is ready for review." | \
  jiraiya jira notify PROJ-123 --subject "Release 1.2" --to reporter,assignee
jiraiya jira notify PROJ-123 note.md --subject "Heads up" \
  --user 123456:00000000-0000-0000-0000-000000000000 --group release-managers
jiraiya jira notify PROJ-123 note.md --subject "Heads up" --to watchers --dry-run
```

`jira notify` emails people about an issue without adding a comment, as
Jira's "share" does. The body is JFM, read from the file or from piped
standard input (`-` reads standard input even from a terminal): it is sent as
plain text and as HTML, both rendered from it, so neither shows JFM syntax. An
empty body, or no file from a terminal, sends only the subject. Name at least
one recipient: `--to` takes any of `reporter`,
`assignee`, `watchers` and `voters` (comma-separated), `--user` an account ID
(find one with `jira user search`) and `--group` a group name; both repeat.
A `--user` that is not an account ID is refused before anything is sent. On Jira
Server and Data Center `--user` takes a user name instead, which is left to Jira
to check.

Jira queues the email and reports no delivery result, so a success means only
that Jira accepted it. It skips recipients who may not see the issue, and it
leaves the sender out: a notification to yourself alone, or to a role the
issue has nobody in, fails with `No recipients were defined for notification`.
`--dry-run` prints the request (`POST` path and JSON body) and sends nothing.
It does not ask first: a notification deletes and changes nothing. The MCP
`jira_notify` tool takes the same options.

### Deleting issues

```bash
jiraiya jira delete PROJ-123 --dry-run
jiraiya jira delete PROJ-123             # asks first
jiraiya jira delete PROJ-123 --delete-subtasks
```

Jira refuses to delete an issue that has sub-tasks unless they are deleted with
it, which `--delete-subtasks` asks for. The question and the dry run name the
sub-tasks that would go with the issue. Without the flag, an issue with
sub-tasks stops the command (and its dry run) with an error that names them,
before anything is deleted. After a `y` the issue is read again, and nothing is
deleted if it has [changed](#commands-that-ask-first), such as by a sub-task
added meanwhile. `--force` on its own does not read the issue first,
so there Jira's refusal is reported with a hint to pass `--delete-subtasks`, and
`--force --delete-subtasks` reports `Deleted PROJ-123 and any sub-tasks.`

### Archiving issues

```bash
jiraiya jira archive PROJ-1 PROJ-2 --dry-run
jiraiya jira archive PROJ-1 PROJ-2                # asks first
jiraiya jira unarchive PROJ-1 PROJ-2
jiraiya jira archive --jql "project = PROJ AND updated < -2y" --dry-run
jiraiya jira archive --jql "project = PROJ AND updated < -2y" --wait
jiraiya jira archive-status 1010                  # a task's result
jiraiya jira export-archived --project PROJ --archived-after 2026-01-01 --archived-before 2026-06-30
```

An archived issue is hidden from search and boards until it is unarchived, and
its sub-tasks go with it. Jira offers archiving on its Premium and Enterprise
plans only, to Jira administrators, and Jira Cloud only is supported.
Atlassian marks these APIs experimental. **These commands are built from
Atlassian's published API description and have not been run against a site.**

- By key or ID, up to 1,000 issues are changed in one request. Jira answers
  with success even when it changed only some: the command prints how many it
  changed (sub-tasks included) and each reason for the rest with its keys, then
  exits non-zero.
- `archive --jql` archives up to 100,000 issues. It first prints how many Jira
  estimates the query matches, among those you can see, and the first ten, and
  refuses a query that is blank, unbounded or matches nothing. After a `y` the
  query is run again, and nothing is archived if the count differs or, when at
  most 1,000 issues match, if they are not the same issues. Above 1,000 only the
  count is compared, so a different set of the same size is not noticed, and
  `--force` compares nothing. Jira runs the query once more to archive, so a
  change in that last moment is not seen either.
- Jira runs an archive by query as a task, one at a time on a site, so the
  command reports only the task's ID. `--wait` waits for it (up to 10 minutes)
  and prints its result; `archive-status` shows it later. Atlassian does not say
  what such a task reports: when jiraiya finds no count in it, it says so
  instead of calling every issue archived.
- There is no `unarchive --jql`, as Jira has no such request and search does not
  find archived issues.
- `export-archived` writes **no file**. Jira emails a link to download a CSV
  file to the account that asked, when the file is ready. `--project` (keys),
  `--archived-by` and `--reporter` (account IDs), `--issue-type` (IDs) and
  `--archived-after` with `--archived-before` (`YYYY-MM-DD`) narrow it; without
  any, every archived issue on the site is exported (up to 1,000,000). The file
  has system fields and who archived each issue and when, no custom fields. Jira
  runs one export at a time.
- A blank key, query or filter value, such as an unset shell variable, is
  refused before anything is sent.
- With an [OAuth login](oauth.md) these work with the default scopes.

### Moving issues and bulk changes

These commands use Jira's bulk operations, which need the global bulk change
permission. Each takes issue keys, or `--jql` for the issues a query matches,
1 to 1,000 of them. The query is [checked first](#searching), so one that names
an unknown field, project or value is refused before anything is selected.

Keys you name are read before anything else (one request for each 100, more
where Jira's answer leaves a key unaccounted for), so that each issue is taken
once, under its current key. Jira refuses a bulk operation that names one issue
twice, as by its key and its ID, or by an old key beside the current one, and
changes nothing; the issue is taken once, and a warning names the second name.
Jira's bulk move also refuses any key but the current one as Jira spells it, so
a key in another case and an issue ID are replaced by the key, and so is a
moved issue's old key, with a warning. A name that matches no issue is sent as
given, for the operation to refuse. `--jql` needs no such read. These reads are
made with `--force` too.

```bash
# Move to another project or issue type (a name or ID the destination offers)
jiraiya jira move PROJ-1 PROJ-2 --project NEW --type Task
jiraiya jira move PROJ-7 --project NEW --type Subtask --parent NEW-3
jiraiya jira move --jql "project = PROJ AND labels = migrate" --project NEW --type Story --wait
jiraiya jira move PROJ-1 --project NEW --type Task --status-map "In Review=In Progress" \
  --field "Fix versions=1.0" --field "Severity=High"
# Choosing the type of the subtasks that go along, their statuses and fields
jiraiya jira move PROJ-1 --project NEW --type Task --field "Severity=High" \
  --subtask-type "Sub-task" --subtask-status-map "In Review=In Progress" \
  --subtask-field "Severity=High"
# Converting an issue with subtasks to a subtask type in another project
jiraiya jira move PROJ-1 --project NEW --type Sub-task --parent NEW-3 \
  --subtask-status-map "In Review=In Progress"

# Transition many issues; the name is resolved in each workflow
jiraiya jira bulk transitions --jql "sprint in openSprints()"
jiraiya jira bulk transition --jql "sprint in openSprints() AND status = Review" --transition Done

# Edit fields on many issues
jiraiya jira bulk fields PROJ-1 PROJ-2
jiraiya jira bulk edit PROJ-1 PROJ-2 --set-field Priority=High --add-field Labels=triaged
jiraiya jira bulk edit --jql "project = PROJ AND labels = stale" --remove-field Labels=stale
jiraiya jira bulk edit PROJ-1 PROJ-2 --edits labels.yaml --no-notify

# Watch or stop watching many issues (no prompt: only your own watch changes)
jiraiya jira bulk watch --jql "project = PROJ AND component = API"
jiraiya jira bulk unwatch PROJ-1 PROJ-2 --wait

# Delete many issues, permanently
jiraiya jira bulk delete --jql "project = PROJ AND labels = obsolete" --dry-run
jiraiya jira bulk delete PROJ-1 PROJ-2 --no-notify

# Follow a task
jiraiya jira bulk status 45752

# Create issues and the links between them
jiraiya jira bulk create batch.yaml
```

- `jira move` changes what `jira write` cannot: the project, an issue type the
  edit screen rejects, or a sub-task into a standard issue and back. Field
  values are kept, statuses the destination workflow lacks go to its initial
  status, and subtasks follow their parent. `--parent` is required for a
  subtask type, and its key is sent in upper case, which Jira's bulk move
  insists on.
- A move takes standard issues or sub-tasks, not both: Jira refuses a
  selection that mixes them, whatever it moves them to, and so do the prompt,
  `--dry-run` and a move given a `--subtask-*` option. Leave out the sub-tasks
  whose parents you name, which go with them (except to an epic, which cannot
  keep them), and move the others on their own. A query leaves sub-tasks out
  as `(<query>) AND issuetype in standardIssueTypes()`, with any `ORDER BY`
  after that.
- The prompt and `--dry-run` also read `--parent` and refuse one Jira would:
  an issue that does not exist, one of the issues moved, a sub-task, an issue
  that is not a level above the type, and, for a subtask type, an issue of
  another project than `--project`. For a standard type, an epic of a
  team-managed project is refused for a company-managed destination; other
  epics of another project are left to Jira. A forced move reads none of this
  and is refused by Jira itself, before anything changes.
- Converting an issue that has subtasks to a subtask type moves them too: a
  subtask cannot have subtasks, so they end up under `--parent` beside it.
  Converting one to an epic is not refused, and can leave its subtasks with no
  parent.
- A subtask that moves to another project with its parent gets a new key and a
  subtask type of that project. It goes to the initial status when the
  workflow there lacks its status, and Jira clears its components, fix
  versions, affected versions and the values of fields that project does not
  have (labels, due date and priority were kept in a live move).
- Jira refuses to convert an issue to a subtask type in another project when
  one of its subtasks is in a status the workflow there lacks, and
  `--status-map` does not help: it does not reach subtasks.
  `--subtask-status-map` maps their statuses in the same move.
- The prompt and `--dry-run` name the subtasks of the selected issues and say
  which of the above applies, including the required fields they leave empty,
  for which Jira refuses the whole move:

  ```
  Would move 1 issue (PROJ-1) and its 2 sub-tasks (PROJ-2, PROJ-3) to NEW as Task.
  Sub-tasks PROJ-2, PROJ-3 move to NEW with their parent.
  In NEW, PROJ-2, PROJ-3 get new keys and the type "Sub-task".
  The "Sub-task" workflow of NEW lacks "In Review" (PROJ-3): that sub-task goes to its initial status, whatever `--status-map` (MCP: `status_map`) says. `--subtask-status-map` (MCP: `subtask_status_map`) can choose another.
  NEW requires of a "Sub-task" what sub-tasks leave empty: "Team" (customfield_10001; empty on PROJ-2, PROJ-3). Expect Jira to refuse the whole move unless `--subtask-field` (MCP: `subtask_fields`) gives each a value; `--field` (MCP: `fields`) values do not reach sub-tasks.
  Expect Jira to clear what belongs to the old project: components (PROJ-2); and the values of sub-task fields that NEW does not have.
  ```

  These are warnings read from the destination's workflows and create screens,
  so the move is still yours to confirm. `--force` without `--dry-run` reads the
  subtasks only for `--subtask-type`, `--subtask-status-map` or
  `--subtask-field`.
- `jira move --status-map FROM=TO` chooses where the issues in status FROM go:
  FROM is a status the issues are in and TO one of the destination workflow's,
  each a name (any case) or ID. With any mapping Jira no longer sends the
  statuses the destination lacks to its initial status, so each of them must be
  mapped; one left out is refused before the request, naming the issues in it.
  Jira keeps an issue in a status the destination workflow also has and ignores
  a mapping of it, so mapping such a status to another one is refused:
  transition the issues after the move instead.
- `--status-map` does not reach subtasks that move with their parent. Jira
  sends such a subtask in a status the destination lacks to the destination's
  initial status, even when a mapping names that status, or, converting to a
  subtask type in another project, refuses the move; `--subtask-status-map`
  maps it. A subtask keeps its own field values, and
  `--field` does not reach it: if one leaves a field the destination requires
  empty, Jira refuses the whole move (HTTP 400, before anything changes),
  naming the subtask and the field. `--subtask-field` gives it a value.
- `jira move --subtask-type NAME|ID` chooses the type the subtasks that move to
  another project with the selected issues take there (without it Jira picks
  one of the project's subtask types), `--subtask-status-map FROM=TO` maps
  their statuses to those of that type's workflow, and `--subtask-field
  NAME=VALUE` gives them a value for a field the type requires. The last two
  are resolved and checked as `--status-map` and `--field` are: with any status
  mapping, map every status the workflow lacks among the subtasks; subtasks
  that have a field value keep it, a field the type does not require is
  refused, and with any, give one for each required field that some subtask
  leaves empty. Without `--subtask-type` the other two take the destination's
  only subtask type, and are refused where there are several. A subtask so
  mapped goes to the initial status when its own is lacking and unmapped. Each
  keeps its parent; with a subtask `--type`, it goes under `--parent` beside
  the issues. All three are refused when the move names no subtask that leaves
  its project, when `--type` is above a task (an epic), and when some subtask
  of the selected issues is already in the destination: Jira takes this
  mapping only for every subtask of the issues moved, so move the issues
  already there on their own.
- `jira move --field NAME=VALUE` gives a value for a field the destination
  requires, named (any case) or by ID as its create screen lists it. Issues
  that have a value keep it. VALUE is JFM for a rich-text field and `a,b` or
  `[a, b]` for a list field. Select options, versions, components and any
  other values the create screen lists are named (any case) or given by ID,
  and sent as IDs, since Jira refuses a move that names them (`Select a valid
  option`, `Version with id '1.0' does not exist`); other values are sent as
  written. A field the destination does not require is refused: Jira ignores
  its value in a move, so set it afterwards with `jira bulk edit`. With any
  field Jira no longer infers required values, so give one for each required
  field that some issue leaves empty.
- `jira bulk transition` offers only transitions that need no field input;
  `jira bulk transitions` lists them, one group per workflow. It refuses issues
  Jira offers no bulk transition for, naming them.
- `jira bulk delete` deletes the issues permanently: they cannot be restored.
  Sub-tasks of the selected issues go with them: Jira deletes a parent that has
  sub-tasks without refusing it. Jira's task counts only the selected issues (a
  live delete of two parents and two sub-tasks reported 2), so the 1,000-issue
  limit is applied to the selection alone; a selection whose sub-tasks take it
  past 1,000 has not been tried. It asks first,
  saying how many issues the keys or the query selected and how many
  sub-tasks they have, naming up to ten of each
  (`Permanently delete the 3 issues the JQL query matches (PROJ-1, PROJ-2,
  PROJ-3) and their 2 sub-tasks (PROJ-4, PROJ-5)? [y/N]`, or `…, which have no
  sub-tasks?`). The sub-tasks are read from the `subtasks` field of each
  selected issue, not searched for, since a search misses a sub-task just
  created; one you cannot browse may not be listed there, and one the
  selection names itself is counted once. A selected issue that cannot be read
  (a key that names no issue you can see, or one the query still returns just
  after it was deleted) stops the command, naming it. The query is not run
  again after the question, but the selected issues and their sub-tasks are
  read again after a `y`, and nothing is submitted if a sub-task was added, or
  the key or summary of one of them changed, meanwhile (so an issue that no
  longer matches the query is still deleted).
  `--force` skips the question (and the look-up of sub-tasks), and `--dry-run`
  shows the same counts and the request without deleting anything. `--wait`
  and `jira bulk status` report Jira's count, which leaves the sub-tasks out.
  `--no-notify` sends no bulk change email.
- `jira bulk watch` and `jira bulk unwatch` add or remove your own watch on
  each issue. They send no email and do not ask; `--dry-run` shows the request.
  With `--wait` a clean result reads `(2 issues, none failed, none listed as
  processed)`, since Jira lists no processed issues for these tasks.
- `jira bulk edit` names fields by name (any case) or ID, as `jira bulk fields`
  lists them for the issues:
  - `--set-field NAME=VALUE` sets a field. VALUE is text read by the field's
    type, as for `jira write --set-field`: list fields (labels, components,
    versions, multi-selects, users, groups) take `a,b` or `[a, b]` and replace
    what the issues have; priorities, issue types, select options, components
    and versions are named (any case) or given by ID. Jira lists no `options`
    for components and versions, so a name is looked up among the project's
    components or versions (Jira edits them only on issues of one project);
    rich-text fields take JFM; numbers, dates (`2026-12-31`), URLs and
    estimates (`2h`) are taken as written. Users (the assignee, the reporter and user pickers)
    take account IDs, alone or as `{name, account_id}` mappings as `jira read`
    writes them, checked like [every account ID](#writing-issues); a display name,
    or `-1`, is refused, and a user is never looked up by name. An empty VALUE (or `[]`) clears a labels,
    components, versions, multi-select, number, date or user field, but not the
    reporter.
  - `--add-field NAME=VALUE` and `--remove-field NAME=VALUE` add values to, or
    remove them from, a labels, components or versions field. Each field can
    be named once per command.
  - An archived version given for Fix versions or Affects versions is refused,
    in a dry run too: Jira refuses the whole edit that sets or adds one, and
    removes none (it refuses that edit, or, seen in a company-managed project,
    reports it done and keeps the version). There, setting or clearing either
    field also leaves the archived versions the issues hold. `jira version
    unarchive` restores a version. With `--edits`, one that is set or added is
    refused, and so is one that is removed when none of the issues holds it (see
    [below](#ids-in-raw-bulk-edits)).
  - A bulk edit that sets, clears or removes Fix versions or Affects versions,
    with these options or `--edits`, reads those fields of the selected issues
    (one request for every 100), in a dry run too, and warns of each archived
    version it would not remove, with how many issues keep it and up to ten of
    their keys. It goes ahead all the same. If the issues cannot be read, it
    warns that they were not checked.
  - A field whose type takes no value this way (a cascading select, a sprint,
    rank, ...) is refused, as is one Jira says cannot be bulk edited on these
    issues, with its reason.
- `jira bulk edit --edits FILE` takes Jira's `editedFieldsInput` object instead,
  as JSON or YAML (the IDs it checks there are [below](#ids-in-raw-bulk-edits)).
  An ADF document in it that breaks the ADF schema is refused before anything is
  read, naming its field.
  `jira bulk fields` lists the field IDs and the multi-value options (`ADD`,
  `REMOVE`, `REPLACE`, `REMOVE_ALL`); `-o yaml` adds the options a field offers
  (`options`, with the IDs the edit sends). The fields to change are taken from
  the file; `--action FIELD_ID` names them instead. An edit of the `comment`
  field adds a comment to each issue, which is public in a
  [Service Management project](#comments-on-a-service-management-project). To
  add a label:

  ```yaml
  labelsFields:
    - fieldId: labels
      bulkEditMultiSelectFieldOption: ADD
      labels:
        - name: triaged
  ```

  <a id="ids-in-raw-bulk-edits"></a>An edit that gives version IDs for Fix
  versions, Affects versions or a version picker custom field, or component IDs,
  reads the first issue's project and its versions or components, in a dry run
  too, and is refused what Jira refused on Jira Cloud (for what Jira carries out
  as something else, see [below](#removals-from-a-single-version-picker)):

  | Given in the edits                                                      | Jira                             | jiraiya                  |
  |-------------------------------------------------------------------------|----------------------------------|--------------------------|
  | Fix or Affects versions: an ID that is none of the project's, or a name | Refuses the edit                 | Refuses it               |
  | Fix or Affects versions: an archived version, set or added              | Refuses the edit                 | Refuses it               |
  | An archived version removed from either that none of the issues holds   | Refuses the edit                 | Refuses it               |
  | An archived version removed from either that an issue holds             | Keeps it (company-managed)       | Sends it, with a warning |
  | `ADD`, `REMOVE` or `REPLACE` with no value for either, or Components    | Refuses the edit                 | Refuses it               |
  | `singleVersionPickerFields`, version picker: an unknown ID, or a name   | Refuses the edit                 | Refuses it               |
  | `multipleVersionPickerFields`, version picker: no ID of the project's   | Refuses the edit                 | Refuses it               |
  | `multipleVersionPickerFields`, version picker: a name                   | Refuses the edit                 | Refuses it               |
  | The same: an ID of no version, beside a good one                        | Applies the edit, and ignores it | Sends it, with a warning |
  | The same: another project's version, beside a good one                  | Refuses the edit                 | Sends it, with a warning |
  | Single-version picker: only a misspelt ID (`1.0`, `" 10000"`)           | Refuses the edit                 | Refuses it               |
  | Single-version picker, required: only a negative number (`-1`)          | Refuses the edit                 | Refuses it               |
  | Component IDs, none of them the project's                               | Refuses the edit                 | Refuses it               |
  | A name as a component ID                                                | Refuses the edit                 | Refuses it               |
  | A component ID of no component, beside a good one                       | Applies the edit, and ignores it | Sends it, with a warning |
  | Another project's component ID, beside a good one                       | Refuses the edit                 | Sends it, with a warning |

  In Fix versions and Affects versions a good ID beside an unknown version ID
  does not save the edit, and a `singleVersionPickerFields` entry of either adds
  the version. A value there is a whole number, signed or not (`-1` is read as
  no version), or a name; `1.0`, a blank or a number with a space beside it
  gives none. A custom field's type is read, from the field list, only when it
  is given an ID that is none of the project's, only negative or misspelt
  values, or a `REMOVE` or a `REMOVE_ALL` that lists an ID (see
  [below](#removals-from-a-single-version-picker)); Jira takes such an ID for
  some fields that are no version picker, so nothing else is judged. The
  `multipleVersionPickerFields` rows were seen on a picker of one version; a
  picker of several is treated alike for unknown IDs and names but has not been
  tried. On a picker of one version, a blank, negative or misspelt value beside
  an unknown ID does not count as a good one. Whether the field is required is
  read, from the fields the issues can be bulk edited in, only for a negative
  number; Jira has not been tried with one on an optional picker, so it is sent
  there. An archived version that is removed is judged by the same read of the
  selected issues that warns of what they keep (above). Jira takes an unknown
  component ID with `REMOVE_ALL`, so component IDs are not looked up there. When
  `multipleVersionPickerFields` names a field in more than one entry, Jira
  applies the last; it applies a `singleVersionPickerFields` entry, again the
  last, only to a field the other list does not name. Only the entry it applies
  is checked for its IDs. If the project, a list, the fields or the issues
  cannot be read, the edit goes ahead with a warning of what was not checked.

  Jira also refuses some entries of `multipleVersionPickerFields`,
  `singleVersionPickerFields` and `multiselectComponents` whatever else the edit
  holds, a replaced entry or one for a field that is not selected included. So
  does jiraiya, once the issues are selected and before it reads any project,
  version or field for the edit:

  - a `bulkEditMultiSelectFieldOption` that is missing or is none of `ADD`,
    `REMOVE`, `REPLACE` and `REMOVE_ALL` in capitals;
  - an entry with no `versions` or `components` list (`REMOVE_ALL` takes `[]`),
    or a `singleVersionPickerFields` entry with no `version`;
  - a component with no `componentId`, or a blank one.

  A number for the option is refused too, though Jira takes `0` to `3` as `ADD`,
  `REMOVE`, `REPLACE` and `REMOVE_ALL`: the checks here go by the name.

  <a id="removals-from-a-single-version-picker"></a>On a custom field that picks
  a single version, Jira does not remove what a `multipleVersionPickerFields`
  removal lists. It sets the field to it, even a version the issue did not hold,
  or an archived one, and reports the task as complete (seen on Jira Cloud; a
  task that lists two versions fails). So such an edit is refused, in a dry run
  too:

  | `multipleVersionPickerFields`, single-version picker | Jira                     | jiraiya    |
  |------------------------------------------------------|--------------------------|------------|
  | `REMOVE` that lists a version, held or not           | Sets the field to it     | Refuses it |
  | `REMOVE_ALL` that lists a version, held or not       | Sets the field to it     | Refuses it |
  | `REMOVE` that lists nothing                          | Tries to empty the field | Refuses it |
  | `REMOVE_ALL` that lists nothing (`versions: []`)     | Tries to empty the field | Sends it   |

  Under `REMOVE_ALL` any `versionId` that is not blank counts as a listed
  version, however spelled: Jira read one written in the digits of another
  script as the ID.

  `singleVersionPickerFields` sets the field. `REMOVE_ALL` with an empty
  `versions` list is how to empty it: the one picker tried is required, and
  Jira answered that it is, so emptying a picker that way has not been seen to
  complete. Removals from a picker of several versions are sent as written.

- Move, transition and edit [ask first](#commands-that-ask-first), naming the
  issues; `--dry-run` prints the request instead of sending it. Jira emails a
  bulk change notification unless `--no-notify` is given.
- Jira runs the change as a background task. The command prints its ID for
  `jira bulk status`, which shows the status, progress and the issues that
  failed. With `--wait` the command waits up to 10 minutes for the task and
  prints its result, exiting non-zero unless it completed on every issue.
- `jira bulk create` takes the same YAML or JSON as the MCP tool
  [`jira_bulk_create`](mcp.md#bulk-create-jira_bulk_create): `issues`
  (`project`, `summary`, and optional `description` in JFM, `issue_type` and
  `alias`), `links` (`link_type`, `inward`, `outward`, each an alias or a key)
  and `fail_fast`. It creates them one request at a time, prints a YAML report,
  and exits non-zero if anything failed. An issue marked `may_exist` in the
  report may have been created although [its create
  failed](troubleshooting.md#a-create-whose-response-is-lost).

### Projects

```bash
jiraiya jira project list
jiraiya jira project list --query shop          # key or name contains "shop"
jiraiya jira project read PROJ
jiraiya jira project issue-types PROJ
jiraiya jira project statuses PROJ
jiraiya jira project create-meta --project PROJ --issue-type Task
jiraiya jira project roles PROJ
jiraiya jira project roles --global
jiraiya jira project role PROJ Developers
```

- `list --query TEXT` keeps the projects whose key or name contains the text,
  in any case; spaces count, and a blank value filters nothing. Jira Cloud does
  the matching (`query` of its project search). Server and Data Center list
  every project at once and take no query, so jiraiya picks the matching ones
  from that list, by the same rule, before `--limit` applies. Write a value
  that starts with a hyphen as `--query=-old`.
- `read` shows a project's ID, name, type, style (`classic` for
  company-managed, `next-gen` for team-managed), lead, description and issue
  types.
- `issue-types` lists the issue types you may create in the project: the names
  `jira create --type`, the `issue_type:` frontmatter and `create-meta
  --issue-type` take. It needs the create issues permission, so a type you
  cannot create is not listed; `read` lists every type of the project.
- `statuses` lists each issue type's statuses with their IDs and status
  category (`new`, `indeterminate` or `done`): the names JQL `status = "..."`
  takes.
- `create-meta` lists the fields on the create screen of a project and issue
  type: whether each is required, its ID, type, name and allowed values. Run it
  before `jira create` when a project requires custom fields. The issue type
  name is case-sensitive; one the project does not have fails and lists the
  ones it has.
- `roles` lists the roles available in a project (each role's numeric ID and
  name), or all global project roles across the site with `--global` (requires
  the *Administer Jira* global permission). Jira Cloud only.
- `role` shows one project role's metadata and actors (users and groups) in a
  project; `ROLE` accepts either a numeric role ID or a role name (matched
  ignoring case). Pass `--exclude-inactive` to omit inactive user accounts.
  Jira Cloud only.
- On Jira Server and Data Center, `issue-types` and `create-meta` need Jira 8.4
  or later, which added the per-project create-screen endpoints.

Use `-o yaml` or `-o json` for the full records.

### Managing projects

```bash
jiraiya jira project create --key SHOP --name "Web shop" --type software --dry-run
jiraiya jira project create --key SHOP --name "Web shop" --type software
jiraiya jira project create --key OPS --name "Operations" \
  --template com.pyxis.greenhopper.jira:gh-simplified-agility-kanban
jiraiya jira project update SHOP --name "Online shop" --lead me
jiraiya jira project delete SHOP                # to the trash
jiraiya jira project restore SHOP
jiraiya jira project delete SHOP --permanent    # for good, also from the trash
jiraiya jira project archive SHOP               # Premium or Enterprise
jiraiya jira project restore SHOP               # also from the archive
```

Jira Cloud only. Creating, deleting, archiving and restoring need the *Administer Jira*
global permission (restoring a team-managed project also allows its
administrators), and updating needs *Administer Projects* in the project. With
an [OAuth login](oauth.md) all of them work with the default scopes.

- `create` takes `--type` (`business`, `software`, `service-desk` or
  `customer-service`), a `--template` key, or both; the site must have the
  product the type needs. Without a template Jira picks the type's default: a
  company-managed project for `software` and `business`. The `simplified-agility`
  templates make team-managed software projects. Jira lists the template keys in
  [its REST API reference](https://developer.atlassian.com/cloud/jira/platform/rest/v3/api-group-projects/#api-rest-api-3-project-post).
- The lead is you unless `--lead` names another account ID. `--description`,
  `--url` and `--assignee-type` (`project-lead` or `unassigned`) are optional.
- `create --dry-run` asks Jira whether the key and name are free, a key held by
  a project in the trash included, and prints the request. It does not check
  your permission, or that the site has the type and template.
- `update` changes only what you pass; `--description ""` and `--url ""` clear
  those. A new lead is looked up first and the answer checked, because Jira
  answers an update naming an unknown lead with success and keeps the old one.
  Changing the key, category, avatar or schemes is not supported.
- `delete` moves the project, with all its issues, to the trash, which keeps it
  for 60 days; `restore` brings it back. `--permanent` deletes it for good,
  whether it is in use or already in the trash, and cannot be undone. The
  question and `--dry-run` give the number of issues Jira counts in it, and the
  project is read again after a `y`.
- `delete` and `restore` take only the project whose own key or ID you give: a
  blank value is refused, and so is a key the project no longer has. `delete`
  takes a URL of the project itself (`.../projects/SHOP` or `.../browse/SHOP`),
  not of a board, an issue or another page inside it.
- A restore whose answer is lost, or is a 500, 502 or 504, says that the project
  may have been restored; `jira project read` finds it once it is.
- Deleting a company-managed project, even permanently, leaves behind the
  schemes, screens and workflows Jira made for it, named after its key. jiraiya
  does not remove them; an administrator can, in Jira's settings.
- A project in the trash keeps its key and name, so neither can be reused until
  it is deleted permanently.
- `archive` takes a project and its issues out of use, and needs a Jira Premium
  or Enterprise plan. It takes the project's own key, ID or URL, as `delete`
  does, shows Jira's issue count, asks first and reads the project again after
  a `y`. An archived or trashed project is refused.
- `restore` brings an archived project back too, after asking (`--force` skips
  the question; one in the trash is restored without it). `delete` refuses an
  archived project: restore it first. **Archiving, and restoring an archived
  project, have not been run against a site.** Atlassian's API description says
  both that the restore request restores an archived project and that one is
  restored in the Jira UI; if Jira refuses, restore it there.

#### Sharing another project's schemes

A project made from a template gets workflows and screens of its own. To give
it those of a company-managed project instead, with the transition rules and
screen fields that come with them:

```bash
jiraiya jira project create --key SHOP2 --name "Web shop 2" --shared-with SHOP --dry-run
jiraiya jira project create --key SHOP2 --name "Web shop 2" --shared-with SHOP
jiraiya jira project create --key SHOP3 --name "Web shop 3" --type software \
  --workflow-scheme 10100 --issue-type-scheme 10200
```

**Sharing is not copying.** The two projects use the same schemes, so a later
change to one of them, or to a workflow or screen it uses, changes both.

- `--shared-with` uses the source's workflow, issue type, issue type screen,
  field, permission, notification and issue security schemes, as
  [`project schemes`](#schemes-of-a-project) shows them, and its type unless
  `--type` is given. A team-managed source has no schemes and is refused.
- `--workflow-scheme`, `--issue-type-scheme`, `--issue-type-screen-scheme`,
  `--field-scheme`, `--permission-scheme`, `--notification-scheme` and
  `--issue-security-scheme` name an existing scheme by ID, on their own or in
  place of the source's.
- Jira takes no `--template` with `--shared-with` or with a workflow, issue
  type, issue type screen or field scheme, so give `--type` when there is no
  source to take it from.
- A scheme of the source that cannot be read stops the command before anything
  is created. A source without a notification or issue security scheme sends
  none; so does one on Jira's default workflow scheme, which has no ID.
- `--shared-with` is not supported on a site that does not serve field schemes,
  which has no field scheme ID to give. Give the other schemes by ID instead;
  the new project then gets the default field configuration.
- After the create, the new project's schemes are read back. If it does not use
  one that was asked for, the command fails, saying that the project was
  created.
- Only the schemes named above are shared. The priority scheme is not (Jira's
  create takes none), and neither are role members, components, versions, the
  default assignee or boards. A custom field whose context is limited to some
  projects does not reach the new one. In a live create, Jira made no
  board for the new project; [`board create`](#boards-and-sprints) makes one.

### Priorities and resolutions

```bash
jiraiya jira priority list
jiraiya jira priority list --project PROJ     # only the priorities PROJ uses
jiraiya jira resolution list
```

Each lists ID, name and whether it is the default; `-o yaml` adds the
description. Server and Data Center do not mark a default, so there the table
has no DEFAULT column (`csv` and `plain` leave it empty) and YAML or JSON output
no `is_default`, and `priority list` takes no `--project`. Priority names are
what `--set-field "Priority=..."` and the `priority:` frontmatter take;
resolution names are what `transition execute --resolution` takes.

### Fields

Custom fields have IDs such as `customfield_10016`; the names in the web UI are
labels.

```bash
jiraiya jira edit-meta PROJ-123                                # fields on PROJ-123's edit screen
jiraiya jira edit-meta PROJ-123 --search "severity"            # filter by field name or ID
jiraiya jira field list
jiraiya jira field list --search "story"                       # part of a name, any case
jiraiya jira field options --field-id customfield_10042
jiraiya jira field options --field-id customfield_10042 --context-id 10100
```

`edit-meta` lists the fields that one issue's edit screen accepts — whether each
is required, its field ID, type, name and allowed values, sorted required-first
then by name. Use `--search TEXT` to match field names or IDs in any case (a
blank value filters nothing), and `-o yaml` or `-o json` for the full records,
including supported update operations (`set`, `add`, `remove`), option IDs,
cascading-select children and default values. For creating a new issue, use
[`project create-meta`](#projects).

A field can have different options in different contexts. Without
`--context-id`, a field with one context shows its options, and a field with
several fails and lists their IDs and names to choose from. Every option is
listed, however many pages Jira splits them into. A disabled option (kept on
the issues that have it, but no longer offered) is listed with `(disabled)`
after its value, and `disabled: true` in YAML or JSON. For a cascading select,
the table gains a `PARENT` column naming each child option's parent (`csv` and
`plain` always have it), and YAML or JSON gives the child's `parent_id` and `parent_value`.

To set a field on an issue:

```bash
jiraiya jira edit-meta PROJ-123 --search "severity"            # 1. see the issue's editable field and values
jiraiya jira write PROJ-123 --set-field "Severity=High"        # 2. set it
```

#### Creating and changing custom fields

These commands are Cloud only and need the **Administer Jira** permission.
Each takes `--dry-run`, which reads what the change touches and prints the
request without sending it. Those that replace or remove configuration first
print what they reach, then ask; `--force` skips the question, not the list.

```bash
jiraiya jira field create --name "Gate" --type select      # prints the new field's ID
jiraiya jira field update customfield_10042 --name "Release gate"
jiraiya jira field option add customfield_10042 --value Approved --value Rejected
jiraiya jira field option update customfield_10042 10101 --value Passed
jiraiya jira field option update customfield_10042 10102 --disable
jiraiya jira field option delete customfield_10042 10102
jiraiya jira field context list customfield_10042
jiraiya jira field context create customfield_10042 --name Payments --project PAY
jiraiya jira field context update customfield_10042 10100 --name "Payments teams"
jiraiya jira field context add-project customfield_10042 10100 --project OPS
jiraiya jira field context remove-project customfield_10042 10100 --project OPS
jiraiya jira field context delete customfield_10042 10100
jiraiya jira field trash customfield_10042                 # `restore` brings it back
jiraiya jira field restore customfield_10042
```

`--type` takes `select`, `multiselect`, `radiobuttons`, `multicheckboxes`,
`cascadingselect`, `textfield`, `textarea`, `float` (number), `datepicker`,
`datetime`, `userpicker`, `multiuserpicker`, `grouppicker`,
`multigrouppicker`, `version`, `multiversion`, `project`, `labels`, `url`,
`readonlyfield`, `importid`, or the full key of a type an app provides. A
built-in type gets its default searcher unless `--searcher` names another or
`none`.

A new field has a context for all projects, but **no project has it** until it
is [associated](#field-schemes-and-associations). Until then `jira field list`
does not show it either, as Jira's field list omits it, so keep the ID that
`create` prints. Jira allows two fields of one name: `create` asks first when
there is one already.

A **context** holds the options for some projects (and, optionally, issue
types); the global context serves every project without one of its own.
Contexts and options take company-managed projects only. When a field has
several contexts, the `option` commands need `--context-id`.

`option add`, `update` and `delete` name the projects they reach: those of the
context, or for the global context every project that has the field and no
context of its own. A change to the options of a context is a change for all
of them.

What these changes do to issues:

- Renaming an option changes what the issues that have it show.
- **Deleting an option clears it from every issue that has it**, and cannot be
  undone. Disabling it keeps those values and stops offering it. An option
  with cascading children cannot be deleted before they are.
- Moving a project out of the global context replaces the options it picks
  from with the other context's, which has none until they are added. Values
  already on issues stay.
- Deleting a context deletes its options and default value.
- A trashed field is gone from every project until restored, and Jira deletes
  it for good after 60 days.

The question and `--dry-run` count the issues concerned where Jira can search
for them.

#### Field schemes and associations

A project's **field scheme** says which fields it has and which are required.
Jira uses field schemes in place of field configurations, whose API it has
deprecated; jiraiya does not use the latter.

```bash
jiraiya jira field scheme list                       # every scheme
jiraiya jira field scheme list --project PAY         # the one PAY uses
jiraiya jira field scheme show 10001                 # its projects and fields
jiraiya jira field associate customfield_10042 --project PAY
jiraiya jira field scheme set 10001 --field customfield_10042 --required
jiraiya jira field scheme remove-field 10001 --field customfield_10042
```

`associate` adds each field to the scheme of each project, so **every other
project on that scheme gets it too**. It names them and asks first, as `set`
and `remove-field` name every project of the scheme. It adds the field for
every issue type: where a scheme has it for some issue types only, the limit
goes, which `associate` says. To change one project only, give it a scheme of
its own first:

```bash
jiraiya jira field scheme clone 10001 --name "Payments fields"   # prints the copy's ID
jiraiya jira field scheme assign 10002 --project PAY             # says what PAY loses and gains
```

A field is hidden in a project by not being in its scheme: `remove-field` also
drops what the scheme said of the field, and associating it again starts
afresh. `set` changes `--required`, `--optional` or `--description` for the
scheme as a whole; settings a scheme has for particular issue types stay.
Jira serves field schemes on Cloud sites that have moved to them; elsewhere
these commands and `associate` change nothing and say so.

### Workflows and screens

Inspect JIRA Cloud workflow graphs (statuses, transitions, transition screens,
and transition rules) and screen layouts (tabs and ordered fields), and export a
workflow:

```bash
jiraiya jira workflow list                                          # list workflows (up to --limit)
jiraiya jira workflow list --project PROJ --scope global --active
jiraiya jira workflow list --query "Software" --transitions
jiraiya jira workflow show "Software Simplified Workflow"           # by name or UUID
jiraiya jira workflow show --project PROJ --issue-type Task         # mapped workflow for project + type
jiraiya jira workflow export "Gate Workflow" --out-file gate.json   # everything Jira returns, as JSON
jiraiya jira workflow capabilities --project PROJ --issue-type Task # the rules that workflow may use

jiraiya jira screen list                                            # list screens (up to --limit)
jiraiya jira screen list --query "Default" --scope global
jiraiya jira screen show 1                                          # all tabs and their fields
jiraiya jira screen show 1 --project PROJ --tab "Field Tab"         # project-admin check + one tab
```

Both `workflow` and `screen` are Jira Cloud only and support `table`, `json`,
`yaml`, `jsonl`, `csv`, and `plain` output. `workflow list` omits transitions
by default (pass `--transitions` to include them, or use `workflow show` for a
single workflow's full transition graph); the `TRANSITIONS` column is always
present in `csv` and `plain` (empty unless `--transitions` is set) and shown in
`table` only when populated. `workflow show` resolves status references to
their display names, IDs, and categories and omits visual diagram coordinates.

`workflow show` gives each rule with its parameters, so a validator says which
field it checks and what value passes:

```text
Rules:
Done (#41)
  Validators:
    system:validate-field-value
      errorMessage: Sign off before closing.
      fieldKey: customfield_10001
      regexp: ^Approved$
      ruleType: fieldMatchesRegularExpression
```

Conditions are shown as the tree Jira evaluates (`ALL of:` and `ANY of:`), and
`csv` and `plain` give it on one row as `ALL(rule {...}, ANY(rule, rule))`, with
each rule's parameters as a JSON object. Post-functions, triggers, screen rules,
transition properties and custom events are listed too. In `json`, `yaml` and
`jsonl`, `validators`, `actions` and `triggers` are lists of `id`, `rule_key` and
`parameters`, and `conditions` is a tree of `operation`, `conditions` and
`condition_groups`.

`workflow export` writes what `POST /rest/api/3/workflows` returns for one
workflow (`statuses` and `workflows`) as JSON, with every field Jira sent,
including layouts, transition ports and the version. Rule parameters hold IDs of
one site (fields, screens, groups, accounts), so an export is directly reusable
only on the site it came from. For some workflows Jira gives the rules new IDs
on every read, so two exports of an unchanged workflow can differ in rule IDs.

`workflow capabilities` lists the conditions, validators, post-functions, screen
rules and triggers a workflow may use. Jira answers for a workflow, or for a
project and issue type together, not for a project alone. The
`system:validate-field-value` validator says what it checks in `ruleType`:
`fieldRequired`, `fieldChanged`, `fieldHasSingleValue`,
`fieldMatchesRegularExpression`, `dateFieldComparison` or
`windowDateComparison`.
`screen show` passes `--project` as `projectKey` so callers with *Administer
projects* (without global *Administer Jira*) can inspect tabs and fields on a
project-associated screen; metadata lookup degrades gracefully on `403`.
Global workflow and screen listings require *Administer Jira*.

### Schemes of a project

Say which schemes a company-managed Jira Cloud project uses, and so which
workflow and screens each of its issue types has:

```bash
jiraiya jira project schemes PROJ               # schemes, then workflow and screens by issue type
jiraiya jira project schemes PROJ -o yaml       # every ID and name
jiraiya jira workflow-scheme list               # the site's workflow schemes
jiraiya jira workflow-scheme show 10000         # default workflow and issue type mappings
```

`project schemes` names the workflow, issue type, issue type screen, field,
permission, notification and issue security schemes by ID. For each issue type
it gives the workflow and the create, edit and view screens: a screen scheme
with no screen of its own for an operation uses its default screen, and an
issue type no scheme maps uses the scheme's default. `table` leaves out the
screen scheme of each issue type, which the other formats include.
[`project create --shared-with`](#sharing-another-projects-schemes) makes a new
project use these schemes.

A team-managed project keeps its configuration in the project rather than in
schemes, so it is refused; use `jira project read` and `jira workflow show
--project`. A scheme or screen Jira does not report is shown as `-` with a note
saying why; a project may simply have no notification or issue security
scheme. Jira's default
workflow scheme has no ID, which no note mentions: the scheme and its workflows
are given by name only. Field schemes are read through an API Atlassian marks
experimental, and where a site does not serve it, a note says so (the older
field configuration schemes are not read).

All of these need the *Administer Jira* global permission and only read.

### Writing workflows

```bash
jiraiya jira workflow copy "Gate Workflow" --name "Gate Workflow 2"   # shares the source's transition screens
jiraiya jira workflow copy "Gate Workflow" --name "Gate Workflow 3" --copy-screens   # screens of its own
jiraiya jira workflow export "Gate Workflow 2" --out-file gate.json
$EDITOR gate.json                                                     # change transitions and rules
jiraiya jira workflow update gate.json --dry-run                      # changes, projects, Jira's errors
jiraiya jira workflow update gate.json                                # asks first
jiraiya jira workflow create gate.json --name "Another Gate"          # a new workflow from the file
jiraiya jira workflow validate gate.json --for create --name "Another Gate"
jiraiya jira workflow delete "Another Gate"                           # inactive workflows only
```

`create` and `update` take the document `export` writes: `statuses` and one
workflow. Every write has `--dry-run`, and those of `create` and `update` call
Jira's validation endpoint. These commands are Jira Cloud only; company-managed
workflows need *Administer Jira*.

`update` **replaces** the workflow's statuses and transitions with the file's. A
transition or rule left out is removed, and a description left out is cleared.
It applies at once to every project using the workflow, so it lists what
changes and names those projects before it asks (`--force` skips the question).
The file must still carry the `version` it was exported at: if the workflow has
changed since, the update is refused, and you export it again. An update does
not rename a workflow.

A new transition needs an `id` no other transition has. To add a
status, add it to `statuses` without an `id`, with a `statusReference` that is a
new UUID, and name that reference in the workflow's `statuses` and transitions.

A status is shared by every workflow that uses it, and Jira would give it
whatever name, category and description a create or update sends, clearing a
description left out. So a status with an `id` must be given exactly as the site
has it, or the write is refused. For the same reason an export from another site
needs its IDs replaced: a status without an `id` is created, and field, screen
and group IDs in rules must be ones this site has. Jira ignores some fields it
does not know without saying so (a misspelled `validators` would remove them
all), so jiraiya refuses a field it does not know, and a value of the wrong
shape, such as `conditions` given as a list rather than as a group with an
`operation`. Jira also ignores a status's `deprecated` mark, so a write that
would change one is refused.

To remove a status that issues are in, say where they go: add Jira's
`defaultStatusMappings` (`oldStatusReference`, `newStatusReference`), or
`statusMappings` per project and issue type, to the workflow in the file.
`changeSummary` adds a note to the workflow's history. When Jira moves issues
as a result, `update` waits for its task and reports how it ended (`--timeout`,
`--no-wait`).

A copy **shares the source's transition screens**, unless you ask for
`--copy-screens`. A transition's screen is named by ID in its
`system:transition-screen` rule, and `copy` keeps that ID, so the copy and the
source show the same screen: adding a field to it with `jira screen field add`
changes the transition in both workflows. `copy` and `copy --dry-run` list each
transition that shows a screen (or say there is none), and `jira_workflow_copy`
gives the same list as `shared_screens`.

`copy --copy-screens` (`copy_screens: true` for `jira_workflow_copy`) gives the
new workflow screens of its own. The source workflow and its screens are only
read.

- Each screen the transitions show is copied once, as [`screen
  copy`](#changing-screens-and-screen-schemes) does, so a screen several
  transitions show stays one screen in the copy. A new screen is named
  `<source screen> (<new workflow name>)` and takes the source's description.
- Before anything is written, it reads the screens and refuses a new name that
  a screen already has (whatever its case) or that is longer than 255
  characters, a screen that cannot be copied, and a workflow whose export could
  not be sent back in an update.
- `--dry-run` lists the screens it would make and the transitions it would
  change, and sends no write.
- It copies the workflow, then the screens, then sends the new workflow back
  with an update naming the new screen IDs (without asking, as no project uses
  it yet), and reads it back. If that read fails, a warning says so, and
  `jira_workflow_copy` leaves `shared_screens` out: empty would say that none
  is shared.
- These are several requests with no transaction. If one fails after the
  workflow is made, the error names the workflow and the screens made and how to
  delete them: the workflow first, then the screens. jiraiya deletes nothing
  itself.
- A workflow with no transition screen is only copied.

To give a copy made without the flag screens of its own:

1. Copy each shared screen with `jira screen copy SCREEN_ID --name NAME` (the
   screen IDs are the ones `copy` listed; [Changing
   screens](#changing-screens-and-screen-schemes) says what the copy makes).
   Its output gives the new screen's ID, and `--dry-run` shows the plan first.
2. `export` the copy and change the screen's ID, in the `parameters` of its
   transitions' `transitionScreen` rule, to the new screen's.
3. Run `update` with the file. It lists the change and the projects using the
   workflow before it asks; a copy that no project uses reaches none.

A `--copy-screens` that stopped part-way has made some of the screens already,
and its error names them: each is called `<source screen> (<new workflow
name>)`. Follow the same steps, but in step 1 use those and copy only the ones
still missing. One the error calls incomplete lacks tabs or fields: finish it
with `tab add` and `field add`, or delete it and copy its source again. If the
error says that one more screen may exist, look for it with `jira screen list
--query` before copying that one: if it is there it is empty, so delete it or
fill it.

`copy` takes the source's description unless `--description` is given. `delete`
refuses a workflow that a project or workflow scheme uses, and names them; a
deleted workflow cannot be restored, so export it first. Statuses that a create
or update made stay on the site.

### Writing workflow schemes

A workflow does nothing until a workflow scheme maps issue types to it and a
project uses that scheme:

```bash
jiraiya jira workflow-scheme create --name "Gate scheme" \
  --default-workflow "Gate Workflow" --map "Bug=Gate Bug Workflow"
jiraiya jira workflow-scheme assign PROJ --scheme 10200         # before PROJ has issues
jiraiya jira workflow-scheme update 10200 --unmap Bug --dry-run # projects and status moves
jiraiya jira workflow-scheme update 10200 --unmap Bug --move-status "In Review=In Progress"
jiraiya jira workflow-scheme delete 10200                       # a scheme no project uses
```

Workflows and issue types are given by name or ID. These commands are Jira Cloud
only, for company-managed projects, and need *Administer Jira*. Every write has
`--dry-run`; `update`, `delete` and `assign` ask first (`--force` skips the
question).

**Assign a scheme before creating issues.** Jira assigns a workflow scheme only
to a project without any, and jiraiya refuses a project that has issues: it does
not move issues to another scheme. Change the scheme of such a project in its
settings in Jira.

`update` changes only what it is given and keeps the rest. There is no draft: it
applies **at once to every project using the scheme**, which it names before it
asks. When an issue type's new workflow lacks a status of its old one, Jira asks
where the issues in that status go, whether or not there are any. `--dry-run`
lists those statuses and the choices; answer each with
`--move-status OLD=NEW`, or `--move-status "ISSUETYPE:OLD=NEW"` for one issue
type. A status whose name holds `:` or `=` is given by ID. When Jira has issues
to move, `update` waits for its task (`--timeout`, `--no-wait`) and fails when
the task fails, leaves issues unmoved or has not finished, in which case the
scheme may already be changed.

A scheme for which Jira lists no project is a special case: Jira asks for the
same status moves and then refuses them. jiraiya refuses such a change and says which statuses are
in the way; delete the scheme and create it anew, or edit it in Jira.

A project in the trash still holds its scheme, so Jira refuses to delete that
scheme although it lists no project for it.

### Changing screens and screen schemes

On a company-managed Jira Cloud project, a screen holds fields on tabs, a screen
scheme says which screen is shown to create, edit and view an issue, and an
issue type screen scheme says which screen scheme each issue type uses. All
three can be shared, so one change can show in many projects.

```bash
jiraiya jira screen create --name "PROJ bug screen"          # with one empty tab
jiraiya jira screen copy 10001 --name "PROJ bug screen"      # tabs and fields of 10001, in order
jiraiya jira screen update 10001 --description "Bugs"
jiraiya jira screen delete 10001                             # only while unused
jiraiya jira screen tab add 10001 --name Details
jiraiya jira screen tab rename 10001 Details --name More     # a tab by name or ID
jiraiya jira screen tab move 10001 More --position 0
jiraiya jira screen tab delete 10001 More
jiraiya jira screen field available 10001                    # fields that can be added
jiraiya jira screen field add 10001 duedate --tab Details    # --tab: needed with several tabs
jiraiya jira screen field move 10001 duedate --after summary # or --first|--last|--earlier|--later
jiraiya jira screen field remove 10001 duedate

jiraiya jira screen-scheme list
jiraiya jira screen-scheme create --name "PROJ bugs" --default 10001 --create 10002
jiraiya jira screen-scheme update 10001 --edit 10003 --create none   # none: use the default screen
jiraiya jira screen-scheme delete 10001                      # only while unmapped

jiraiya jira issue-type-screen-scheme list
jiraiya jira issue-type-screen-scheme show 10001             # mappings and projects
jiraiya jira issue-type-screen-scheme create --name PROJ --default 10001 --map 10004=10002
jiraiya jira issue-type-screen-scheme update 10001 --name "PROJ screens"
jiraiya jira issue-type-screen-scheme set-default 10001 10002
jiraiya jira issue-type-screen-scheme map 10001 10004=10002  # ISSUE_TYPE_ID=SCREEN_SCHEME_ID
jiraiya jira issue-type-screen-scheme unmap 10001 10004
jiraiya jira issue-type-screen-scheme assign 10001 PROJ
jiraiya jira issue-type-screen-scheme delete 10001           # only while no project uses it
```

Every command that writes takes `--dry-run`, which prints what the change does,
what it reaches and the request, and sends nothing. Before writing, jiraiya
follows the screen or scheme to the screen schemes, issue type screen schemes,
workflows and projects that use it, and names them. Where a lookup fails or
Jira answers it only in part, the reach is reported as unknown, never as none.

It asks before a change that replaces or removes configuration, and before any
change that reaches more than one project, reaches one through a default scheme,
is to the Default Screen, or whose reach is not known. So adding a field or a tab
to a screen of one project goes ahead without a question, and creating something
never asks. `--force` skips the question; what the change reaches is still
printed.

- Team-managed projects keep their screens in the project, not in schemes: their
  screens are refused, and so is assigning a scheme to them.
- A screen that a screen scheme or a workflow transition uses, a screen scheme
  that an issue type screen scheme maps, and an issue type screen scheme that a
  project uses are not deleted. A project in the trash still counts, so its
  schemes can be deleted only once it is gone for good.
- Workflow drafts are not read, so a screen that only a draft shows is named as
  unused; Jira then refuses to delete it.
- Where the default issue type screen scheme leads to a screen or scheme, the
  archived projects on it are not listed.
- `map` adds mappings only. It refuses an issue type that is already mapped:
  unmap it first.
- `screen field add` puts the field on the screen only, and issue views do not
  show it until it is associated with the projects' field configuration (a field
  already associated stays so); do that in Jira's field settings. Jira's own
  default also changes that configuration for every project the screen reaches,
  one shared with other projects included, so jiraiya sends the add with
  `skipFieldAssociation=true`.
- `screen copy` makes a new screen with the source's tabs, in order, and the
  fields on each tab, in order; its description is the source's unless
  `--description` is given. Jira Cloud has no call that copies a screen, so it
  reads the source (which it does not change) and sends the calls of `screen
  create`, `tab add` and `field add` (with `skipFieldAssociation=true`, as
  above): the new screen's own first tab is renamed to the source's first, and
  one is added for each other. Nothing uses the new screen, so it reaches no
  project and asks nothing. `--dry-run` reads the source and prints the plan and
  the requests. It is several requests, so one can fail after the screen exists:
  the error then names the screen, its tabs and the fields made, and says how to
  remove it (`screen delete`, which Jira allows while nothing uses the screen).
  jiraiya deletes nothing itself; remove it or finish it with `tab add` and
  `field add`. When the copy is done the new screen is read back, and a tab or
  field order that differs from the source's is printed as a warning. Fields
  stay on the screen only, as with `field add`: a field that was not
  associated with the projects' field configuration still needs that.
- Atlassian marks creating, updating and deleting screens experimental.

All of these need the *Administer Jira* global permission.

### Boards and sprints

```bash
jiraiya jira board list --project PROJ --type scrum
jiraiya jira board list --name "web shop"       # boards whose name contains it
jiraiya jira board issues --board-id 1 --jql 'status = "To Do"'
jiraiya jira board issues --board-id 1 --fields "Story Points,Sprint"
jiraiya jira board config --board-id 1          # columns, filter, estimation, rank field
jiraiya jira board compare --board-id 1 --with 2    # where two boards' settings differ
jiraiya jira board epics --board-id 1 --done false  # epics not yet done
jiraiya jira board quick-filters --board-id 1
jiraiya jira board versions --board-id 1 --released false
jiraiya jira board projects --board-id 1
jiraiya jira board create --name "Web shop" --type scrum --filter-id 10040 --project PROJ
jiraiya jira board delete --board-id 1          # asks first

jiraiya jira sprint list --board-id 1 --state active
jiraiya jira sprint read --sprint-id 10
jiraiya jira sprint issues --sprint-id 10
jiraiya jira sprint add --sprint-id 10 --issues PROJ-1,PROJ-2
jiraiya jira sprint create --board-id 1 --name "Sprint 42" \
  --start-date 2027-01-04 --end-date 2027-01-18 --goal "Ship checkout"
jiraiya jira sprint update --sprint-id 10 --state active
jiraiya jira sprint delete --sprint-id 10
jiraiya jira sprint report --sprint-id 10
```

On Jira Cloud, `board issues` and `sprint issues` read the Jira Software API
(`/rest/software/1.0`), as the agile 1.0 listings are deprecated there; with a
Server or Data Center personal access token they read the agile 1.0 listings,
as only those exist there. The Cloud listings come from Jira's search index, so
a change made a moment ago can take a few seconds to show.

`board config` names each column's statuses, as `To Do (10000)`, from Jira's
status list; JSON and YAML give each as `{id, name, category}`, where `category`
is Jira's status category key: `new`, `indeterminate`, `done` or `undefined`. A
status the list does not hold, or every status if the list cannot be read (a
warning is logged), shows its ID alone. `board epics` lists the
epics on a board, with whether each is done; `--done true` or `--done false`
keeps only those that are or are not. A team-managed project's epics have no
name, so the table shows their summary.

`board list --name TEXT` keeps the boards whose name contains the text, and
combines with `--project` and `--type`. Jira does the matching (Jira Cloud
ignores case, and spaces count); a blank value filters nothing.

`board quick-filters` lists a board's quick filters with their JQL. `board
versions` lists the versions of the board's projects (`--released true` or
`false` keeps only those), and `board projects` the projects the board's filter
refers to, and those with an issue on it.

#### Creating and deleting boards

A board shows the issues of a saved filter, so create the filter first
(`jira filter create`), with `ORDER BY Rank` in its JQL so that issues can be
reordered on the board:

```bash
jiraiya jira filter create --name "Web shop" --jql 'project = PROJ ORDER BY Rank'
jiraiya jira board create --name "Web shop" --type kanban --filter-id 10040 \
  --project PROJ --dry-run
```

`--type` is `scrum` or `kanban`. `--project KEY` (the key in Jira's case, or the
project's ID) or `--user` says where the board is located; without either it has
no location. Jira allows two boards of one name, so running a create again makes
a second one: the dry run warns of a board that already has the name, and a
create whose response was lost says that the board may exist.

Only the name, type, filter and location are set: Jira's public API takes no
more. Every other setting is left at Jira's default, which need not be what
another board has, even one whose settings were never changed. That covers the
columns and the statuses mapped to them, column limits, the kanban sub-query,
estimation, quick filters, swimlanes and card layout. As seen on Jira Cloud, a
board created this way has a column for each status category (To Do, In
Progress, Done), all the statuses of a category in it, and two quick filters;
a kanban board also has a backlog column and a sub-query, and a scrum board
estimates in Story Points. A board made with a project from its template can
have other columns, and a team-managed project's board has a column per status.
Change the settings in the board's settings on the site.

#### Comparing boards

```bash
jiraiya jira board compare --board-id 1 --with 2
```

`board compare` reads two boards, writes nothing, and reports where these
differ: the board type, the column names and their order, the statuses mapped to
each column, what column limits count and each column's minimum and maximum, the
kanban sub-query, estimation, the rank field, and the quick filters (names,
order, JQL and descriptions).

It never says that two boards match. The `result` is `different`,
`no_differences_in_compared_settings`, or `incomplete`, when no difference was
found but something could not be read, and the output always says what was left
out:

- swimlanes, card layout and card colours, the issue detail view, working days
  and days in column, the time tracking statistic, board administrators, timeline
  settings and anything else Jira's public API does not expose;
- the saved filters' queries and shares, when the boards use two filters;
- board properties, and a team-managed board's feature toggles;
- which statuses of each board's projects are in no column;
- the boards' names and locations.

Status, quick filter and filter IDs differ between projects, so "the same" means:

- a column's statuses are compared in order, and one status ID on both boards is
  the same status;
- two different status IDs are the same only when the boards use two filters,
  neither ID is in any column of the other board, and their names (case included)
  and status categories are equal. Boards over one filter hold the same issues,
  so there another ID is another status. The output lists the pairs taken to be
  the same. Only their names and categories are equal: if the boards' issues can
  have both statuses, each is shown on one board and not on the other;
- where the IDs differ and nothing else shows a difference, a column is reported
  as not compared when Jira's status list does not give a name and category for
  either one of the two;
- columns and quick filters are matched by name, the second of a repeated name
  with the second;
- the estimation and rank fields are the same when their field IDs are. A kanban
  board has no estimation; when Jira reports none for a scrum or team-managed
  board, estimation is not compared;
- sub-queries and quick filter JQL are compared as text, so `project = AAA` and
  `project = BBB` differ.

In `csv` and `plain` output the columns are `RESULT`, `SETTING`, `BOARD`, `WITH`
and `NOTE`. The first row is the `outcome`, with the result under `SETTING` and
the two board IDs. A row follows for each difference, each setting that could not
be compared, each pair of statuses taken as the same by name (`same by name`) and
each thing not compared. The command exits with status 0 whatever it finds,
unless a read fails: a board's configuration, or any read Jira refuses the
credentials for.

`board delete` cannot be undone. The board's columns, quick filters and other
settings go with it. Its filter and issues are kept, **and so are the sprints
created on it**, in whatever state they were in: they still name the deleted
board as their origin, a board whose filter covers their issues goes on listing
them, and an empty one can then be reached only by its ID. The prompt and
`--dry-run` name them. To have one not outlive the board, delete it first
(`jira sprint delete`, which moves its open issues to the backlog); closing a
sprint keeps it. Jira does not delete the board of a team-managed project.

`board delete` takes the board's ID or its own URL (`.../boards/42`, or
`RapidBoard.jspa?rapidView=42`). A URL of something on the board, such as its
backlog, a report, its settings or one with `?selectedIssue=`, is refused, as is
a `/wiki/` URL.

`sprint add` moves the issues into the sprint, out of any other active or
future sprint. Like the backlog commands below, it sends at most 50 issues per
request, lists each issue Jira did not add (exiting with status 1) and prints
the result for every issue with `-o json` (or `yaml`, `jsonl`).

`sprint update` changes only the fields you give. Jira changes only the name and
goal of a closed sprint and ignores the rest, so on a closed sprint `sprint
update` refuses a new `--state`, `--start-date` or `--end-date` without sending
anything.

#### Current, previous and next sprint

`sprint read` and `sprint issues` take `--board-id` with `--current`,
`--previous` or `--next` in place of `--sprint-id`:

```bash
jiraiya jira sprint read --board-id 1 --current
jiraiya jira sprint issues --board-id 1 --next
```

- `--current` is the board's active sprint. With several (parallel sprints) it
  fails and lists them, so name one by ID.
- `--previous` is the closed sprint that was closed last.
- `--next` is the first future sprint in the board's backlog order.

Only sprints created on the board are picked. A board also lists other boards'
sprints that hold its issues.

#### Sprint report

```bash
jiraiya jira sprint report --sprint-id 10
jiraiya jira sprint report --board-id 1 --previous -o yaml
jiraiya jira sprint report --sprint-id 10 --project OTHER --scan-limit 0
```

`sprint report` (MCP `jira_sprint_report`) says what an active or closed sprint
committed to, completed and carried over. It changes nothing, and is Jira Cloud
only.

| Figure                     | The issues                                                                           |
|----------------------------|--------------------------------------------------------------------------------------|
| `committed`                | In the sprint at its start date and not done by then, estimated as then              |
| `committed_completed`      | Those of `committed` that are `completed`                                            |
| `done_before_start`        | In the sprint at its start date and already done, so not committed to                |
| `added`                    | Put in after the start, estimated as when added; includes those taken out again      |
| `removed`                  | Taken out after the start and not back by the end, estimated as when removed         |
| `completed`                | In the sprint at the end and done, and not already done when they entered it         |
| `completed_outside_sprint` | In the sprint at the end, and done since before they entered it                      |
| `not_completed`            | In the sprint at the end and not done: carried over, for a closed sprint             |
| `carried_in`               | Those of the report that had been in an earlier sprint, since completed              |
| `final_scope`              | In the sprint at the end, also split `by_status_category` (To Do, In Progress, Done) |
| `estimate_change`          | `final_scope - committed - done_before_start - added + removed`, in points           |

The **end** is when a closed sprint was completed, and now for an active one, so
later changes do not alter a closed sprint's report. **Done** means in the last
column with statuses of the board the sprint was created on, as when Jira
completes a sprint. The **estimate** is the field that board estimates with;
`--points-field` names another, and a board that estimates by issue count has
counts alone. Each issue says when it was added or removed, the sprints it was
in earlier and where it went.

Jira's own report also leaves an issue done before the start out of what was
committed. A start date can be earlier than the moment the previous sprint was
completed (a planned date, say). The issues carried over from that sprint then
were not in this one at its start date, so they read as `added` rather than
`committed`; they still count as `carried_in`, and a warning says so.

Jira publishes no report endpoint, so the report is rebuilt from the issues'
histories of the Sprint, status and estimate fields. An issue removed from the
sprint is no longer listed in it, so it is looked for among the issues of the
board's projects, and of the sprint's, that were updated since the sprint
started. `--scan-limit` caps that search (10000 by default, `0` for no limit),
and for a sprint long closed it can be reached. When it is, when an issue or
its history cannot be read, or when the sprint's start date is after it was
completed, the report says `complete: false` (`INCOMPLETE` in a table) with the
reason, and its figures are not to be taken as the sprint's.

Even a complete report cannot know some things, and says so in `limitations`:

- Deleted issues, archived issues and issues you cannot see are not in it.
- An issue removed from the sprint and then moved to a project outside
  `scanned.projects` is missed. Name that project with `--project`. (Jira's
  own burndown report does not show an issue moved to another project at all.)
- The start is the sprint's start date, which can be edited. Jira's own report
  may use the moment the sprint was started, which the API does not give, so
  the two can differ on what was committed.
- The done column and the estimation field are the board's as they are
  configured now, not as they were.
- Jira's search index lags, so a change made in the last moments may be missing.
- Sub-tasks are listed (where Jira lists them in a sprint) but not counted.

#### Closing a sprint

```bash
jiraiya jira sprint close --sprint-id 10 --dry-run      # what would move, and where
jiraiya jira sprint close --sprint-id 10                # to the next sprint
jiraiya jira sprint close --sprint-id 10 --move-to 12   # to another sprint
jiraiya jira sprint close --sprint-id 10 --move-to backlog
```

`sprint close` closes an active sprint and moves its open issues on. A closed
sprint cannot be reopened, so it asks first (`--force` skips the question, and
`--dry-run` changes nothing). If what it would do changes while the question
waits, it closes nothing.

- **Open** means not in the board's last column with statuses, as when Jira
  completes a sprint, whatever the status's category. `--board-id` takes the
  columns, and the next sprint, from another board that shows the sprint; the
  default is the board the sprint was created on.
- **Where they go** is `--move-to`: `next` (the default, as `--next` above), a
  future or active sprint by ID or URL, or `backlog`. With open issues and no
  next sprint, nothing is closed. Nor is anything closed when the future
  sprints cannot be read, or when `--board-id` names a board without sprints.
- **Sub-tasks** go where their parents go. An open sub-task of a completed
  issue cannot be moved by itself and stays with the closed sprint; the command
  names it. A team-managed project's sprint listings do not include sub-tasks,
  so none are named there.

The sprint is closed first and its open issues are added to the other sprint
afterwards, at most 50 per request, so Jira's sprint report lists them as not
completed. (Issues moved out of a sprint before it is closed are reported as
removed from it.) Closing puts open issues in the backlog, so if moving them
fails, the ones not moved are there, and the error gives the `sprint add`
command that moves them, with the `--instance` and `--profile` you used:

- If Jira refuses some issues, or a request, the sprint is closed and those
  issues are in the backlog.
- If no answer comes back, or a server or gateway error does, some or all of
  them may have been moved. The error says so, and how to see which.
- The issues are also named on standard error before anything changes, in case
  the command is stopped in between. Running `sprint close` again on a closed
  sprint closes nothing, and says how to search for unfinished issues left in
  the backlog.

Jira lists a sprint's issues from its search index, so an issue added to or
removed from the sprint in the last few seconds can be missed or still counted.
An issue you cannot see is not moved either: it goes to the backlog.

#### Swapping sprints

```bash
jiraiya jira sprint swap --sprint-id 11 --with 12
```

`sprint swap` exchanges the places of two sprints in the backlog order, which
changes which one is next. Each keeps its name, dates and issues. A closed
sprint is refused. Running it again swaps them back.

#### Backlog and ranking

```bash
jiraiya jira board backlog --board-id 1                        # in rank order
jiraiya jira board backlog --board-id 1 --jql 'type = Bug'
jiraiya jira backlog add --issues PROJ-1,PROJ-2                # out of their sprints
jiraiya jira backlog add --issues PROJ-1 --board-id 1 --before PROJ-7
jiraiya jira board add --board-id 1 --issues PROJ-3            # from the backlog onto the board
jiraiya jira rank --issues PROJ-4,PROJ-5 --after PROJ-2
```

- `board backlog` lists the incomplete issues that are in no active or future
  sprint. A JQL `ORDER BY` replaces the rank order. On Jira Cloud it reads the
  Jira Software backlog API; with a Server or Data Center personal access token
  it reads the agile API's board backlog, as only that exists there. The Cloud
  listing comes from Jira's search index, so it can take a few seconds to show
  a move or rank just made.
- `backlog add` without `--board-id` takes the issues out of their active and
  future sprints. With `--board-id` it moves them to that board's backlog (they
  must be on the board) and can rank them with `--before` or `--after`.
- `board add` moves issues from a board's backlog onto the board, or for a
  kanban board with a backlog, into its first column. It also takes `--before`
  and `--after`.
- `rank` places the issues, in the order given, immediately before or after
  another issue, using the board's rank field.
- These commands send at most 50 issues per request and split longer lists,
  keeping the given order. Jira can move or rank some issues of a request and
  not others: the command lists each issue that failed, with Jira's reason, and
  exits with status 1. If a later request fails outright, the error says how
  many issues earlier requests had already moved, which issues those requests
  carried ("the first 50 given, PROJ-1 to PROJ-50") and which of them Jira did
  not move. `-o json` (or `yaml`, `jsonl`) prints the result for every issue.

### Epic progress and hierarchy

```bash
jiraiya jira epic progress PROJ-1 PROJ-2                   # specific epics (or issue URLs)
jiraiya jira epic progress --project PROJ                  # all epics in a project
jiraiya jira epic progress --board-id 1 --done false       # incomplete epics on a board
jiraiya jira epic progress --project PROJ --include-subtasks
jiraiya jira epic progress PROJ-1 --points-field "Story Points" -o yaml
```

`epic progress` shows each selected epic's children, issue-count and story-point
progress broken down by Jira status category (`To Do`, `In Progress`, `Done`),
and cross-project dependencies from issue links (Jira Cloud only).

- Select epics by explicit keys (or issue URLs), `--project` (reads the
  project's level-1 issue types and searches with JQL, bounded by `--limit`),
  or `--board-id` (reads the board's epics, optionally filtered with
  `--done true|false`, bounded by `--limit`).
- Story points are auto-detected from Jira's custom fields (handling both
  company-managed `"Story Points"` and team-managed `"Story point estimate"`).
  Pass `--points-field` with a field ID or display name to force a specific
  numeric field; when the site has no story-points field, point totals are
  omitted.
- `--include-subtasks` also fetches sub-tasks beneath each epic's direct
  children and reports a separate sub-task progress roll-up so story-level
  totals are never double-counted.
- Issue links pointing into another project are listed as cross-project
  dependencies on each epic (deduplicated by link ID), and children belonging
  to another project are flagged.
- `-o table` prints a summary table followed by each epic's hierarchy tree and
  dependencies; `-o csv` and `-o plain` write one fixed-column summary row per
  epic; `-o json`, `-o yaml` and `-o jsonl` emit the full structured report
  (one epic per line for `jsonl`). When explicit keys are given and some do not
  exist or cannot be seen, the others are still output, the missing keys are
  reported, and the command exits non-zero.

### Links

```bash
jiraiya jira link list PROJ-123                  # shows link IDs
jiraiya jira link types
jiraiya jira link create --type Blocks --inward PROJ-1 --outward PROJ-2   # PROJ-1 blocks PROJ-2
jiraiya jira link remove --link-id 12345
jiraiya jira link parent --parent PROJ-1 --child PROJ-2   # epic to story, story to sub-task
jiraiya jira link parent --remove --child PROJ-2          # take the story out of its epic
```

`--epic` and `--issue` are accepted for `--parent` and `--child`. A sub-task's
parent cannot be removed; Jira refuses it.

`link create` can send a comment (JFM) with the new link:

```bash
jiraiya jira link create --type Blocks --inward PROJ-1 --outward PROJ-2 \
  --comment "Waiting on the schema change." --dry-run
jiraiya jira link create --type Blocks --inward PROJ-1 --outward PROJ-2 \
  --comment "Waiting on the schema change."
```

- **The comment goes to the `--inward` issue** (`PROJ-1` above). Jira Cloud
  was seen to add it there, although Atlassian's description of the operation
  says the outward issue
  ([JRACLOUD-98338](https://jira.atlassian.com/browse/JRACLOUD-98338)).
  Jira does not return the comment's ID; `comment list` shows it.
- **Running the command again adds the comment again.** Jira does not make a
  second link, but does add the comment.
- **A refused comment may leave the link behind.** Atlassian's description says
  that a comment Jira refuses leaves no link, but Jira Cloud was seen to
  create the link and answer `400` for the comment. The error says to check
  with `link list`; running the command again with a comment Jira takes adds it
  without making a second link.
- It takes no visibility restriction and cannot be internal: for either, create
  the link without a comment, then use [`comment add`](#comments).
- On a Service Management project it is public, [which is warned
  of](#comments-on-a-service-management-project).
- `--dry-run` prints the request without sending it. With `--comment` it reads
  both issues' project types, and warns as the command would.
- Server and Data Center take no comment here; a link without one works.

Remote links point at pages outside Jira:

```bash
jiraiya jira link remote list PROJ-123
jiraiya jira link remote create PROJ-123 --url https://example.com/design \
  --title "Design document" --relationship "relates to"
jiraiya jira link remote delete PROJ-123 --link-id 10010
```

`remote create` also takes `--summary`, `--global-id`, `--application-type` and
`--application-name`; reusing a global ID updates that link instead of adding
another, and says `Updated remote link` rather than `Added remote link`. An
update replaces every field of the link: a `--summary` or `--relationship` it
does not give again is removed.

To link a Confluence Cloud page so Jira places it in the issue's Confluence
pages panel (`application.type = com.atlassian.confluence`) rather than generic
web links, use `jira link confluence`:

```bash
jiraiya jira link confluence PROJ-123 123456
jiraiya jira link confluence PROJ-123 https://your-site.atlassian.net/wiki/spaces/ENG/pages/123456/Design \
  --relationship "Wiki Page" --summary "Architecture notes" --dry-run
```

`jira link confluence` resolves the page's canonical URL and title from
Confluence (override with `--title`), sets `application.type` to
`com.atlassian.confluence` and `application.name` to `System Confluence`
(override with `--application-name`), defaults `--relationship` to `Wiki Page`,
and sets `globalId` to `appId=<id>&pageId=<page>` when `--app-id` is supplied
or `pageId=<page>` otherwise so repeated calls update the existing link.
`--dry-run` reads the Confluence page metadata and prints the request without
posting to Jira.

### Labels, components and versions

`jira label` lists labels across a Jira Cloud site and adds or removes single
labels on an issue, leaving the issue's other labels alone:

```bash
jiraiya jira label list
jiraiya jira label list --search back --limit 20
jiraiya jira label list --limit 0 -o plain
jiraiya jira label add PROJ-123 --labels backend,urgent
jiraiya jira label remove PROJ-123 --labels stale
```

`label list` pages `GET /rest/api/3/label` (Jira Cloud only; mirrors
`jira_label_list`), defaults to 50 labels (`--limit 0` for all), and supports
case-insensitive substring filtering via `--search`. Both `label add` and `label remove` read the issue's labels first, to report what changed. `label add`
reports the labels it added and those already on the issue, and refuses a label
containing a space, which Jira rejects. `label remove` asks about only the
labels the issue has, and names those it does not have; when it has none of
them, nothing is sent. Labels are case-sensitive: `INV-A` and `inv-a`
are different labels. The MCP tools report the same, as `added` and
`already_present`, or `removed` and `not_present`.

Components and versions belong to a project:

```bash
jiraiya jira component list --project PROJ
jiraiya jira component create --project PROJ --name Backend --description "Server side"
jiraiya jira component create --project PROJ --name API --lead me --assignee-type component-lead
jiraiya jira component update 10000 --name "Backend services"
jiraiya jira component update 10000 --clear-lead --assignee-type project-default
jiraiya jira component delete 10000 --move-issues-to 10001

jiraiya jira version list --project PROJ --unreleased      # also --released, --archived, --unarchived
jiraiya jira version show 10000                            # with its issue counts
jiraiya jira version related-work 10000                    # linked docs, designs, issues (Cloud)
jiraiya jira version release-notes 10000                   # JFM release notes grouped by issue type
jiraiya jira version release-notes 10000 --group-by status --resolved-only --out-file release.md
jiraiya jira version release-notes 10000 | jiraiya confluence create --space DOCS --title "Release 1.0.0"
jiraiya jira version create --project PROJ --name 1.0.0 --release-date 2027-02-01
jiraiya jira version edit 10000 --start-date 2027-01-04 --description "First release"
jiraiya jira version edit 10000 --clear-release-date       # also --clear-start-date
jiraiya jira version release 10000 --release-date 2027-02-01
jiraiya jira version release 10000 --require-resolved      # refuse while issues are unresolved
jiraiya jira version release 10000 --move-unfixed-issues-to 10001
jiraiya jira version unrelease 10000
jiraiya jira version archive 10000
jiraiya jira version unarchive 10000
jiraiya jira version rename 10000 1.0.1 --description "Patch release"
jiraiya jira version merge 10000 --into 10001
jiraiya jira version delete 10000 --move-fix-issues-to 10001
jiraiya jira version delete 10000 --move-custom-field customfield_10010=10001
```

A component's lead and default assignee are set by `component create` and
`component update`:

- `--lead` takes an account ID (`jira user search` finds it) or `me`; on Jira
  Server and Data Center it takes a user name or `me`. `component update
  --clear-lead` removes the lead. An empty `--lead ""` is refused, so an unset
  shell variable cannot remove one.
- `--assignee-type` says whom new issues of the component are assigned:
  `project-default`, `component-lead`, `project-lead` or `unassigned`. Jira's
  spellings (`COMPONENT_LEAD`), which `component list` shows, are accepted too.
- Jira keeps an assignee type it cannot apply, such as `component-lead` on a
  component with no lead, and applies another. A create or update that changes
  the lead or the type warns of that, and `component list` shows
  `(applies …)` beside the type (`real_assignee_type` in YAML and JSON).
- If Jira's answer to an update does not show the new lead or type, the command
  fails and says so. A create warns instead, since the component exists.
- Jira answers a write naming a lead it does not know with an error, yet saves
  the rest of it: the component is created, or renamed. So the lead is looked
  up first, and nothing is changed when there is no such user. Should Jira
  refuse the lead all the same, the error says that the rest may have been
  saved.

`version create` also takes `--description`, `--start-date`, `--released` and
`--archived`. `version edit` takes any of `--name`, `--description`,
`--start-date` and `--release-date`, and leaves the others as they are.
`--clear-start-date` and `--clear-release-date` remove a date; each can be
combined with other changes, but not with the flag that sets the same date. An
empty date (`--release-date ""`) is refused, so an unset shell variable cannot
remove one. If Jira's answer to the edit still has a date you removed, the
command fails and says so.

`version show` lists how many issues have the version in Fix versions
(`fixed`), in Affects versions (`affected`) and in version-picker custom fields
(`in_custom_fields`, then one line per field), and how many of the version's
issues are unresolved. `version related-work` lists the related work links
attached to a Jira Cloud version (documentation, designs, linked issues).
`version release-notes` fetches the version, its issues (`fixVersion =
VERSION_ID ORDER BY key ASC`) and its related work, and renders JFM markdown
release notes ready to read, save (`--out-file`) or pipe into `confluence
create`. Pass `--group-by type|status|priority|none` to choose the section
grouping (default `type`), `--resolved-only` to include only resolved issues,
`--no-related-work` to skip the `/relatedwork` request, `--limit N` to cap the
number of issues (`0` for all), and `--format jfm|yaml|json` for structured
output alongside the rendered markdown. Both `related-work` and `release-notes`
are Jira Cloud only. `version release` counts the unresolved issues first:
`--move-unfixed-issues-to VERSION_ID` moves them to another version as part of
the release, `--require-resolved` refuses the release and changes nothing while
any remain, and without either the command releases the version and warns on
stderr with the count. `--require-resolved` and `--move-unfixed-issues-to`
cannot be combined. If the count cannot be read, `release` warns and goes
ahead, and `--require-resolved` refuses. `--dry-run` reads the version (and any
target version) and its unresolved count, and prints the `PUT` request it would
send without releasing. The count is read just before the release, so an issue
reopened at that moment is not caught.

`version merge VERSION_ID --into TARGET_ID` merges `VERSION_ID` into
`TARGET_ID`: Jira permanently deletes `VERSION_ID` and replaces it in Fix
versions with `TARGET_ID`, clearing Affects versions references. Because it
deletes `VERSION_ID`, it asks for confirmation first (`--force` skips the
prompt, `--dry-run` previews after reading both versions). Use `version delete`
when Affects versions or version-picker custom fields also need to be moved.

`version delete` clears the version from the issues that hold it, unless you
name a version to move them to: `--move-fix-issues-to`,
`--move-affected-issues-to`, and `--move-custom-field FIELD=VERSION` (repeat it
per field) for version-picker custom fields. On Jira Cloud it uses Jira's
delete-and-replace endpoint. With a Server or Data Center personal access token
it uses the older delete, which cannot move custom fields, so
`--move-custom-field` is refused there.

### Watchers and worklogs

```bash
jiraiya jira watcher list PROJ-123
jiraiya jira watcher add PROJ-123 --user ACCOUNT_ID
jiraiya jira watcher remove PROJ-123 --user ACCOUNT_ID

jiraiya jira worklog list PROJ-123                       # shows worklog IDs
jiraiya jira worklog timesheet --from 2027-01-01 --to 2027-01-07
jiraiya jira worklog timesheet --from 2027-01-01 --user all --project PROJ --group-by issue
jiraiya jira worklog add PROJ-123 --time-spent "2h 30m" --comment "Investigated *login*"
jiraiya jira worklog add PROJ-123 --time-spent 1d --started 2027-01-04T09:00:00+10:00
jiraiya jira worklog add PROJ-123 --time-spent 1h --started 2027-01-04T09:00   # your Jira time zone
jiraiya jira worklog edit PROJ-123 10010 --time-spent 3h
jiraiya jira worklog delete PROJ-123 10010

# Remaining estimate, notification and visibility
jiraiya jira worklog add PROJ-123 --time-spent 2h --adjust-estimate new --new-estimate 1d
jiraiya jira worklog add PROJ-123 --time-spent 2h --adjust-estimate manual --reduce-by 1h
jiraiya jira worklog add PROJ-123 --time-spent 30m --adjust-estimate leave --no-notify
jiraiya jira worklog add PROJ-123 --time-spent 1h \
  --visibility-type role --visibility-value Administrators
jiraiya jira worklog edit PROJ-123 10010 --clear-visibility
jiraiya jira worklog delete PROJ-123 10010 --adjust-estimate manual --increase-by 2h
```

For watchers, `--user` takes an account ID, not a name or email address:
`jira user search` finds one, and an account ID Jira does not know is reported
as such. On Server and Data Center it takes the user name instead. Adding a user
who already watches the issue, or removing one who does not, changes nothing and
says so.

`--started` takes an ISO 8601 / RFC 3339 calendar date or date-time, and
jiraiya sends it in the one form Jira accepts, `yyyy-MM-ddTHH:mm:ss.SSS±hhmm`:

| `--started`                                            | Means                                                                    |
|--------------------------------------------------------|--------------------------------------------------------------------------|
| `2027-01-04T09:00:00+10:00`, `2027-01-04T09:00Z`       | That time at that offset (`Z` is UTC), sent with the same offset         |
| `2027-01-04T09:00:00.000+1000` (Jira's own form)       | Sent unchanged                                                           |
| `2027-01-04T09:00`, `2027-01-04T09:00:00`              | That time in your Jira profile's time zone, the zone Jira shows you      |
| `2027-01-04`                                           | The start of that day in your Jira profile's time zone                   |

A start time without an offset reads your profile's time zone from Jira (one
more request); the machine's own time zone is never used. jiraiya refuses,
before writing anything, a time without an offset when your profile names no
time zone, and one your time zone skips or repeats at a daylight-saving change:
give the offset instead. It also refuses an offset beyond the 18 hours Jira
takes. Fractions of a second beyond milliseconds are dropped.
`jira_worklog_add` and `jira_worklog_update` take `started` the same way.

`worklog list` names each worklog's author. With `-o json` or `-o yaml`, each
worklog also has its author's account ID (`author_account_id`).

`worklog timesheet` lists worklogs across issues for a calendar date range
(`--from YYYY-MM-DD`, inclusive; `--to YYYY-MM-DD`, inclusive, defaulting to
today in your Jira profile's time zone or UTC when none is set). `--user`
defaults to `me` (the authenticated caller) and also accepts `all` (every
user), an account ID, or an exact display name or email. `--project` (key or
project URL) and `--jql` (filter conditions only, without `ORDER BY`) narrow
candidate issues; `--max-issues` caps how many candidate issues are scanned
(default `500`, `0` for unlimited), and `has_more` plus a table footnote warn
when the cap is reached so totals only cover scanned issues. `--group-by`
switches table, CSV and plain output between individual entries (`none`,
default) and subtotals by `issue`, `date` or `author`; `-o json` and `-o yaml`
always include both individual entries and all three breakdowns, with totals
formatted in hours, minutes and seconds alongside exact `total_seconds` (Jira
Cloud only).

`worklog edit` changes only the values you give. `--comment` takes JFM
Markdown, as `comment add` does, and `worklog list` shows each comment in the
same form, so a listed comment can be passed back to `worklog edit --comment`
unchanged. Escape a character you mean literally (`\*`). On `worklog edit`,
`--comment ""` clears the comment.

A comment that `worklog list` cannot render as JFM is not shown as empty: the
table shows `[ADF content]` (as `comment list` does), the JSON/YAML output has
`comment_unrendered`, with the reason, instead of `comment`, and a warning on
stderr names the worklog. `worklog edit --comment` replaces such a comment.

By default Jira adjusts the issue's remaining estimate itself: logging work
reduces it by the time logged, editing a worklog by the change, and deleting
one increases it by the time removed. `--adjust-estimate` changes that on
`add`, `edit` and `delete`: `leave` keeps the estimate, `new` sets it to
`--new-estimate`, and `manual` reduces it by `--reduce-by` (`add`) or increases
it by `--increase-by` (`delete`); `edit` has no `manual`, and
`edit --adjust-estimate new --new-estimate 1d` with no other change sets just
the estimate. A duration flag without its mode, or a mode without its
duration, is refused before anything is sent. `--no-notify` keeps Jira from
emailing the issue's watchers, and `delete` names the estimate change and
`--no-notify` in its prompt and dry run.

`--visibility-type role|group` restricts a worklog on `add` and `edit`, with
`--visibility-value NAME` for a role or group name, or `--visibility-id ID`
for a group ID. A role is given by name only.
`worklog list` adds a `VISIBLE TO` column to the table when a listed worklog is
restricted (`csv` and `plain` always have it), and its JSON and YAML output carry Jira's `visibility` object. Jira refuses a
group restriction when group-level visibility is turned off for the site.
`worklog edit --clear-visibility` removes a restriction (on its own, or with
other changes); an `edit` without either flag keeps the current one.
`worklog add` prints the new worklog's ID and the restriction Jira applied,
and fails if Jira did not apply the one asked for (no restriction, or a
different group or role); `worklog edit` likewise fails if Jira's answer does
not show the restriction asked for or still shows one asked to be removed. The
MCP `jira_worklog_add` and `jira_worklog_update` tools check the same way, and
return the worklog as Jira returned it (`id`, `time_spent`, `visibility`, ...)
next to `status: ok`.

### Votes

```bash
jiraiya jira vote list PROJ-123      # the count, whether you have voted, and the voters
jiraiya jira vote add PROJ-123
jiraiya jira vote remove PROJ-123
```

A vote is always your own, so these commands take no user. Voting again, or
withdrawing a vote you have not cast, changes nothing and says so. Jira lists
voters only to users allowed to see them; when it shows fewer than the count,
`vote list` says so. Jira refuses to change a vote on a resolved issue, and
every vote when voting is turned off for the site (the "Allow users to vote on
issues" option). The error names these causes and keeps Jira's own message.

### Attachments

```bash
jiraiya jira attachment list PROJ-123                            # ID, size, type, name
jiraiya jira attachment upload PROJ-123 build.log screenshot.png
jiraiya jira attachment download PROJ-123 --output-dir ./files
jiraiya jira attachment download PROJ-123 --filter screenshot    # part of a file name
jiraiya jira attachment images PROJ-123 --output-dir ./images    # PNG, JPEG, GIF, SVG, WebP
jiraiya jira attachment delete 10042
```

`list` shows the attachment IDs that `delete` takes, without downloading
anything.

`upload` prints, under each attachment, a `jfm:` line with the image that
embeds it in a comment or description (`![name](){type=file id=… collection=}`).
To embed an attachment without copying that line, write
`![alt](attachment:<id or filename>)` in the body of `jira comment add`,
`jira comment edit` or `jira write`; with `--upload-images`, an image given by
a local path, relative to the input file, is uploaded and embedded too. Only
an image file inside the input file's directory is uploaded (an absolute path,
a symbolic link or a path leading out of it is refused), and `jira write` lists
the files and asks before uploading them unless `--force`. The body is checked
before anything is uploaded, so a write refused for a reason known by then
uploads nothing. A successful upload prints a `note:` line, and the question
before the write says that the uploaded images stay if you answer no. Each
image is read from the file that was checked, before you are asked, and all the
new images of the body are held in memory until they are uploaded, so the
command needs as much memory as they total:

```bash
jiraiya jira comment add PROJ-123 notes.md                    # ![Step 1](attachment:shot.png)
jiraiya jira comment add PROJ-123 notes.md --upload-images    # ![Step 1](img/shot.png)
```

`jira patch`, `jira comment patch` (in the section's new content) and
`jira edit` do the same, with `--upload-images` too; for `jira edit` a local
path is relative to the directory of the document being edited (see
[Editing in your editor](#editing-in-your-editor)).

A reference to no attachment of the issue fails, and nothing is sent. See
"Embedding attachments by name" in the [JFM specification](specs/jfm.md).
`create` and the rest embed no attachment by name and refuse a new
`attachment:` image before writing anything, so create the issue or page
without it, upload the file, and add the image with one of those above.

`download` and `images` write to the current directory unless `--output-dir` is
given. They never replace a file: if any destination exists, nothing is
downloaded, unless `--overwrite` is passed. Attachments that share a name are
each saved, with the attachment ID in the file name. A name is the final path
component of the attachment's name, without
[control and bidirectional characters](#text-from-the-site-in-your-terminal),
and on Windows it is [changed to one a file can have](#attachment-file-names-on-windows).

#### Attachment file names on Windows

On Windows, every command and MCP tool that names a downloaded file after an
attachment changes a name that Windows would refuse, or store as something else:

- `<`, `>`, `:`, `"`, `|`, `?` and `*` become `_`;
- spaces and dots at the end are dropped;
- a name whose part before the first dot is a device's, such as `NUL`, `CON.txt`
  or `COM1`, gets `_` in front.

Attachments of one download whose names then match are told apart by their IDs,
as other shared names are. A path you give yourself, such as `--out-file`, is
used as it is, and `jira clone --with-attachments` gives the copy the name the
site holds. Names on other systems are not changed in these ways.

### Users

```bash
jiraiya jira user search --query "alice"                # display name or email
jiraiya jira user get --account-id ACCOUNT_ID           # repeat for several
jiraiya jira user assignable --issue PROJ-123           # who can be assigned it
jiraiya jira user assignable --project PROJ --query al  # ... a new issue in PROJ
jiraiya jira user assignable --project PROJ,OTHER       # ... issues in both
jiraiya jira user assignable --issue PROJ-123 --account-id ACCOUNT_ID  # can they?
```

Jira matches the query against the start of each word of a display name
(`al` finds "Alice Smith", `lic` does not), and a full email address also finds
its user; it is not a substring search on the name.

`user search` finds every matching account on the site, including deactivated
users, app accounts and users who cannot be assigned issues. `user assignable`
lists only the users Jira accepts as the assignee: of an issue with `--issue`,
or of a new issue in a project with `--project` (a key, case-sensitive; several
comma-separated keys list the users who can be assigned issues in those
projects). Without `--query` it lists all of them. `--account-id` checks one
account, which is listed only if it can be assigned. Jira leaves app accounts out
of the list even when they can be assigned, so check one by `--account-id` and
assign it with `jira write --assignee <account ID>`. Jira looks at no more than
the first thousand users and filters each page after taking it, so a page with
few users or none is not the end. Unless the first page of a hundred fills
`--limit`, the command reads the other nine up to the thousandth user at once.
Resolving an `assignee:` does the same.

On Server and Data Center, users have a user name (`name`) and a key rather than
an account ID, and tables show a `USERNAME` column. Wherever these commands take
an account ID (`--account-id`, `--user`, `user:` shares), give the user name
there. `user search --query` matches the start of a user name, display name or
email, and lists deactivated users too, as on Cloud. `user assignable` reads
pages of a hundred one after another, since Data Center 9 documents no
`startAt` for it: it stops at a short page, at a page that brings no new user,
or at the thousandth user.

A document's `assignee:` (a display name or email) is resolved the same way:
among the users who can be assigned the issue on `jira write`, and among those
who can be assigned issues in the project on `jira create`. An email matches only
where Jira shows it to you; for a user who hides theirs, give the account ID in
`assignee_account_id:` (Server and Data Center have none; see
[Jira Server and Data Center](#jira-server-and-data-center)).
[`jira assign`](#assigning-issues) resolves a name the same way. Since that list
leaves out app accounts, a name that matches no one in it is looked up as
`user search` does (among its first thousand users), each active account it
names is checked by account ID, and the one Jira confirms can be assigned is
used. So an app account Jira accepts as the assignee is found by name, and one
it would refuse is not. When no single one matches, the error says so, lists
each user the name matches when there are several (name, email when Jira shows
it, and account ID), counts the accounts of that name Jira refused, and names
the `user assignable` command that lists the users.

### Groups

```bash
jiraiya jira group search                      # list groups (up to --limit)
jiraiya jira group search --query dev          # substring match, ignoring case
jiraiya jira group members developers          # members of a group by name
jiraiya jira group members --group-id GROUP_ID --include-inactive
```

- `group search` lists or searches Jira Cloud groups by substring, returning
  each group's name and immutable `group_id` (usable with comment/worklog
  `--visibility-type group`, `jira notify --group`, and filter shares).
  `--limit 0` requests up to Jira's picker cap of 1000 groups.
- `group members` lists the users in a group, selected by name or `--group-id`,
  with pagination (`--limit 0` fetches all pages). Pass `--include-inactive` to
  include deactivated accounts. Requires the *Administer Jira* global
  permission.
- Both commands are Jira Cloud only.

### History and development information

```bash
jiraiya jira changelog PROJ-1,PROJ-2

jiraiya jira time-in-status PROJ-1 PROJ-2               # time per status, lead & cycle time
jiraiya jira time-in-status --jql 'project = PROJ' --limit 50
jiraiya jira time-in-status PROJ-1 --start-status 'In Progress' --done-status 'Ready for QA'

jiraiya jira dev PROJ-123                               # pull requests, branches, repositories
jiraiya jira dev PROJ-123 --type pullrequest --app GitHub
jiraiya jira dev PROJ-123 --summary                     # counts only
```

`jira changelog` lists each issue's changes oldest first. `--limit` (default 50,
`0` for all) keeps the newest, and a warning on stderr says how many older ones
were left out; `jira comment list --limit` does the same for comments.

`jira changelog` reads every key it is given, once each. If some cannot be read,
the others are still output, each failed key is named with its reason in the
error, and in JSON or YAML output it has an `error` entry in place of `entries`.
The command then exits non-zero.

On Jira Cloud, two or more keys are read together with Jira's bulk changelog
endpoint: one request maps up to 100 keys to issue IDs (and more where
[moved or missing keys](#reading-issues) call for them), then the changelogs of
up to 1000 issues are read page by page. `--limit` still keeps each issue's newest
changes. Times from the bulk endpoint are in UTC (`2026-04-01T10:00:00.000Z`),
whereas a single issue's changelog uses the time zone of your Jira profile. An
error from a bulk request (rejected credentials, an unreachable site, a server
error) fails the whole run. A single key, or several keys with a personal access
token, are read one at a time, and there such an error stops at the key where it
happened, after the issues read before it are output.

The `jira_changelog` MCP tool reads one issue, and `jira_changelog_many` reads
several, as the command does. JSON and YAML output give each
change's author by name (`author`) and account ID (`author_account_id`), which is
null for a change Jira made itself, and on Jira Server and Data Center, which
have no account IDs. There each change with an author also gives their user name
(`author_name`, in JSON and YAML output; Cloud's output has no such key). Those
read an issue's whole history in one request and apply `--limit` to it, keeping
the oldest changes, as Cloud's paging does.

`jira time-in-status` computes per-status durations, visit counts, issue age,
lead time and cycle time from issue creation timestamps and status changelogs
(Jira Cloud only; mirrors `jira_time_in_status`). Pass one or more keys (space-
or comma-separated, or issue URLs) or `--jql` (with `--limit`, default 50, `0`
for unlimited). It reads issue metadata in bulk (or directly from `search/jql`)
and fetches only status changes via `POST /rest/api/3/changelog/bulkfetch`
(`fieldIds: ["status"]`). By default, cycle time begins on the first entry into
an `indeterminate` (In Progress) status and lead/cycle time complete on entering
the final contiguous `done` stretch (reopened issues not currently in a `done`
status have no completion time); pass `--start-status` or `--done-status` (names
or IDs) to override either boundary. Multi-issue runs add a cohort summary with
`min`, `median`, `p85`, `mean` and `max` lead and cycle times plus per-status
totals, means and medians. All durations are elapsed wall-clock time (24-hour
days), reported both as human-readable strings and exact integer seconds.
Missing or unreadable keys are listed in `errors` without stopping the rest, and
the command exits non-zero.

`jira dev` shows what Jira has from its development integrations, such as GitHub
or Bitbucket. It is not supported with an [OAuth login](oauth.md#what-oauth-cannot-do):
use an API token.

### Checking permissions

`jira permissions` checks what the authenticated user is allowed to do before
trying an action (`GET /rest/api/3/mypermissions`, Jira Cloud only):

```bash
jiraiya jira permissions                                      # global / any-project permissions
jiraiya jira permissions --project PROJ                       # standard project/issue permissions
jiraiya jira permissions --issue PROJ-123                     # permissions on one issue
jiraiya jira permissions --issue PROJ-123 -p EDIT_ISSUES,DELETE_ISSUES
jiraiya jira permissions --project PROJ -o yaml
```

Pass `--project` or `--issue` (keys, numeric IDs, or pasted URLs), not both, or
omit both for a global check. `--permission` (`-p`) is repeatable and
comma-separated; omitting it checks a curated set of standard Jira Cloud
permissions for the chosen scope. Structured output (`-o yaml` or `-o json`)
includes `all_allowed` alongside each permission's `key`, `name`, `type`,
optional `description`, and `have_permission`.

### Jira Server and Data Center

With a personal access token (`--auth-mode bearer`, `ATLASSIAN_PAT`), jiraiya
treats the site as Jira Server or Data Center. Those serve REST API v2
(`/rest/api/2`), not Cloud's v3. They take rich text as wiki markup rather than
ADF, and they name users by user name rather than account ID. A command either
calls the v2 endpoint, or is refused before anything is sent:

```text
Error: Reading a Jira issue is not supported on Jira Server/Data Center yet: it reads or writes rich text as ADF, and Server and Data Center use wiki markup instead (`--format wiki`, MCP `format: "wiki"`, on `jira read`, `write`, `create` and `comment list/read/add/edit` passes it through as it is), so nothing was sent. See "Jira Server and Data Center" in the user guide for what works there
```

These commands, and their MCP tools, work with a personal access token:

| Area                    | Commands                                                                                                                                                                                       |
|-------------------------|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Issues                  | `search` (and `--count`), `edit-meta`, `changelog`, `delete`, `label add/remove`, `link create` (without a comment), `link list/remove/types`, `link remote create/list/delete`                 |
| Transitions             | `transition list`, and `transition execute` without a comment or a rich-text field (user-valued custom fields take user names; the system assignee and reporter cannot be set)                 |
| Rich text               | `read`, `write`, `create` and `comment list/read/add/edit`, with [`--format wiki`](#wiki-markup-on-server-and-data-center) only                                                                           |
| Comments and worklogs   | `comment delete`, `worklog add` and `worklog edit` without a comment (the reply shows none), `worklog delete`                                                                                  |
| Notifications           | `notify` (`--user` takes user names)                                                                                                                                                           |
| Votes                   | `vote list/add/remove` (voters are named by user name there)                                                                                                                                   |
| Users and watchers      | `user search/get/assignable`, `watcher list/add/remove`, `assign` (by user name: see below)                                                                                                    |
| Attachments             | `attachment list/upload/download/delete`                                                                                                                                                       |
| Projects and fields     | `project list`, `project read`, `project issue-types`, `project statuses`, `project create-meta`, `field list`, `priority list` (`--project` needs Data Center 9 or later), `resolution list`  |
| JQL                     | `jql fields`, `jql functions`, `jql suggest`                                                                                                                                                   |
| Versions and components | `version` (`list`, `show`, `create`, `edit`, `release`, `unrelease`, `archive`, `unarchive`, `rename`, `merge`, `delete`) and every `component` command                                        |
| Boards and sprints      | every `board`, `sprint`, `backlog` and `rank` command (agile 1.0)                                                                                                                              |
| Filters                 | `filter show/create/update/delete` without shares or editors, `filter list --favourite`, `filter favourite/unfavourite`, `filter share list/add/remove` (and `--edit`), `filter share default` |
| Other                   | `auth status`                                                                                                                                                                                  |

`open`, `read --web` and `search --web`
[open the browser](#opening-in-the-browser) without sending a request, so they
work too.

These are refused until each gets its Server/Data Center form:

- **Rich text** (ADF on Cloud, wiki markup there): without
  [`--format wiki`](#wiki-markup-on-server-and-data-center), `read`, `write`,
  `create` and `comment list/read/add/edit`; with any format, `patch`, `edit`,
  `clone`, `comment patch`,
  `worklog list/timesheet`, and a comment on `link create`,
  `transition execute`, `worklog add` or `worklog edit`.
- **Cloud-only endpoints**: `read` with several keys (MCP `jira_read_many`),
  `activity` / `standup` (MCP `atlassian_activity`), `epic progress` (MCP
  `jira_epic_progress`), `link confluence` (MCP `jira_link_confluence`;
  `link remote create --application-type ...` works with a PAT),
  `time-in-status` (MCP `jira_time_in_status`), `sprint report` (MCP
  `jira_sprint_report`), `permissions`, `pick` (MCP `jira_pick`),
  `label list` (MCP `jira_label_list`),
  `field options`, `jql check`, `filter list` and
  `filter list --mine` (Server and Data Center list only favourite filters:
  use `--favourite`), `dashboard` (`list`, `show` and `gadgets`), `group`
  (`search` and `members`), `project roles` and `project role`, `workflow`
  (`list` and `show`), `screen`, `screen-scheme`,
  `issue-type-screen-scheme`, `version related-work`,
  `version release-notes`, `form` (Jira Forms), `move` and every
  `bulk` command (the bulk endpoints are
  Cloud-only, even when the issues are picked with `--jql`).
- **A field only Cloud lets an edit set**: `link parent`.
- **Managing projects**: `project create/update/delete/restore` (Server and
  Data Center have no project trash, and name leads by user name).
- **Archiving**: `archive`, `unarchive`, `archive-status`, `export-archived` and
  `project archive` (Server and Data Center archive through other requests).
- **Managing fields**: `field create/update/trash/restore/associate` and every
  `field context`, `field option` and `field scheme` command.
- **Group IDs**: `filter share add --group-id` (groups have only names there).
- **Whole share lists**: shares or editors on `filter create/update`, which
  Server and Data Center set one share at a time (`filter share add/remove`).

Users are named by user name there. Wherever a command or MCP tool takes an
account ID on Cloud (`--account-id`, `--user`, `user:` shares, MCP
`account_id`), give the user name; output shows each user's `name` and `key`
instead of `account_id`, and tables head that column `USERNAME`. A filter's
editors are its shares that let edit, so `filter share remove --edit` removes
the share, view included.

Document writes and creates are still refused on Server and Data Center as
rich text (the refusal list above), so a frontmatter `assignee:` cannot be used
there yet and this changes nothing a user can do. What is in place, for when they
are not refused: `jira write` and `jira create` plan the document's `assignee:`
by user name there. It is looked up among the users who can be assigned the issue
(`jira write`) or issues in the project (`jira create`), matched in full as
`jira assign` matches it (a user name wins over another user's display name), and
the match's user name goes in the field as `{"name": …}` where Cloud sends
`{"accountId": …}`. An ambiguous name is refused with the candidates' user names,
and a match for which Jira sends no user name is refused rather than sent empty.
`assignee_account_id:` and `reporter_account_id:` have no form there, as Server
and Data Center have no account IDs: the planners refuse them with a message
(on `jira create` only a value in the shape of an account ID gets that message,
since the shape is checked when the document is read, before the site is known;
any other gets the account-ID error, which also says to use `assignee:`). Name
the assignee in `assignee:` instead; a reporter cannot be set from a document
there. These request shapes follow Atlassian's REST reference and have not been
checked against a real instance
([#388](https://github.com/rust-works/jiraiya/issues/388)).

`transition execute --set-field` (MCP `jira_transition` `custom_fields`) sends a
user-valued custom field `{"name": …}`, and `notify --user` (MCP `jira_notify`
`users`) names each user the same way. Give the user name as text, or as a
mapping such as `{name: jdoe}`, which may be a record `user search` printed; a
multi-user field takes several, comma-separated or as a list. A name that holds a
comma goes in a list, quoted (`'Reviewers=["Doe, John"]'`), and is quoted in a
mapping too (`{name: "Doe, John"}`). Text that starts like a list or a mapping
and does not read as one is refused, and so is a mapping with a key that has no
value, which an unquoted comma leaves. A user name has no shape to check
and a display name is not looked up, so Jira decides whether there is such a
user. Only user-valued custom fields are set this way: the system assignee and
reporter cannot be set on a transition under a personal access token.
`changelog` gives each author's user name as `author_name`. `priority list --project` reads
`/rest/api/2/priority/page`, which only Data Center 9 and later serve; older
versions answer with an error that says so.

#### Wiki markup on Server and Data Center

`--format wiki` (MCP `format: "wiki"`) reads and writes the description and
comment bodies as the wiki markup the site holds, unconverted
([ADR-0012](adrs/adr-0012.md)). The requests follow Atlassian's Data Center REST
reference; they have not been run against a Server or Data Center site.

```bash
jiraiya jira read PROJ-1 --format wiki --out-file desc.wiki   # the description alone
jiraiya jira write PROJ-1 desc.wiki --format wiki             # replaces it
jiraiya jira create body.wiki --format wiki --project PROJ --type Task --summary "Title"
jiraiya jira comment list PROJ-1 --format wiki -o yaml        # bodies as body_wiki
jiraiya jira comment read PROJ-1 10001 --format wiki
jiraiya jira comment add PROJ-1 note.wiki --format wiki
jiraiya jira comment edit PROJ-1 10001 note.wiki --format wiki
```

| Tool                | With `format: "wiki"`                                                        |
|---------------------|------------------------------------------------------------------------------|
| `jira_read`         | returns the description alone (`jira_read_to_file` writes it)                |
| `jira_write`        | sends `content` or `content_path` as the description                         |
| `jira_create`       | sends `description`; needs `project` and `summary`                           |
| `jira_comment`      | `list` gives `body_wiki`; `add` sends `body` or `body_path`                  |
| `jira_comment_read` | returns the comment's body alone                                             |
| `jira_comment_edit` | sends `body` or `body_path`                                                  |

- **The body is sent and returned byte for byte.** A read has no frontmatter and
  no added newline, and a write sends the whole input, its last newline and any
  CRLF included. Redirect the output or use `--out-file` for an exact copy: a
  terminal is shown it [without control characters](#control-characters-in-output).
  A `table` or `plain` listing of comments is for reading too.
- **Only the body is written.** `write` takes no `--set-field`, `--assignee` or
  `--reporter` with it, and `create` takes `--project`, `--summary` and `--type`
  but no `--set-field` (MCP: no `document`, `custom_fields` or `fields`). There
  is no `--upload-images`: name an attachment in the markup itself
  (`!shot.png!`).
- **A document is not wiki markup.** Input with JFM frontmatter, a section or
  rendered read, or an ADF document is refused. Markdown without frontmatter
  cannot be told apart and is sent as it is.
- **A write does not clear a description.** A blank input is refused when the
  issue has a description, and a comment is never blank.
- **Nothing is sent when nothing changes.** `write` reads the description first.
  Jira has no version of an issue to check, so a change made between that read
  and the write is overwritten.
- **Comments.** `add` reads the issue's project type and warns as on Cloud when
  customers may see the comment; `--internal` is not available. A restriction
  takes `--visibility-value` (Server and Data Center name groups only). `edit`
  keeps a restriction by sending it back with the body.
- **Dry runs.** `create --dry-run` checks the input and shows the request; it
  does not check the create screen.
- **Jira Cloud** takes ADF, so it refuses `wiki`.

Confluence commands with a personal access token are listed in
[Confluence Server and Data Center](#confluence-server-and-data-center).

## Confluence

### Reading and writing pages

```bash
jiraiya confluence read 12345678
jiraiya confluence read 12345678 --out-file page.md
jiraiya confluence read 12345678 --format adf
jiraiya confluence read 12345678 --format storage     # raw XHTML storage format (read-only on Cloud)
jiraiya confluence read 12345678 --version 3          # an older version
jiraiya confluence read 12345678 --rendered           # as the page shows, read-only

jiraiya confluence write 12345678 page.md --dry-run
jiraiya confluence write 12345678 page.md             # asks first
jiraiya confluence edit 12345678
```

A write reports the version it made, as in
`Updated 12345678 successfully (version 7).` The version is left out when
Confluence's answer does not name it, and for a draft, which stays at version 1.

The first line of a page or blog post write's `--dry-run` says the outcome:

| First line                  | Meaning                                                    |
|-----------------------------|------------------------------------------------------------|
| `would update v6 -> v7`     | The write would be sent over version 6 as version 7        |
| `would update draft (...)`  | The write would be sent, and a draft stays at version 1    |
| `no changes`                | The write would be skipped                                 |
| `unknown (...)`             | No credentials to read with, so only the document was checked |
| `would fail: ...`           | The document is not valid ADF                              |

The MCP write dry runs give the same verdict as the `outcome` key of their YAML.
They have no request to show for `no changes`, and report a document that is not
valid ADF as an error that opens with `would fail: ...`.

A write that would be refused for any other reason fails without a verdict, and
so does one whose page cannot be read with the credentials given.
`--format storage` needs the read, so it never says `unknown`.

A write applies the body and title, and checks the rest of the document against
the page first:

- A document whose `version` is no longer current is refused.
  `--ignore-version` overwrites the newer version. `--force` only skips the
  question. A [live doc](specs/jfm.md#live-docs) can be edited without a new
  version, so its document also carries a `digest`, refused in the same way once
  the title or body differs.
- A document that describes another page, site or content type is refused.
  `--allow-mismatch` applies only its title and body, and warns if the body
  carries borrowed `annotation` marks (inline comments from another page) or
  attachment media whose `collection` is not `contentId-<targetId>`.
- A changed space, parent or status, or an unknown frontmatter key, is an error.
  Use `confluence move` to move a page.
- Drafts stay drafts: `confluence publish` publishes one. Trashed and archived
  pages are not written. A draft stays at version 1 however often it is saved,
  so after you agree it is read again, and nothing is written if it has been
  published, or its title or body changed, since the question. `edit` refuses
  the same for what you changed, and keeps your document.
- A document with the page's own title and body is not written, since there is
  nothing to change. The write says `No changes detected` and sends nothing;
  `--allow-unchanged` sends it anyway, as does a
  [version message](#version-messages). Confluence may accept an update without
  making a new version, and jiraiya then says so (see
  [Unchanged Writes](specs/jfm.md#unchanged-writes)). `edit` writes nothing
  either when you only respell the document, and has no such flag.
- A body that drops the `annotation-id` span of an open inline comment is
  refused, naming the comments, since Confluence would keep them open but
  attached to no text. `--detach-comments` writes it anyway. A span kept around
  reworded text only warns. The comments are checked again after you agree, and
  `edit` checks them when it applies your document, so one added in the meantime
  is not detached unnoticed.
- A comment made after you read the page is not in your document. `read` lists
  in `comment_markers` the highlights the body had, so `write`, `push` and
  `edit` can tell such a comment from a span you removed: where the line of text
  it is on and the lines around it have not changed, its highlight is put back
  and the write says so; otherwise the write is refused: read the page again (see
  [Inline Comments](specs/jfm.md#inline-comments)). Leave the list as it was
  read.
- Unchanged media already on the page whose attachment Confluence cannot find,
  read as `id=UNKNOWN_MEDIA_ID` (an attachment in the trash, say), keeps its
  original `ri:attachment` reference (cross-page references included) by
  rebuilding it from the page's storage format, so you can save other edits and
  still restore the attachment later. Any `id=UNKNOWN_MEDIA_ID` media that
  cannot be matched to the page's storage format (one copied from elsewhere,
  edited, or left ambiguous after deleting one of two identical placeholders for
  different files) is refused, since Confluence would store it as
  `UNKNOWN_ATTACHMENT`. `--unlink-media` writes it anyway.
- A published page whose draft in the Confluence editor differs from it, and so
  may hold unpublished changes, is refused: Confluence overwrites the draft with
  what is written (see
  [unpublished changes in the editor](#unpublished-changes-in-the-editor)).

#### Version messages

```bash
jiraiya confluence write 12345678 page.md --message "Update the rollout dates"
jiraiya confluence edit 12345678 --message "Fix typos"
jiraiya confluence patch 12345678 --find "v1.2" --replace "v1.3" --message "Release 1.3"
```

`--message` on `write`, `edit` and `patch` (and their `blog` forms) stores a
message with the new version, which `confluence history` shows. A blank one is
refused.

- A `write` with a message is sent even when the document has the page's own
  title and body, as `--allow-unchanged` would send it, so the message has a
  version to go in. A draft makes no version, so an unchanged one is not
  written for a message.
- `edit` and `patch` send nothing, the message included, when the edit changes
  nothing.
- When Confluence accepts an update without making a version, the message is not
  recorded, and the command says so.
- A draft has no version history and keeps no message: publishing it does not
  bring one along. The command warns, and `edit` does so before the editor
  opens.

A version cannot be marked a minor edit: Confluence Cloud ignores the flag on
writes of pages and blog posts. Creating a page or blog post takes no version
message, as Confluence has none to give its first version.

To go back to an old version, restore it with `confluence restore --version`
(see [drafts, the trash and old versions](#drafts-the-trash-and-old-versions)).
The full rules are in
[writing a Confluence document back](specs/jfm.md#writing-a-confluence-document-back).

### Unpublished changes in the editor

Edits made in the Confluence editor and not yet published live in the page's
draft. A change through the API can discard them: a version restore does so at
once, and a write replaces an unpublished title change and, if not the first
time then the next, the body edits (see
[the Confluence editor's draft](specs/jfm.md#the-confluence-editors-draft)). So
`write`, `edit`, `patch`, `comment reanchor` and `restore --version`, and their
`blog` forms, first compare the draft of a published page or blog post with it,
and refuse the change, dry run included, when the title or body differs (a
restore without `--restore-title` keeps the draft's title, so only the body
counts then):

```text
Error: Refusing to write page 12345678: its draft in the Confluence editor differs from the published page in its body, so it may hold unpublished changes, which the write can discard. Nothing was written: publish or discard them in the Confluence editor first. To write it anyway, pass --overwrite-editor-draft
```

Open the page in the editor, publish or discard what is there, and try again; a
write then also needs the page read again if you published.
`--overwrite-editor-draft` makes the change anyway, with a warning, and
`--force` does not skip the check. A command that asks before it writes checks
again after you agree, so unpublished changes saved in the editor while the
question waited refuse it too. `edit` keeps your document, to be written with
`write --overwrite-editor-draft`. A draft that is only out of date, as one
keeping the old title after `restore --restore-title`, is refused the same way.
What the comparison ignores is listed in
[changes refused for the editor's draft](specs/jfm.md#changes-refused-for-the-editors-draft).

A live doc has no Publish or Update button: Confluence publishes what is typed
in it by itself, about half a minute after an edit, and the refusal says to wait.
Then read it again before you write: those edits can leave the version
number as it was, so jiraiya compares the title and body instead. A read of a
live doc records a `digest` of them (keep the line), and a write of that
document is refused once the live doc says something else; `--ignore-version`
overwrites it. A section read, a question left waiting (`write`, `patch`,
`restore --version`, `delete --purge`) and an open `edit` are held to what was
read in the same way; after such a refusal of `edit`, run it again and copy your
changes into it. Edits published between that last read and the change are still
replaced, so avoid changing a live doc that someone is editing.

The draft check sees typed text only once the editor has saved it in the draft,
which can take seconds, or as long as someone keeps typing. A write sent before
then was merged into the typing, but `restore --version` removed it at once,
leaving it in no version, so every such restore of a live doc warns. Text
discarded with `--overwrite-editor-draft` before it was published is in no
version either: a second write seconds after a first lost it. See
[changes while a live doc is edited](specs/jfm.md#changes-while-a-live-doc-is-edited).

### Reading a page as it shows

A normal read returns the page's source, where a macro is a placeholder such as
`::extension{}`: an include does not show what it includes. `--rendered` returns
what the page shows instead:

```bash
jiraiya confluence read 12345678 --rendered
jiraiya confluence blog read 23456789 --rendered --out-file post.rendered.md
```

Confluence expands the macros (include, excerpt-include, the table of contents,
Jira issues tables and counts, and others) and renders the page for export
(`body-format=export_view`), which jiraiya converts to readable markdown. It
takes `--version`, but not `--format`.

The result is **read-only**. Its frontmatter says `type: confluence-rendered`
and `read_only: true`, its body starts with a
`<!-- jiraiya:rendered-read-only … -->` line, and every command that takes a
body (`write`, `create`, `patch`, `edit`, comments, Jira writes and `convert`)
refuses it, since writing it back would replace the page's macros with their
output. To change the page, read it without `--rendered`. The refusal relies on
the frontmatter or that line, so it cannot recognise text copied out from under
them.

What the conversion keeps:

- Headings, paragraphs, lists, task lists, tables, quotes, panels, code blocks,
  links and the text of every macro Confluence expanded.
- Links to `http`, `https` and `mailto` addresses, absolute. Other links are
  left as their text.
- Images are named, as `(image: diagram.png)`, never downloaded, and their
  addresses are left out. A chart is an image followed by its data table.
- A mention is the person's name alone.

A macro the site cannot render is named instead of shown
(`(unrendered macro: name)`). An error a macro reports is shown as its text.

Confluence fills in a single Jira issue and a page tree only in a browser, so
jiraiya looks them up and adds them, saying that it did:

```text
[PROJ-12](https://myorg.atlassian.net/browse/PROJ-12) (jiraiya added from Jira: Fix the login; status In Progress)

(page tree: the pages below page 123456, listed by jiraiya)

- [Install](https://myorg.atlassian.net/wiki/pages/viewpage.action?pageId=123457)
```

The summary and status are what Jira has now, even with `--version`. So is the
tree. A Smart Link to an issue of the site is filled in like a macro. A macro
that Confluence itself showed more of than the key, such as a summary or an
error, is left as it is. What is added is bounded, and a read never fails for
want of it:

- **Issues:** the first 100 distinct keys of a page, read with Jira's bulk
  issue read. Only a macro that links to the key on the site you are signed in
  to is looked up: nothing is asked of another Jira site.
- **Page trees:** the pages below the root, to 10 levels (a tree that reaches
  the tenth says so, as there may be pages further down), at most 200 entries
  over all the trees of a page, and 5 roots. A tree that is cut says so. A tree
  in title order (`sort=natural`) is sorted that way, and any other order is
  the pages' own, reversed if the macro says so. A tree of every page in the
  space (root `@none`) is not listed: use `confluence children --space KEY
  --recursive`.
- **Time:** 20 seconds for all of it. What was read by then is kept, which
  matters where many issues have moved to new keys, as after a project's key
  changed: each is asked about on its own.

What is added counts towards the limits on the output, so on a page near them it
pushes the end of the page's own content past the cut: the 2 MiB of markdown a
rendered read writes, or, for an MCP answer returned inline, the [response size
cap](mcp.md#response-size-cap) (100 KB by default). A full page tree alone is
some 20 to 40 KB. The cut says so; `confluence_read_to_file` gets past the MCP
cap.

What is not filled in stays named as before, with the reason: for example
`(issue details not rendered by Confluence; jiraiya did not fill them in: Jira
refused the request (HTTP 403))`.

The page is untrusted content: nothing in it is run or fetched, scripts, styles
and control characters are removed, and its text is escaped so that it cannot
become markup. A very large page is cut short, with a
`(rendered output truncated …)` line at the end: jiraiya converts up to 8 MiB
of HTML into at most 2 MiB of markdown.

### Editing one section

`confluence patch` (and `confluence blog patch`) changes one part of a page
without rewriting the rest. It reads the page's ADF, makes the edit there, and
writes it back. Everything outside the edited part is sent exactly as it was:
inline-comment highlights, macros, task ids, and nodes JFM cannot spell.

```bash
jiraiya confluence patch 12345678 install.md --section Install --dry-run   # show the diff
jiraiya confluence patch 12345678 install.md --section "## Install"        # asks first
jiraiya confluence patch 12345678 note.md --section Install --append --force
jiraiya confluence patch 12345678 --find "v1.2" --replace "v1.3" --all
jiraiya confluence patch 12345678 --find TODO --replace DONE --section Usage --nth 2
jiraiya confluence patch 12345678 install.md --section Install --version 7
```

- `--section` names a heading by its text as `read` shows it (a leading `##`
  gives its level) or as plain text. The section runs to the next heading of
  its level or higher in the same container: the page, a layout column, an
  expand, a panel or a table cell. Subsections are part of it.
- The file replaces the section's body; the heading itself is kept, so links to
  it keep working. `--append` adds the file at the end of the section instead.
  The file is markdown without frontmatter, or an ADF document with
  `--format adf`. A copy of the heading at its top is dropped, and an empty
  file is refused.
- A heading that is missing, or that matches more than one heading, is refused,
  listing the candidates. `--level` or `--occurrence` picks one.
- `--find` and `--replace` replace literal, case-sensitive text, in the text of
  the body (code included; not link targets or macro parameters). More than one
  match is refused, listing them, unless `--all` or `--nth N` is given. A match
  that crosses a change of formatting (bold, a link, an inline-comment
  highlight) is refused. The new text keeps the formatting of the old. Text
  replaced in a heading renames it, with a warning that links to its anchor
  stop working.
- New content that reuses a `localId` or `annotation-id` held elsewhere on the
  page, or holds one twice, is refused.
- The edit is written only if nobody changed the page since it was read.
  `--version N` also refuses a page that has moved on from the version you read.
- Dropping the highlight of an open inline comment is refused, as `write`
  refuses it, unless `--detach-comments` is given. Rewording highlighted text
  only warns. A comment added while the question waits is checked after your
  answer; running the patch again keeps it, if it is outside what you replace.
- Unchanged media on the page whose attachment Confluence cannot find
  (`id=UNKNOWN_MEDIA_ID`, such as one in the trash) keeps its `ri:attachment`
  reference from storage format, as `write` keeps it; any unknown media that
  cannot be matched is refused unless `--unlink-media` is given.
- A published page with
  [unpublished changes in the editor](#unpublished-changes-in-the-editor) is
  refused, as `write` refuses it, unless `--overwrite-editor-draft` is given.
- `--dry-run` shows the section or matches the edit applies to, the version it
  would be sent as, and the change as a diff of the JFM.
- An edit that leaves the body as it is, such as text replaced by itself,
  sends nothing and says `No changes detected`. `jira patch` and
  `jira comment patch` do the same.
- `--message` stores a [version message](#version-messages) with the new
  version (`confluence patch` and `confluence blog patch` only).
- `![alt](attachment:<id or filename>)` in the new content is embedded as an
  attachment of the page, blog post or issue, and `--upload-images` uploads and
  embeds images given by a local path, relative to the input file, listing them
  and asking first unless `--force`. The edit is checked before anything is
  uploaded, and `--dry-run` uploads nothing. A reference that matches no
  attachment fails the edit, except one the body holds already, which a replace
  of its section leaves as it is.

The MCP tools are `confluence_patch`, `confluence_blog_patch`, `jira_patch` and
`jira_comment_patch` (see [Section edits](mcp.md#section-edits-_patch-tools)).

### Reading one section

`confluence read --section` (and `confluence blog read --section`,
`jira read --section` for an issue's description or `--field`, and
`jira comment read --section` for a comment)
outputs only the section under a heading, without the rest of the body:

```bash
jiraiya confluence read 12345678 --section Install --out-file install.md
$EDITOR install.md
jiraiya confluence patch 12345678 install.md --section Install --dry-run
jiraiya confluence patch 12345678 install.md --section Install
jiraiya jira read PROJ-123 --section "## Steps"
jiraiya jira read PROJ-123 --field "Acceptance Criteria" --section Criteria
jiraiya jira comment read PROJ-123 10010 --section Notes
```

- The section is the one `patch --section` names: the heading and what follows
  it, up to the next heading of its level or higher in the same container.
  `--level` and `--occurrence` pick among equal headings, and a missing or
  ambiguous one is refused, listing the candidates.
- The output is a document marked as one section
  (`type: confluence-section` or `jira-section`). `write`, `create`, comments
  and `convert` refuse it, since writing it as the body would delete the rest.
  Keep its frontmatter and the comment line under it.
- `patch --section` of the same heading (and `--occurrence`) takes the file
  back. It is refused for another page, issue, field, comment or section, with
  `--append`, or if the heading line was changed, and a page that has changed
  since the section was read is a version conflict (`--version` names another
  version to edit).
- A live doc can be edited without a new version, so its section read records a
  `digest` too, and a replace of a section that has changed since is refused.
- Jira content has no version, so a Jira section read records a `digest` of the
  section's body (and `field` or `comment_id` when not the description), and
  putting it back is refused if the section has changed since. Read the section
  again and redo the edit, or pass `--overwrite-changed-section` on `jira patch`
  or `jira comment patch` to discard the change (add `--dry-run` to see it
  first). Changes to other parts of the body do not matter. A section file with
  no `digest`, as an earlier version of jiraiya wrote, still replaces the
  section, with a warning that it cannot be checked.
- `--section` outputs JFM only. It goes with `--version` and `--out-file`, and
  not with `--rendered`, `--format adf` or `--format storage`.
  `jira read --section` takes one key (and optional `--field`), and not
  `--fields` or `--all-fields`.

The full rules are in [section reads](specs/jfm.md#section-reads).

### Creating, moving and copying pages

```bash
jiraiya confluence create page.md                    # space and title from frontmatter
jiraiya confluence create page.md --space ENG --title "New page"
jiraiya confluence create body.md --space ENG --title "New page"     # markdown without frontmatter
jiraiya confluence create page.md --space ENG --title "Child" --parent 12345678
jiraiya confluence create page.md --private                          # only you can see it
jiraiya confluence create page.md --root-level                       # outside the home page's tree
jiraiya confluence create page.md --live                             # a live doc
jiraiya confluence create page.md --dry-run

jiraiya confluence move 12345678 --target 87654321                     # make it a child
jiraiya confluence move 12345678 --target 87654321 --position before   # or after, as a sibling
jiraiya confluence move 12345678 --target 55555555 --allow-cross-space # into another space

jiraiya confluence copy 12345678 --parent 87654321 --title "Copy of page"
jiraiya confluence copy 12345678 --space ENG --title "Copy of page"    # top of a space
jiraiya confluence copy 12345678 --parent 87654321 --title "Copy" --include labels,permissions
jiraiya confluence copy 12345678 --recursive --parent 87654321 --title-prefix "Copy of "
jiraiya confluence copy 12345678 --recursive --parent 87654321 --title-replace 2025=2026 --no-wait
jiraiya confluence long-task status 1234567
```

A document with `status: draft` creates a draft, which `confluence publish`
publishes. `--parent` (or the document's `parent_id`) can be a page or a
[folder](#folders). `--space` and `--title` override the document's `space_key` and
`title`, or supply them when it leaves them out; the input may also be markdown
with no frontmatter at all. A frontmatter key the document format does not have
is refused before anything is sent, `--dry-run` included, with the key it most
likely means: `parent: 42` names `parent_id`.

A document whose `instance` names another site than the one the page is
created on is refused when it gives the parent, since a page ID names a page
only on its own site: pass `--parent`, or change or remove the `instance` and
`parent_id` lines. Without a parent from the document it is created, with a
warning. A `--dry-run` without credentials does not check this, as it does not
know the site.

Before a create, jiraiya checks the title and the parent as Confluence would,
and `--dry-run` makes the same checks: a title over 255 characters, or one that
another current or archived page of the space has (ignoring case), is refused,
and so is a parent that does not exist, is trashed or archived, or is in another
space. A write that changes a page's title checks it the same way. See
[page titles](specs/jfm.md#page-titles).

A body holding media whose attachment Confluence cannot find, read as
`id=UNKNOWN_MEDIA_ID`, is refused by `create` and `blog create`, `--dry-run`
included: the new page would hold a broken `UNKNOWN_ATTACHMENT` reference, which
restoring the attachment would not repair. Remove the media; a file the new page
should show can be uploaded to it once it exists, and added with a write.
`--unlink-media` creates it anyway. See
[media Confluence cannot find](specs/jfm.md#media-confluence-cannot-find).

They also refuse images and inline files that show a stored file, as a read of
another page holds them (`id=UUID collection=contentId-…`): a new page has no
attachments, so none of them would show. To link to the attachments where they
are, create the page without the media and add them with `write`. To give the new
page copies, create it with `--unlink-media` and upload to it a file of the same
name as each (the names must differ from each other; where a downloaded file is
named otherwise, as [on Windows](#attachment-file-names-on-windows) it may be,
give the attachment's name with `--filename`):

```bash
jiraiya confluence attachment list 12345678 -o yaml     # the source page: each file_id's name
jiraiya confluence create copy.md --unlink-media        # prints the new page's ID
jiraiya confluence attachment upload 23456789 diagram.png
```

External images (`![alt](https://…)`) are not affected, and neither are `write`
and comments. See
[media on a new page or blog post](specs/jfm.md#media-on-a-new-page-or-blog-post).

#### Private pages, the space root and live docs

`confluence create` makes an ordinary page unless told otherwise. These can be
combined, work with `--template` and show in `--dry-run`; `confluence blog
create` has none of them.

- `--private` creates a page that only you can view and edit. Confluence makes
  it with page restrictions, so `confluence restriction get` shows them and
  `confluence restriction grant` lets others in. Page restrictions need a
  Confluence plan that has them (Standard or higher; the Free plan has none).
- `--root-level` creates the page at the root level of the space, outside the
  tree of its home page, with no parent. `--parent` is refused with it, and a
  document's `parent_id`, such as a read of a child page carries, is not
  applied, with a warning.
- `--live` creates a [live doc](specs/jfm.md#live-docs), whose edits Confluence
  publishes by itself. A read of it carries a `digest`. It cannot be a draft: a
  document with `status: draft` is refused, as Confluence would publish it.

#### Changing a page's owner

```bash
jiraiya confluence set-owner 12345678 --account-id 0123456789abcdef01234567            # asks first
jiraiya confluence set-owner 12345678 --account-id 0123456789abcdef01234567 --dry-run  # names the current owner
```

`set-owner` gives a published page to another account (find its account ID with
`confluence user search`). Confluence's API changes an owner only with an
update of the page, so jiraiya reads the page and sends its stored title and body
back with the new owner.

- Once the page is another account's, only that account or an administrator of
  the space or of Confluence can change its owner again, so the command asks
  first unless `--force`. It reads the page again after a yes, and changes
  nothing if the owner has changed meanwhile.
- Only the owner or such an administrator may change it, and the new owner needs
  access to the space and permission to edit the page. Confluence keeps the
  owner of a space's home page, and the API has no way to change a blog post's.
  A draft, trashed or archived page is refused.
- A page the account already owns is not written; `--allow-unchanged` sends the
  change anyway, for which Confluence makes no new version.
- As with a write, a page whose draft in the Confluence editor differs from it
  is refused unless `--overwrite-editor-draft` is given (see
  [the Confluence editor's draft](specs/jfm.md#the-confluence-editors-draft)).
  A page holding [media Confluence cannot find](specs/jfm.md#media-confluence-cannot-find)
  is refused too, since sending the body back would unlink it: restore the
  attachment, or remove the media from the page, first.
- A [live doc](specs/jfm.md#live-docs)'s owner is changed with a warning: text
  being typed in it, which the editor has not saved yet, can be replaced by the
  body sent back.

#### Moving and copying

`move` moves a page or a [folder](#folders), with everything under it. The
target is a page or a folder too: the new parent with `append`, and a sibling
with `before` and `after`. What moves goes to the target's space, whatever the
position. Moving to another space changes permissions, URLs and search scope,
so a target in another space is refused, and nothing is moved, unless
`--allow-cross-space` is passed. To move a page or folder into another space
without choosing a place in it, give that space's home page as the target: with
`append` it goes under the home page. With `before` or `after` and a target that
has no parent, such as the home page, what moves ends up at the top level of the
space, beside the target rather than under it.

The output gives the `id`, `title`, `space_key`, `parent_id` and `ancestors` of
what moved, and `previous_space_key` when the move changed its space. At the top
level it has no `parent_id`, and `ancestors` is empty. Once the move has
happened the command succeeds: if the new position cannot be read back, the
output carries a `warning` instead of those fields.

A blog post cannot be moved or be a target, nor can content in the trash
(restore it first): jiraiya refuses both without sending the move. Confluence
itself refuses a move of something into itself or under what it holds, and one
into a space where its title is already taken (rename it first); the error gives
Confluence's reason, and nothing is moved. `move` has no `--dry-run` and asks no
question.

`copy` copies one page under a parent page or folder (`--parent`), or to the top
level of a space (`--space`), and prints the title of the new page, which
Confluence changes if the one asked for is taken. It carries the page's
attachments, labels and properties, but not its restrictions; `--include`
chooses from `attachments`, `labels`, `permissions` (the restrictions) and
`properties`, or `none`.

`copy --recursive` copies the page with all its descendants under a parent page
or folder, keeping their titles. Titles must be unique within a space, so a copy
into the source's own space needs `--title-prefix` (put before every title) or
`--title-replace FROM=TO` (replaced in every title), or both; Confluence refuses
it otherwise, and copies nothing. A tree copy cannot go to the top of a space:
give that space's home page, or a folder, as `--parent`. The copy runs as a
Confluence long-running task. The command waits up to ten minutes for it and
prints the new root page and how many pages were copied, exiting non-zero if the
task failed; `--no-wait` prints the task ID instead. `confluence long-task
status TASK_ID` shows a task's progress or result (`-o yaml` or `-o json` for
every field); a task that is not finished when the wait runs out is still
running and can be checked there.

### Templates

```bash
jiraiya confluence template list                       # the global templates
jiraiya confluence template list --space ENG           # the space's templates
jiraiya confluence template list --blueprints          # blueprint templates
jiraiya confluence template read 123456                # the body as JFM
jiraiya confluence template read 123456 --format storage
jiraiya confluence template create body.md --name "Retro" --space ENG \
  --description "Sprint retrospective" --label retro
jiraiya confluence template create body.md --name "Global Retro" --dry-run
jiraiya confluence template update 123456 --name "Retro v2" --description ""
jiraiya confluence template update 123456 --file body.md --clear-labels
jiraiya confluence template delete 123456 --dry-run
jiraiya confluence template delete 123456 --force

jiraiya confluence create --template 123456 --space ENG --title "Retro 12" \
  --var date=2026-12-01 --var "attendees=Ann, Bo"
jiraiya confluence create --template 123456 --space ENG --title "Retro 12" --dry-run
```

`template list` lists content templates: the global ones, or a space's with
`--space`. `--blueprints` lists blueprint templates (those that come with
Confluence and its apps) instead. Each shows its ID, name, space (or
`(global)`), labels and description; it pages like `space list`. A label that
is not global, such as a personal one, shows as `prefix:name` (`my:todo`).

`template read` prints a template's body. JFM, the default, is the body alone,
with no frontmatter, so it can be edited and created with `confluence create
FILE --space KEY --title TITLE` (a create refuses any images or inline files of
stored files in it). A template variable reads as
`:extension[]{type=com.atlassian.confluence.template key=variable ...}`, and
placeholder text (shown in the editor until you type over it) as
`:placeholder[...]`. `--format adf` prints ADF JSON, and `--format storage` the
storage format Confluence keeps the template in.

Confluence keeps a template variable only when the storage body declares it, in
an `<at:declarations>` element ahead of the body (`<at:declarations><at:string
at:name="date" /></at:declarations><p>Date: <at:var at:name="date" /></p>`),
which the web editor writes. A template written without one, as the REST API
takes it, has its `<at:var>` dropped from the ADF, so `template read` (JFM or
ADF) shows nothing there, and a page made from it has nothing there either.
`template create` and `template update` declare each variable a `--format
storage` body uses without declaring, as text, with a warning. `template read`
and `create --template` warn when a template has such variables, and `create
--template` refuses a `--var` for one, naming the repair: `template update ID
--name NAME`, with the template's own name and no `--file`, declares the
variables of the stored body (it needs the right to edit the template). A
variable in an ADF or JFM body is sent with `parameters.type` `text`, with a
warning, when it has none: Confluence answers a template create or update whose
variable lacks one with an HTTP 400 or 500 (a `NullPointerException`). One with
no `parameters.name` fails the same way, so it is refused before anything is
sent.

`create --template ID` creates a published page from the template's body,
under `--parent` if given, and then adds the template's global labels to it. A
label that is not global is left off the page, with a warning, and one that
Confluence would refuse or split stops the create before the page is made. It takes
no input file and needs `--space` and `--title`. Confluence's API does not fill
template variables, so jiraiya does: `--var NAME=VALUE` puts VALUE on the page
as text (a newline starts a new line). A variable given no value shows on the
page as `{NAME}`, with a warning, since Confluence would otherwise show nothing
in its place; a `--var` the template has no variable for is an error, before
anything is created. Placeholder text is kept: Confluence shows it in the editor
and not on the published page. `--dry-run` reads the template, makes the
create's checks and prints the page that would be created, with its labels. A
template body holding media Confluence cannot find, or media of a stored file,
is refused, as a document holding it is (see
[creating pages](#creating-moving-and-copying-pages)), unless `--unlink-media`
is given.

Templates are managed through the v1 REST API (`/wiki/rest/api/template`), since
REST API v2 has none. `template create` creates a content template from `FILE`
(or stdin when omitted or `-`) in `jfm` (default, body-only markdown with no
frontmatter), `adf` or `storage` format; omit `--space` for a global template
(requires Confluence Administrator permission) or pass `--space KEY` for a space
template (requires space Admin permission). `template update` reads the template
first so omitted fields keep their current values (and the existing storage body
is kept when `--file` is omitted, with a declaration added for each variable it
uses but does not declare), accepts `--description ""` to clear the description
and `--clear-labels` to remove all labels, and refuses
blueprint templates. `template delete` permanently deletes a content template
(templates do not go to the trash and cannot be restored), prompting for
confirmation and rechecking the template unless `--force` is given; `--dry-run`
previews the request on all three commands. With a personal access token (Server
or Data Center), the template commands and `create --template` are refused
before anything is sent.

### Deleting pages

```bash
jiraiya confluence delete 12345678 --dry-run
jiraiya confluence delete 12345678               # to the trash; asks first
jiraiya confluence delete 12345678 --recursive --dry-run
jiraiya confluence delete 12345678 --recursive   # trash page and subtree; asks first
jiraiya confluence delete 12345678 --purge       # delete permanently
jiraiya confluence delete 12345678 --draft       # discard a draft; asks first
```

Deleting moves a page to the space trash, from which `confluence restore`
restores it, though not to its old place (see
[drafts, the trash and old versions](#drafts-the-trash-and-old-versions)). On
Confluence Cloud the page's child pages, and the folders under it, are not
deleted with it unless `--recursive` is passed: without `--recursive` they move
up to its parent, or to the top level of the space when it has none, and
restoring the page does not move them back. The question and `--dry-run` say
where they go (`Would move page 12345678 (Release plan) to the trash. Any pages
and folders under it would move up to page 23456789, not be deleted, and a
restore would not move them back.`); a purge of a page already in the trash, a
draft and a blog post have no such sentence, and neither does a Server or Data
Center delete, which does not read the parent. The trash does not keep that
parent, so the result names the page or folder the deleted page was under:

```text
Moved page 12345678 to the trash on https://example.atlassian.net. It was under page 23456789; a restore from the trash puts it under the space's home page.
```

`--recursive` (Confluence Cloud only) walks every page and folder under the
page, prints the whole indented subtree with its item count on `--dry-run` and
before the `[y/N]` prompt, re-walks the subtree after confirmation so any page
added, moved or renamed while the prompt waited stops the delete before anything
is sent, and moves every item to the trash leaves first so no child is
reparented upward. `--expect-count N` holds a scripted `--recursive --force` run
to the exact subtree count `--dry-run` reported. A subtree of more than 500
items, a space's home page, a subtree containing non-current items (such as an
unpublished draft) or content types jiraiya cannot move to the trash
(`whiteboard`, `database`, `embed`, `slide`), and `--purge` or `--draft` with
`--recursive` are refused before anything is deleted. If a `DELETE` fails
partway through, the run stops immediately before any ancestor of the failed
item is deleted, prints the per-item outcomes (`trashed`, `failed`, `not tried`)
and exits non-zero. Restoring items from the trash puts each page or folder back
under the space's home page on its own (`confluence move` re-nests them).

`--purge` deletes permanently, cannot be undone and needs space administrator
permission. Confluence purges only a page that is already in the trash, so a
page that is not is moved there first. A page already in the trash can only be
purged. If the purge fails, the page is left in the trash, and the error names
the page or folder it was under.

A draft that has never been published is not deleted but discarded, with
`--draft`. A discarded draft does not go to the trash: it is gone for good.
`delete` without `--draft` refuses a draft, and `--draft` refuses any other page.
Confluence cannot discard the unpublished changes of a published page.

`delete` reads the page first, and the question and `--dry-run` say what the
delete will do with it: move it to the trash (a current or archived page), move
it to the trash and then purge it (`--purge` on a page not yet in the trash),
purge it from the trash, or discard it. A delete that would be refused, such as
a trashed page without `--purge` or a draft without `--draft`, is refused before
the question, and its dry run fails with the reason. The status is read again
after the answer, and if the delete would now do something else, nothing is
deleted. A permanent delete is held to more, as it cannot be undone: after a `y`
a purge is refused if the page's version or title has changed (or the body of a
[live doc](specs/jfm.md#live-docs), which can change without a new version), and a
discard if
the draft's title or body has (a draft stays at version 1 however often it is
saved, so it is read with its body before the question and again after). A move
to the trash is not refused for an edit. With `--force` nothing is asked, and
there is nothing to compare. Confluence has no conditional delete, so a change
saved between that last read and the delete is still not seen.

A dry run of a trashed page:

```text
$ jiraiya confluence delete 12345678 --dry-run
Error: Deleting page 12345678 (Release plan) would be refused
  Caused by: Page 12345678 is already in the trash; pass --purge (MCP: `purge`) to delete it permanently
```

### Drafts, the trash and old versions

```bash
jiraiya confluence publish 12345678 --dry-run
jiraiya confluence publish 12345678                           # asks first

jiraiya confluence restore 12345678                           # from the trash; asks first
jiraiya confluence restore 12345678 --version 3 --dry-run
jiraiya confluence restore 12345678 --version 3 --message "Undo the rewrite"
jiraiya confluence restore 12345678 --version 3 --restore-title
```

`publish` publishes a draft that has never been published, such as one created
from a document with `status: draft`: its title and body become version 1 of
the page. A published page is refused: the API cannot publish its unpublished
changes. Publish them in the Confluence editor after checking them there, as
the editor's draft can be out of date after a change made through the API, and
publishing it could replace newer content (see
[the Confluence editor's draft](specs/jfm.md#the-confluence-editors-draft)). A
trashed or archived page is refused too, and so is a draft whose title another
current or archived page of the space holds, as Confluence would refuse to
publish it, and so is a draft holding media whose attachment Confluence cannot
find (`id=UNKNOWN_MEDIA_ID`): restore the attachment, or remove the media from
the draft with `write` (writing it with `--unlink-media` does not clear it, and
can lose the reference; see
[media Confluence cannot find](specs/jfm.md#media-confluence-cannot-find)).
After you agree, the draft is read again, and nothing is published if it was
saved with another title or body since the question, or its title has been
taken (see [version conflicts](specs/jfm.md#version-conflicts)).

`restore` without `--version` restores a trashed page. It returns with its old
title, body and version number, but not to its old place:

- Confluence puts it under the space's home page, wherever it was before: under
  a page, in a folder or at the top of the space. Its API does not say where a
  trashed page was, so jiraiya cannot put it back. The result names the parent
  the page is under now. To move it, run `confluence move ID --target
  PARENT_ID` with the old parent's ID, which the result of `delete` names, as
  does the `parent_id` of a document read or downloaded before the delete. A
  page that was at the top of the space had no parent: put it back there with
  `confluence move ID --target TOP_PAGE_ID --position after`, where
  `TOP_PAGE_ID` is a top-level page, such as the home page;
- the child pages that moved up to its old parent when it was deleted stay
  where they are. Move them back the same way.

A page that is not in the trash is refused, and so is one whose title another
page has taken since it was trashed: rename that page first. The question and
`--dry-run` say where the page will go, and the dry run makes the same checks
(see [page titles](specs/jfm.md#page-titles)).

`restore --version` restores an earlier version of a published page on the
server. Confluence makes a new version holding that version's body exactly,
with `--message` as its version message. The current title is kept unless
`--restore-title` is given, which is refused when another page of the space
holds the version's title now: Confluence would restore it anyway and leave
two pages with the same title. `confluence history` lists the versions. Restore
a trashed page from the trash before restoring one of its versions.

A restored version's body replaces that of the page's draft in the Confluence
editor, so a page with
[unpublished changes in the editor](#unpublished-changes-in-the-editor) is not
restored, dry run included, unless `--overwrite-editor-draft` is given. After
`--restore-title`, the draft keeps the title the restore replaced, so
publishing from the editor would put it back, and the next write is refused
until the draft is published or discarded there, or `--overwrite-editor-draft`
is given. A [live doc](specs/jfm.md#live-docs) has no control for either, and
its draft was seen to keep that title minutes later, so use the flag there.

Restoring a version of a live doc warns, dry run included, as it replaces what
is being typed in the doc at once, before any check can see it (see
[changes while a live doc is edited](specs/jfm.md#changes-while-a-live-doc-is-edited)).
Make sure nobody is typing in it.

A version whose body lacks the `annotation-id` span of an open inline comment
that the page has now would detach the comment, as a write that drops the span
does, so the restore is refused, dry run included, naming the comments.
`--detach-comments` restores it anyway, with a warning. A version saved while
the comment was there keeps its span and restores without a word (see
[inline comments](specs/jfm.md#inline-comments)).

Each command reads the page first. `--dry-run` says what it would do, and
`--force` skips the question. After you agree, a restore from the trash checks
again that the page is still there and its title free, and `restore --version`
reads the page again, and restores nothing if it was published since the
question (or, for a [live doc](specs/jfm.md#live-docs), edited), if the title
that `--restore-title` brings back has been taken, or if
an inline comment or an unpublished change in the editor would now be lost. Run
it again to be asked about the page as it is (see
[version conflicts](specs/jfm.md#version-conflicts)).

### Page statuses

A status, which Confluence's API calls a content state, is the coloured label
beside the title of a page or blog post.

```bash
jiraiya confluence status get 12345678
jiraiya confluence status list 12345678                     # what can be set on it
jiraiya confluence status set 12345678 "In progress" --dry-run
jiraiya confluence status set 12345678 "In progress"
jiraiya confluence status set 12345678 --state-id 42
jiraiya confluence status set 12345678 "Legal review" --color "#ffc400"   # a custom status
jiraiya confluence status clear 12345678                    # asks first
```

The commands take the ID of a page or a blog post; with `--blog` it must be a
blog post's.

- `get` shows the status, or says there is none, and also whether the content is
  current, a draft or archived. It reads the status of a draft that was never
  published and of archived content too; trashed content is refused.
- `list` shows the statuses the content is offered: those its space suggests
  (`space`), then your own custom ones (`custom`), of which Confluence gives only
  the three published last. It needs permission to edit the content.
- `set NAME` takes one of those, ignoring case. A name that none of them has is
  refused with the list, so a typo makes no new status. `--color '#rrggbb'` with
  `NAME` sets the status of that name and colour, which Confluence makes as a
  custom status of yours when there is none and the space allows custom
  statuses; it also says which of two statuses of one name you mean.
  `--state-id` takes an ID from `list`. Confluence was seen to change the IDs it
  lists for a space's suggested statuses once one was first used, so list again
  rather than keep an ID.
- `clear` removes the status, after asking.

`list`, `set` and `clear` need published, current content. Setting or removing a
status publishes a **new version** of the content, with the same body, so a
document read before is out of date for a `write`: read it again. Content that
has the status already, or has none to remove, is left as it is: nothing is sent.

Because it publishes a version, a change of status is refused, dry run included,
for a page whose draft in the Confluence editor differs from it, as a write is
(see [unpublished changes in the editor](#unpublished-changes-in-the-editor));
`--overwrite-editor-draft` makes it anyway. What a status change does to such a
draft has not been observed, so treat it as able to discard it. A change to a
live doc warns.

Which statuses a space suggests, and whether it allows custom ones, are space
settings: jiraiya neither lists nor changes them. Statuses are a Confluence Cloud
feature; with a personal access token (Server or Data Center) these commands are
refused before anything is sent.

### Archiving pages

```bash
jiraiya confluence archive 12345678 --dry-run
jiraiya confluence archive 12345678                         # asks first
jiraiya confluence archive 12345678 23456789 --force        # Premium or Enterprise
jiraiya confluence archive 12345678 --force --no-wait
```

**jiraiya cannot unarchive a page.** Atlassian publishes no API that does
([CONFCLOUD-75065](https://jira.atlassian.com/browse/CONFCLOUD-75065) asks for
one), so restore an archived page in Confluence itself. `confluence restore`
restores from the trash, not from the archive.

Archiving is not offered on the Confluence Free plan, and archiving several pages
in one request needs Premium or Enterprise. On a Standard plan Confluence refused
such a request and archived nothing; jiraiya says so, and does not send the pages
one by one in its place. Server and Data Center are refused before anything is
sent. Atlassian marks the archive API as experimental.

`archive` takes page IDs. It reads each page first and refuses, archiving
nothing, an ID that is not a current page: a draft, an archived or trashed page,
a blog post or a folder. The question and `--dry-run` name the pages and list the
pages and folders directly under each that are not among them. Those are **not**
archived: a child page was seen to stay current and move up to the archived
page's parent. Give their IDs too to archive them (several at once, or one at a
time, lowest first).

After you agree, the pages are read again, and nothing is archived if one of
them, or what is directly under it, changed while the question waited. `--force`
skips the question. Confluence archives pages in a long-running task: the command
waits up to ten minutes for it, then reads each page, and exits non-zero if the
task failed or a page is not archived. `--no-wait` prints the task ID instead,
for `confluence long-task status`. An archived page keeps its status and version
number; writing to it is refused.

### Blog posts

```bash
jiraiya confluence blog list --space ENG                  # every space's without --space
jiraiya confluence blog list --space ENG --status trashed --sort -created-date
jiraiya confluence blog read 23456789 --out-file post.md
jiraiya confluence blog read 23456789 --format storage     # raw XHTML storage format (read-only on Cloud)
jiraiya confluence blog read 23456789 --version 2          # an older version
jiraiya confluence blog read 23456789 --rendered           # with macros expanded
jiraiya confluence blog edit 23456789                     # in your editor
jiraiya confluence blog write 23456789 post.md --dry-run
jiraiya confluence blog write 23456789 post.md            # asks first
jiraiya confluence blog write 23456789 post.md --upload-images   # ![Chart](img/chart.png)
jiraiya confluence blog create post.md --space ENG --title "Release notes"
jiraiya confluence blog delete 23456789                   # to the trash; asks first
jiraiya confluence blog delete 23456789 --draft           # discard a draft; asks first
jiraiya confluence blog publish 23456789 --dry-run        # publish a draft
jiraiya confluence blog restore 23456789                  # from the trash; asks first
jiraiya confluence blog restore 23456789 --version 2 --restore-title
```

Blog posts are read, written, created and deleted as pages are, and the same
checks apply. A blog post's document says `content_type: blogpost` in its
frontmatter, so `confluence write` refuses to write it to a page, and `blog
write` refuses a page's document (`--allow-mismatch` writes only the title and
body either way). Given the ID of a blog post, `confluence write` refuses such a
document by saying that the ID is a blog post's and to use `blog write`, not by
offering `--allow-mismatch`, which would only fail; `blog write` does the same
for a page's ID. `create` and `blog create` refuse each other's documents in
the same way. A blog post has no parent page: `blog create` refuses a document
with a `parent_id`. A space holds one blog post per title a day, so `blog
create` and a `blog write` that renames a post look the title up among the blog
posts of the post's date, dry runs included, and warn when that date cannot be
told, so the title was not looked up (see
[page titles](specs/jfm.md#page-titles)). `blog list` cannot list drafts. A draft blog post that has
never been published is discarded with `blog delete --draft`, as a draft page
is with `delete --draft`: it is deleted permanently, and `blog delete` without
`--draft` refuses it. Its question and dry run say what the delete will do, as
for a page. `blog publish` and `blog restore` publish a draft blog post and
restore a trashed one, or an earlier version, as `publish` and `restore` do
for a page (see [drafts, the trash and old versions](#drafts-the-trash-and-old-versions)).
Their title checks compare the blog posts of one date: the day of publishing
for a draft, the post's own date for a restore. `blog restore` refuses a post
whose title another post of its date has taken since: Confluence answers such
a restore from the trash with a bare HTTP 409, and accepts one that brings the
title back with `--restore-title`, leaving two. A write, patch or version
restore of a blog post with
[unpublished changes in the editor](#unpublished-changes-in-the-editor) is
refused as a page's is.

The history, compare, comment, label and download commands take `--blog` to
work on a blog post instead of a page; `attachment list` finds a blog post's
attachments by itself:

```bash
jiraiya confluence history 23456789 --blog
jiraiya confluence compare run 23456789 --blog
jiraiya confluence comment list 23456789 --blog
jiraiya confluence comment add 23456789 note.md --blog
jiraiya confluence comment add-inline 23456789 note.md --blog --anchor-text "release"
jiraiya confluence comment audit 23456789 --blog
jiraiya confluence comment reanchor 23456789 --blog --comment 555 --anchor-text "release"
jiraiya confluence label add 23456789 --blog --labels news
jiraiya confluence download 23456789 --blog --include-attachments
```

Replies, edits, deletes, `resolve` and `reopen` take a comment ID, so they need
no `--blog`, and neither does `compare section`: its cursor says whether it
came from a blog post. `label list`, `add` and `remove` take either ID without
`--blog` and say which it is; `--blog` refuses a page's ID (see
[labels](#labels-watchers-and-restrictions)). A blog post is restored with
`blog restore`.

Without `--blog`, the other commands ask for a page, and Confluence answers a
blog post's ID as it would a page that does not exist. When that happens, jiraiya
asks once whether a blog post has the ID, and if one does, the error says to
pass `--blog`:

```text
Error: 23456789 is a blog post, not a page: pass `--blog` for a blog post
```

The error stops there: the page request's own 404 is not shown beneath it,
since it would read as if the ID were not found at all. The extra request is
made only after such a failure, never on a successful read. An ID that no blog
post has either may be
[something else](#ids-that-are-neither-a-page-nor-a-blog-post), such as a
folder's; if not, Confluence's error is unchanged. If Confluence's answer to the
extra request does not say (it refuses it, or fails), the error offers `--blog`
as a possibility instead: "If 23456789 is a blog post,
pass `--blog` for a blog post".

It works the other way round too. Given `--blog` and a page's ID, those
commands ask once, after the blog post request fails, whether a page has the
ID, and the error says so:

```text
Error: 12345678 is a page, not a blog post: drop `--blog` for a page
```

`confluence read`, `write`, `edit`, `delete`, `publish` and `restore` take no
`--blog`. Given a blog post's ID, their error names the command for it: "use
`confluence blog read` for a blog post" (or `confluence blog write`, `blog
edit`, `blog delete`, `blog publish` or `blog restore`). The `blog` commands
given a page's ID name the page commands in the same way. Each asks only after
its first read of the ID fails, which comes before any prompt, so a dry run
gives the same error and nothing is asked or changed.

### IDs that are neither a page nor a blog post

The page tree also holds folders, whiteboards, databases, embeds and slides, and
their IDs look like a page's. Confluence answers a page request for one of them,
too, as it would for a page that does not exist. So when a command above has
asked for the other type and found nothing, it makes one last request for what
the ID is, and the error names it and what to use instead:

```text
Error: 34567890 is a folder, not a page: use `confluence folder delete` for a folder, which only moves it to the trash
```

| The ID is                              | What the error points to                                                                                   |
|----------------------------------------|------------------------------------------------------------------------------------------------------------|
| a folder                               | `confluence folder get`, `delete` or `restore`, or `confluence children`, as the command that failed needs |
| a whiteboard, database or embed        | `confluence whiteboard|database|smart-link get` or `delete`, or `confluence children`                      |
| a slide                                | `confluence children`, as jiraiya cannot read, edit or delete one                                          |
| an attachment                          | `confluence attachment download` or `delete`                                                               |
| a comment                              | `confluence comment replies`, `reply`, `edit` or `delete`                                                  |

`confluence attachment list` and `upload`, which take a page or a blog post, do
the same, without asking for either type again. `confluence download` takes a
current folder, whiteboard or the like as its root; given one with `--blog`, or
one that is trashed or archived, it says that only a current one is downloaded,
and without the flag. `children` and `move` take a folder as it is. A default
[OAuth login](oauth.md#scopes-the-default-set-leaves-out) lacks the scopes to
take a whiteboard, database or embed as a download's root.

As above, these requests follow only a failure (a 404 or 400). An ID that is no
content's, content of another kind, or a lookup that Confluence refuses or fails
leaves its error unchanged. Server and Data Center have none of this content
and are not asked.

### Searching

```bash
jiraiya confluence search --space ENG
jiraiya confluence search --space ENG --title auth
jiraiya confluence search --text rollout --type page,blogpost
jiraiya confluence search --cql 'type = page AND text ~ "rollout"' --limit 100
```

`--space`, `--title`, `--text` and `--type` are ANDed together. Their values
are quoted, so they cannot change the rest of the query. `--title` is
Confluence's word search (`title ~`): it matches whole words, not parts of
words, so `--title auth` finds "Auth service" but not "Authentication". End a
word with `*` for a prefix: `--title 'auth*'` finds both. Because Confluence
splits terms on hyphens, a hyphenated prefix such as `--title 'a-b*'` returns
nothing; search the leading word or separate words (e.g. `--title 'a b*'`)
instead. `--text` is the same
word search over the title, body and labels (`text ~`).

The filters find pages unless `--type` names other content types,
comma-separated: `page`, `blogpost`, `attachment`, `comment`, `folder`,
`space`, and the others Confluence knows (it rejects an unknown one).

`--cql` is sent as written and cannot be combined with the filters; put those
conditions in the query. Without a `type` condition it can return any kind of
content, and spaces.

Each result has its type, ID, space, title, last change and an excerpt: the
text around the match (`--excerpt highlight`, the default), the start of the
indexed text (`--excerpt indexed`), or nothing (`--excerpt none`). The table
shows the excerpt on a line under its result. `-o json` or `-o yaml` also
gives each result's `url` and its parent (`parent_id`, `parent_title`: a
page's parent page or folder, or the page a comment or attachment is on), and
the whole result's `total_size`, Confluence's count of every match. `total`
stays the number of results returned.

### Page views and stale pages

```bash
jiraiya confluence views 12345678                              # views and distinct viewers
jiraiya confluence views 12345678 87654321 --from 2026-01-01   # counted from a date
jiraiya confluence stale --space ENG                           # unchanged for 180 days
jiraiya confluence stale --space ENG --days 365 --max-views 5 --views-from 2026-01-01
jiraiya confluence stale --under 12345678 --type page -o csv --limit 0
```

`views` shows, for each page or blog post ID (or URL), how often it was viewed
and by how many distinct people. These are counts: nobody is named. `--from
YYYY-MM-DD` counts from the start of that date, UTC, instead of every view
Confluence holds. A folder is answered with counts too, and so was a page just
moved to the trash. An ID with no counts (a draft's, no content's at all, or one
you cannot view) fails the command. Confluence keeps these counts itself, and
they need not follow a view at once; reading a page through the API added none
on the site it was tried on.

`stale` finds pages nobody has changed in `--days` days (180 by default), the
oldest change first, each with its views and viewers. Confluence's search picks
them (`lastmodified < now("-180d")`), and the result gives that query as `cql`.

| Flag           | Meaning                                                                    |
|----------------|----------------------------------------------------------------------------|
| `--days`       | Days without a change after which a page is stale; default 180             |
| `--space`      | Only the space with this key                                               |
| `--under`      | Only what is below this page or folder, at any depth                       |
| `--type`       | `page` (default), `blogpost` or both; a blog post is never `--under`       |
| `--max-views`  | Only pages viewed at most this many times (`0`: never viewed)              |
| `--views-from` | Count views from the start of this date (`YYYY-MM-DD`, UTC)                |
| `--limit`      | Most pages to list; default 25, `0` for no bound                           |
| `--scan-limit` | Most stale pages whose views are read; default 500, `0` for no bound       |

Reading views costs one request for each stale page looked at, and one more for
each page listed that has views, a few at a time. So a filter that few pages
pass stops after `--scan-limit` of them. When stale pages were left unread, the
output says so (`has_more`, with `examined` and `stale_total` in `-o json` or
`yaml`), and a narrower `--space` or `--under`, or a longer `--days`, is cheaper
than raising the bound. A page the search returns that has no counts, such as
one gone since Confluence indexed it, is left out and named (`skipped`).
Confluence's search follows changes with a delay, so a page changed or created a
moment ago may not show as it now is.

Both commands only read, and both are for Confluence Cloud. Page analytics
needs a paid Confluence plan: the Free plan has none (jiraiya has been tried on
Standard only). With an [OAuth login](oauth.md) they need no scope beyond the
default set.

### Likes

```bash
jiraiya confluence likes 12345678                              # count and liker account IDs
jiraiya confluence likes 12345678 --count-only                 # count only (skips /likes/users)
jiraiya confluence likes 87654321 --blog                       # blog post likes
jiraiya confluence likes 55555555 --footer-comment --limit 0   # all likers of a footer comment
jiraiya confluence likes 66666666 --inline-comment -o json     # inline comment likes as JSON
```

`likes` shows the total like count and the Atlassian account IDs of users who
liked a Confluence page, blog post (`--blog`), footer comment
(`--footer-comment`) or inline comment (`--inline-comment`). The `ID` argument
also takes a page or blog post URL.

`--count-only` fetches only the total count without calling `/likes/users`, and
`/likes/users` is also skipped automatically when the count is `0`. `--limit`
caps how many account IDs are fetched (default `25`; `0` for unlimited).
Resolve account IDs to display names with `jiraiya confluence user get`.

This command is read-only (Atlassian's Confluence Cloud REST API has no public
endpoint to like or unlike content) and is for Confluence Cloud only. With an
[OAuth login](oauth.md) it uses `read:page:confluence` (pages and blog posts)
and `read:comment:confluence` (comments), both already in the default set.

### Children and spaces

```bash
jiraiya confluence children 12345678                       # direct children of a page or folder
jiraiya confluence children 12345678 --recursive
jiraiya confluence children --space ENG                    # top level of a space
jiraiya confluence children --space ENG --recursive --max-depth 3

jiraiya confluence space list --type global --status current
jiraiya confluence space get ENG                           # or a space ID
jiraiya confluence space pages ENG --sort -modified-date
jiraiya confluence space create --key OPS --name "Operations" --description "Runbooks"
jiraiya confluence space create --key OPS --name "Operations" --private --dry-run
jiraiya confluence space update OPS --name "Platform Ops" --homepage 12345678
jiraiya confluence space update OPS --description ""       # clears the description
jiraiya confluence space delete OPS --dry-run
jiraiya confluence space delete OPS                        # permanent; asks first
```

`children` includes folders, whiteboards, databases and embeds, each with a
`type`. `--max-depth 0`, the default, is unlimited. `space pages` cannot list
drafts.

`space get` shows one space: what `space list` shows, plus its description,
labels, when it was created and by whom (an account ID), and the operations you
may perform there, grouped by what they act on (for example `create` for
`page` and `attachment`, `administer` for `space`). Check those before creating
content in a space you have not used. An all-digit value is read as a space ID,
or as a key when no space has that ID; anything else is a key.

`space create` creates a Confluence Cloud space (`POST /wiki/api/v2/spaces`).
`--key` takes 1 to 255 ASCII letters and digits, and `--name` at most 200
characters; any visible space already holding `--key` (ignoring case) is refused
before sending. `--private` restricts the new space to you instead of applying
the site's default space permissions. `--dry-run` runs those checks and prints
the request without creating the space.

`space update` updates a space's `--name`, plain-text `--description` (`""`
clears it) or `--homepage` (`PUT /wiki/rest/api/space/{spaceKey}`). Because
Confluence's space update replaces mutable fields rather than patching one field
alone, `space update` reads the space first (by key, numeric ID or URL) and
sends back any omitted fields unchanged. A new `--homepage` is checked first and
must be a published (`current`) page in that space. When the space already holds
the requested values, nothing is sent unless `--allow-unchanged` is given.

`space delete` **permanently deletes a space without sending it to the trash**:
every page, blog post, folder, comment and attachment in it is lost and cannot
be restored. It reads the space first, asks for confirmation unless `--force` is
given, and reads the space again after `y`, refusing to delete if its name,
type, status, description or homepage changed while the question waited. An
all-digit value is looked up as a space ID first (falling back to a key only if
no space has that ID), so run `--dry-run` first before passing `--force` with an
all-digit key. Confluence deletes spaces in a long-running task (`DELETE
/wiki/rest/api/space/{spaceKey}`): the command waits up to ten minutes for it
and checks that the space is gone, or prints the task ID with `--no-wait` for
`confluence long-task status`.

`space create`, `space update` and `space delete` are Confluence Cloud only, and
with an [OAuth login](oauth.md#scopes-the-default-set-leaves-out) need
`write:space:confluence` (`create`) or `write:confluence-space` (`update` and
`delete`), which `jiraiya login` asks for when named with `--scope`. Space
permissions, role assignments, blueprint templates, aliases, space labels and
archiving spaces are not managed here.

### Folders

```bash
jiraiya confluence folder create --space ENG --title "Release notes"         # prints the new ID
jiraiya confluence folder create --space ENG --title "2026" --parent 12345678 # in a page or folder
jiraiya confluence folder create --space ENG --title "2026" --dry-run
jiraiya confluence folder get 12345678                                        # -o json|yaml|...
jiraiya confluence move 12345678 --target 87654321                            # move the folder
jiraiya confluence folder delete 12345678 --dry-run
jiraiya confluence folder delete 12345678                                     # to the trash; asks first
jiraiya confluence folder restore 12345678 --dry-run
jiraiya confluence folder restore 12345678                                    # from the trash; asks first
```

A folder holds pages and other folders. Put a page in one with
`confluence create --parent` or `confluence move --target`, and list what it
holds with `confluence children`.
[`confluence move`](#creating-moving-and-copying-pages) moves a folder itself
too, with everything it holds, under or beside a page or another folder, and
takes a folder's URL as well as its ID.

Without `--parent`, Confluence puts a new folder under the space's home page. A
blank title is refused, and so is a title another current folder of the space
has. Confluence compares folder titles ignoring case and surrounding space, and
so does jiraiya. A page's title does not count, nor does a trashed folder's.
`create` checks the space and the parent as a page create does, and `--dry-run`
makes the same checks and shows the request. The title check searches with CQL, whose index misses a folder
created or restored in the last half-minute or so; Confluence then refuses the
create itself.

`get` shows the folder's title, status, space, parent, ancestors (from the top
of the space down) and web link. A trashed folder has no parent or ancestors.
The ID must be a folder's: a page's ID is not found. A page command given a
folder's ID says that it is
[a folder](#ids-that-are-neither-a-page-nor-a-blog-post) and names the command
for it.

`delete` moves only the folder to the trash. Its pages and folders are not
deleted: Confluence moves them up to the folder's parent, and the question,
the `--dry-run` line and the result say where. A folder already in the trash is
refused, as jiraiya does not purge folders; empty the space's trash in
Confluence for that.

`restore` brings a trashed folder back, asking first (`--force` skips the
question, `--dry-run` shows the request). Confluence does not put it back where
it was:

- it goes under the space's home page, not under its former parent, and the
  result names where it is now;
- it comes back empty: the pages and folders that moved up when it was deleted
  stay where they are. Move them back with `confluence move --target`.

A folder that is not in the trash is refused. So is one whose title another
current folder of the space has taken since: Confluence would restore it
regardless and leave two folders with one title, which its create refuses. The
title is checked again after a `y` to the question. The check uses the same
search as `create`, which misses a folder created or restored in the last
half-minute or so, so `restore` also lists the folders directly under the
space's home page, which shows them at once: that is where a folder created
without `--parent` goes, and every restored one. A folder that new and deeper in
the space can still be missed, and so can one under the home page when
Confluence refuses that listing: the page may not be viewed, or an OAuth token
lacks `read:hierarchical-content:confluence`.

### Whiteboards, databases and Smart Links

```bash
# Whiteboards
jiraiya confluence whiteboard create --space ENG --title "Architecture"
jiraiya confluence whiteboard create --space ENG --title "Sprint Retro" --parent 12345678 --private --template simple-retrospective --locale en-US
jiraiya confluence whiteboard create --space ENG --title "Arch" --dry-run
jiraiya confluence whiteboard get 23456789                              # -o json|yaml|jsonl|csv
jiraiya confluence whiteboard delete 23456789 --dry-run
jiraiya confluence whiteboard delete 23456789                           # to the trash; asks first

# Databases
jiraiya confluence database create --space ENG --title "Release Tracker"
jiraiya confluence database create --space ENG --title "Private DB" --parent 12345678 --private
jiraiya confluence database get 34567890
jiraiya confluence database delete 34567890                             # to the trash; asks first

# Smart Links (embeds) — `embed` is a visible alias for `smart-link`
jiraiya confluence smart-link create --space ENG --title "Design Spec" --url https://example.com/spec
jiraiya confluence smart-link get 45678901
jiraiya confluence smart-link delete 45678901                           # to the trash; asks first
```

Confluence Cloud only. Whiteboards, databases and Smart Links (`type: embed` in
`confluence children`) sit in the content tree alongside pages and folders.

- Without `--parent`, Confluence places the new item under the space's home
  page. `--private` (whiteboards and databases only) creates an item visible
  only to you. `--template` (whiteboards only) applies a Confluence whiteboard
  template key, with optional `--locale`. Smart Links require `--url` (an
  `http://` or `https://` URL). `--dry-run` checks the space, parent and inputs
  and prints the request without creating.
- `get` shows the item's ID, type, title, status, space, parent, embedded URL
  (for Smart Links), ancestors (from the top of the space down, when current)
  and web link. Pasted whiteboard, database and Smart Link URLs are accepted
  anywhere a content ID is taken.
- `delete` moves a current item to the space's trash after asking (`--force`
  skips the prompt; `--dry-run` previews it). Any child content under it moves
  up to its parent rather than being deleted. An item already in the trash (or
  in any status other than `current`) is refused: jiraiya never purges
  whiteboards, databases or Smart Links. Restore or purge them in Confluence.
- Under an [OAuth login](oauth.md#scopes-the-default-set-leaves-out), these
  commands need the corresponding `read:`, `write:` and `delete:` scopes for
  `whiteboard`, `database` or `embed`, which are not requested by default.

### Syncing comments for offline use

```bash
jiraiya confluence sync 12345678
jiraiya confluence sync https://example.atlassian.net/wiki/spaces/ENG/pages/12345678/Title
jiraiya confluence sync page.md                                    # the page the file names
jiraiya confluence sync 23456789 --blog                            # a blog post
```

`confluence sync` copies one page's footer and inline comments, replies, resolution
statuses, version history and the page texts needed to place comments into a
[local store](configuration.md#comment-store). Without `--send` (or
[`send: auto`](configuration.md#comment-settings)) it only reads Confluence, and it never
changes a file given as the page. Confluence Cloud only.

The report says what is new since the last sync. A comment that is no longer on Confluence
(deleted, or hidden from you) is kept in the store and listed under `NO LONGER LISTED` once.
The replies to a deleted comment stay in their thread. A sync that cannot read everything
fails and writes nothing. One stopped while writing (a crash, a full disk) keeps what it
had written, and the next sync writes the rest.

A sync of a page without comments makes five requests: the two comment listings, the page,
its space and its version history. To these it adds:

- one for each inline thread, and one for every footer comment and reply, to list replies
- one for each edited comment or reply, to read who first wrote it and when
- two for each earlier page version whose text it needs
- one for each comment the store holds that is no longer listed, and two more if any is gone
- one to read which account you are, so that changes queued later can name it (one more if
  an OAuth token is refreshed during that request or while sending)
- more for long listings, which Confluence returns in pages

The store's format is described in [ADR-0014](adrs/adr-0014.md).

### Commenting offline and sending later

```bash
jiraiya confluence sync 12345678                                   # once, while online

jiraiya confluence comment queue add page.md body.md               # a footer comment
jiraiya confluence comment queue add-inline page.md body.md --anchor-text "end of March"
jiraiya confluence comment queue reply page.md 111 body.md
jiraiya confluence comment queue edit page.md 111 body.md
jiraiya confluence comment queue resolve page.md 111               # or reopen
jiraiya confluence comment queue delete page.md 222 [--orphan-replies]

jiraiya confluence comment queue list [page.md]
jiraiya confluence sync page.md --send --dry-run                   # what would be sent
jiraiya confluence sync page.md --send                             # asks first
```

`confluence comment queue` sends no request. Its `PAGE` is a JFM file, a page ID or a
page's URL; a comment ID is one `comment stored` shows. Bodies are JFM (or `--format adf`)
and are checked as `comment add` checks them; images cannot be queued, since they would have
to be uploaded. A change to a comment is checked against the store, so sync first.

The selection of an inline comment is checked when queued, against the file when `PAGE` is
one, else against the page text last synced. It must be text of one paragraph (or other
block) that is not code; `--match-index` picks one of several occurrences.

`confluence sync PAGE --send` syncs first, then lists what each queued change would do,
with its body (and, for a resolve or delete, the comment acted on; for an inline comment,
which occurrence of the text), and asks `Send N change(s)? [y/N]`. A change with nothing
left to send is removed from the queue, and that is asked about in the same way. **Nothing
is sent or removed without a `y`, or `--force`** for use without a terminal, or `--approved`
(below). `--dry-run` shows the list and changes nothing in the queue. Each change is checked against Confluence again just before it is sent, and is
removed from the queue once done.

Only the account that queued a change sends it. Queuing is offline, so it has to know your
account from what is on this machine:

- With an email and API token, the email says who you are.
- With an [OAuth login](oauth.md), `jiraiya login` looks up your account and saves it with
  the tokens, and a refresh keeps it, so you can queue at any time. A login made by an
  earlier jiraiya has no saved account: run `jiraiya login` again. So does one whose lookup
  failed, which `login` says.
- Otherwise (no saved account, or tokens supplied by the environment or a `_FILE`,
  `_COMMAND` or `_ENV` form), queuing works only after a `confluence sync` has seen which
  account the tokens in use are. New tokens need a new sync, so a `_COMMAND` that returns
  a different token each time cannot queue.

A change that cannot be sent safely stays queued, with the reason shown by `queue list`.

A send goes out only as the account checked at its start. When an OAuth token changes while
it runs (a refresh, or a `jiraiya login` elsewhere, say at the question), the new one is
asked which account it is before it is used, and a change is not sent with another's.

**A program that asks you itself**, such as an editor, should not then use `--force`, which
sends whatever is queued by that time. Each change that `--send --dry-run -o json` would send
or remove has an `approval` in the `send` array. Hand back those of the changes agreed to:

```bash
jiraiya confluence sync page.md --send --dry-run -o json           # the list, to show
jiraiya confluence sync page.md --send -o json --approved 0123456789ab:9f86... --approved ...
```

- Only those changes are sent, also with `send` set to `auto`. Others stay in the queue as
  they are, and are not in the `send` array.
- An approval covers the change, the page or comment it acts on, what the list said of it,
  and the account sending. One that would now do anything else is held; list it again. So is
  one whose send was tried meanwhile with an unknown outcome.
- One no longer in the queue is reported as held, with that reason.
- An approval is not a secret and not proof that anyone was asked. It says what was agreed
  to, not by whom, and may not be valid for another version of jiraiya.

If you would rather not be asked, set `"comments": {"send": "auto"}` in your own
`~/.jiraiya/settings.json`: then `confluence sync PAGE` sends what is queued for the page
without `--send` and without a question, with every check below, and `--no-send` only syncs.
A [repository's settings](configuration.md#comment-settings) cannot turn this on.

| Queued                   | Meanwhile on Confluence   | Result                                    |
|--------------------------|---------------------------|-------------------------------------------|
| New inline comment       | Page text unchanged       | Sent on the occurrence chosen             |
| New inline comment       | Text moved                | Sent at the new place                     |
| New inline comment       | Text changed or unclear   | Held                                      |
| Inline comment on a file | The page was not pushed   | Held until it is                          |
| Edit                     | Edited too                | Held, showing both versions               |
| Edit                     | Already has the new text  | Removed, nothing to send                  |
| Reply                    | Thread resolved           | Sent; it stays resolved, and you are told |
| Reply or edit            | Comment gone              | Held: `post-as-new`, or `drop`            |
| Resolve or reopen        | Already so                | Removed, nothing to send                  |
| Resolve or reopen        | Status changed otherwise  | Held                                      |
| Resolve or delete        | New replies or edits      | Held                                      |
| Delete                   | Comment gone              | Removed, nothing to send                  |

What to do with a held change:

- `queue drop PAGE ID` discards it. To do it after all, `confluence sync`, read what
  changed, and queue it again.
- `queue post-as-new PAGE ID` turns a reply or edit of a comment that is gone into a new
  footer comment, or with `--anchor-text` an inline one.
- `queue keep-local PAGE ID` keeps it without ever sending it (`--undo` reverses that).

**A new comment or reply whose answer was lost** is not sent again blindly. The next send
looks for a comment of yours, in the same place with the same body, that was not there
before: if there is one, the change is done. For an inline comment the place is where its
highlight stands on the page, not only the words highlighted. If you have made some other comment there
since, the change is held, since that may be it; check, then `drop` it or `post-as-new` it.
After an outcome that is unknown, the rest of the queue is not sent in that run. An edit,
resolve or delete whose answer was lost is checked against the comment itself. A comment
found gone after such a delete is taken as deleted by you, so a later sync does not report
it as deleted or hidden. A sync made before the delete is sent again still lists it as no
longer listed.

`sync --send` exits with an error when a change failed or its outcome is unknown; a held
change is not an error. With `-o json` or another format, the list and the question go to
stderr, and stdout has the report alone, with a `send` array.

Limits:

- Two copies of the queue (on two machines) can send the same comment twice. Two processes
  on one machine cannot.
- A resolve or delete can cross with a change made between the check and the send.
- A comment sent moments before a lost answer may not be listed yet: an immediate retry
  could then send it twice.
- A queued comment cannot be replied to, edited or resolved until it has been sent and
  synced.

### Reading stored comments offline

```bash
jiraiya confluence comment stored page.md          # placed against the file
jiraiya confluence comment stored - < page.md      # an unsaved buffer
jiraiya confluence comment stored 12345678         # no file, so nothing is placed
```

`confluence comment stored` prints what [`confluence sync`](#syncing-comments-for-offline-use)
stored on a page, as JSON. It sends no request and loads no credentials. The page and its
site come from the file's `page_id` and `instance`. With an ID or URL, or a file without
`instance`, the site is the configured one, or `--instance`. Neither the file nor the store
is changed.

```json
{
  "format": 1,
  "page_id": "12345678",
  "content_type": "page",
  "instance": "https://example.atlassian.net",
  "synced": true,
  "unreadable_files": 0,
  "threads": [
    {
      "id": "111",
      "kind": "inline",
      "parent_id": null,
      "author_id": "5b10a2844c20165700ede21g",
      "created_at": "2026-01-02T03:04:05.000Z",
      "version": 1,
      "updated_at": "2026-01-02T03:04:05.000Z",
      "updated_by": "5b10a2844c20165700ede21g",
      "body": "Is this still right?",
      "body_adf": { "type": "doc", "version": 1, "content": [] },
      "status": "open",
      "on_confluence": true,
      "gone_since": null,
      "deleted_by_jiraiya": false,
      "page_version": 7,
      "text_version": 7,
      "quote": "end of March",
      "original_selection": "end of March",
      "shared_only": false,
      "shared_text": false,
      "shared_parent": false,
      "shared_status": false,
      "placement": {
        "state": "on_this_text",
        "reason": "diff",
        "position": {
          "start_line": 12,
          "end_line": 12,
          "start": { "path": [3, 0], "offset": 41 },
          "end": { "path": [3, 0], "offset": 53 },
          "text": "end of March"
        },
        "candidates": [],
        "candidate_count": 0
      },
      "replies": []
    }
  ]
}
```

`format` is the version of this shape. A new field, or a new `reason`, keeps it; any other
change raises it, so ignore fields you do not know.

- `threads` are oldest first. Each is its first comment's fields, with `placement` and
  `replies`. A reply has the same fields as a comment, and `replies` holds those at every
  depth, oldest first. A reply whose parent is not stored starts a thread of its own.
- `synced` is `false` when the store holds nothing on the page: run `confluence sync`.
- `unreadable_files` counts store files that are damaged or from a newer jiraiya. What
  they hold is missing from the rest.
- `text_version` is the page version the quote was read from, or `null`.
- `candidates` lists at most 10 places; `candidate_count` says how many there are.
- Authors are account IDs. The store holds no display names.
- `version` and the fields after it describe the latest text held. They are `null` when
  none is.
- `status` is Confluence's word, such as `open`, `resolved` or `reopened`, or `null`.
- `on_confluence` is `false` for a comment no longer on Confluence (deleted, or hidden from
  you), and `gone_since` says when a sync first saw that. `deleted_by_jiraiya` is `true`
  when `sync --send` deleted it from here.
- `shared_only` is `true` for a comment that only the
  [repository store](#sharing-comments-through-git) holds: no sync of yours has seen it.
  `shared_text` is `true` when the text shown is one only the repository holds, as a later
  version than your own sync saw. `shared_parent` is `true` when only the repository says
  which thread a comment is in, and `shared_status` when `status`, `on_confluence` or
  `deleted_by_jiraiya` is the repository's word and not what your own sync saw.
- `quote` is `null` for footer comments and replies. `quote` and `original_selection` are
  what was stored, not what the file says now.
- `placement` is `null` when no file was given. Replies go where their thread does.

| `state`               | Meaning                                  | `position`               |
|-----------------------|------------------------------------------|--------------------------|
| `on_this_text`        | The words commented on are here          | where they are           |
| `text_changed`        | The place is here, with other words      | the words now there      |
| `not_in_this_version` | The words are not in this file           | `null`                   |
| `whole_page`          | A footer comment                         | `null`                   |
| `uncertain`           | It cannot be told, so nothing is guessed | sometimes; `candidates`  |

`reason` says why:

| `reason`               | Meaning                                                                      |
|------------------------|------------------------------------------------------------------------------|
| `footer`               | A footer comment                                                             |
| `marker`               | The file has the comment's `annotation-id` span                              |
| `marker_text_differs`  | The span is on other words than were stored                                  |
| `marker_repeated`      | The span is in several places                                                |
| `diff`                 | A diff from the commented version leads to these words                       |
| `context`              | Found elsewhere than the diff leads, such as after a move                    |
| `changed`              | The surrounding words are there and what is between them differs             |
| `absent`               | The words are gone                                                           |
| `repeated_text`        | Several places fit                                                           |
| `weak_context`         | The line and its surroundings do not settle it                               |
| `highlight_read_later` | The stored words were read after the comment was made, so may not be its own |
| `no_anchor`            | The store has no highlight, as for a reply left behind by a deleted thread   |

`on_this_text` is only given when the file has the span, when the highlighted line is there
as it was (with its headings and table row, and with the lines around it: both for a short
or repeated line, else at least one), or when an edit left words beside the quote on its
line. Otherwise the answer is `uncertain`, so a line moved away from both its neighbours, or
an edit near a short or repeated line, often gives that. The rules are in
[ADR-0014](adrs/adr-0014.md#placing-a-comment).

A position gives the lines of the top-level blocks it starts and ends in, counted from 1
with the frontmatter, and `start` and `end` points in the ADF that
[`convert to-adf`](#offline-conversion) makes of the same file. `path` is the
`content` indices from the document to a node, and `offset` counts UTF-16 code units in a
text node's text; on any other node, such as a mention, `0` is before it and `1` after.
`end` is after the last character. Columns in the source are not given.

### Sharing comments through git

To give teammates a page's comments with the repository, commit a
`.jiraiya/settings.json` at its root:

```json
{ "comments": { "store": "repo" } }
```

or set the same in your own [settings](configuration.md#comment-settings). Then
`confluence sync`, run anywhere in the repository, also writes the page's comments to
`.jiraiya/confluence/<site>/<page ID>/`, and says how many files it added for you to
`git add` and commit. `comment stored`, run there, shows them together with your own.
Two people can sync the same page and merge without conflicts, since each file holds one
fact and is named by what it holds.

**What is committed** can be read by everyone who can read the repository, also people who
cannot see the page, and stays in git history after the comment is deleted: comment texts,
the words highlighted with up to 80 characters on each side, statuses, account IDs, and page
version numbers, dates and edit messages. Page texts, your queue of unsent comments, your
login and credentials stay private.

**What you get from the repository** was written by whoever committed it, and jiraiya cannot
tell whether Confluence ever said it. So it is only shown:

- Queuing and sending go by your private store alone. To reply to, edit, resolve or delete a
  comment you have only through git (`shared_only` in `comment stored`), run
  `confluence sync` first.
- Where your own store and the repository's disagree on who made a comment, when, or what
  one version of it says, yours is shown. A later version, and a later status or deletion,
  from the repository does show, as a teammate's newer knowledge would: someone who can
  commit can make `comment stored` show these although Confluence has none of it.
  `shared_text` and `shared_status` mark them.
- The one thread taken from the repository for a comment you have synced yourself is that
  of an inline reply whose thread was deleted before your first sync; it is marked
  `shared_parent`.
- Nothing in the repository store stops a sync or a send. A link, a file that cannot be
  written, or a folder holding more than is read is reported on stderr and passed over.

**Switching** loses nothing: a sync always writes your private store. The first sync with
`repo` writes the comments Confluence lists then, not the earlier texts or the deleted
comments you hold privately. After switching back to `private`, the files already committed
stay in the repository and are no longer read or written.

### Version history and comparison

```bash
jiraiya confluence history 12345678
jiraiya confluence history 12345678 --since 5                      # version 5 onwards
jiraiya confluence history 12345678 --since 2027-01-01T00:00:00Z
jiraiya confluence history 23456789 --blog                         # a blog post
```

With `-o json` or `-o yaml` the history is headed by a `page` record (its ID,
title and current version) for a blog post too; a blog post's record also says
`content_type: blogpost`.

`confluence compare` compares two versions section by section (headings divide
the page), so it reports which sections changed and how. `--blog` compares two
versions of a blog post; its `page` record then says `content_type: blogpost`.
The text of a block includes what its inline nodes show: a status's text, a
date (as `YYYY-MM-DD`, in UTC), an emoji's short name (`:smile:`), a mention's
name and a smart link's URL, so changing one is a text change, counted in
words and characters. A section's path is made from its heading's other text,
so it stays the same when a status or date in the heading changes. A change
that leaves the text alone, such as a link's URL, a status's colour, an
image's size or a macro's parameters, is reported as formatting. The
attributes Confluence adds
for its own use are not changes: those named `__...`, which JFM does not carry
either and which Confluence adds to the links, images and other media of an
older version's body, and the identifiers it assigns (`localId`, a macro's ID and
`_parentId`). So comparing an older version with the current one reports only
what was edited.

```bash
jiraiya confluence compare run 12345678                          # previous against latest
jiraiya confluence compare run 12345678 --from v-5 --to latest
jiraiya confluence compare run 12345678 --from 2027-01-01 --to 2027-02-01
jiraiya confluence compare run 12345678 --detail summary
jiraiya confluence compare run 12345678 --detail full --budget 65536
jiraiya confluence compare run 12345678 --filter-section '/h2#design'

# Drill into one section with a cursor printed by `run`
jiraiya confluence compare section --cursor CURSOR --format side-by-side
```

**Version selectors** for `--from` (default `previous`) and `--to` (default
`latest`):

| Selector       | Version                                                                                                     |
|----------------|-------------------------------------------------------------------------------------------------------------|
| `latest`       | The newest                                                                                                  |
| `previous`     | The one before `--to`                                                                                       |
| `v-N`          | `N` versions before `--to`, for example `v-3`                                                               |
| a number       | That version                                                                                                |
| a date or time | The newest created at or before it (ISO 8601; UTC unless it has an offset; a date alone means its midnight) |

For `--to`, `previous` and `v-N` count back from the newest version. Every
version of the page can be selected; the whole history is listed to find it.

**Detail levels** (`--detail`):

| Level     | Output                                                                    |
|-----------|---------------------------------------------------------------------------|
| `summary` | Counts of what changed                                                    |
| `outline` | The default: each changed section with a one-line summary and a cursor    |
| `full`    | The changes in each section                                               |

**Other options:**

- `--include` chooses from `body`, `title` and `metadata` (default
  `body,title,metadata`). Confluence keeps no history of labels, so `labels` is
  refused. The `summary` counts the body's changes, so without `body` they are
  all zero; a changed title is reported in `title_change`.
- `--filter-section PATH` keeps only the given sections, such as `/h2#design`.
  Repeat it for more.
- `--min-change-chars N` drops sections with fewer than `N` changed characters.
- Runs of whitespace are ignored; `--ignore-whitespace=false` reports them. A
  cursor keeps the setting it was made with.
- `--budget BYTES` limits the output (default 16384). Output cut short says
  `truncated: true`.
- `compare section --format` is `unified` (default), `side-by-side` or
  `markdown-inline`.

### Comments

Pages and blog posts have footer comments and inline comments, which are
anchored to text. `list`, `add` and `add-inline` take `--blog` for a blog post.

```bash
jiraiya confluence comment list 12345678                   # --kind footer|inline|all
jiraiya confluence comment add 12345678 note.md
echo "Looks good" | jiraiya confluence comment add 12345678
jiraiya confluence comment add-inline 12345678 note.md --anchor-text "rollout plan"
jiraiya confluence comment replies 555 --kind inline
jiraiya confluence comment reply 555 answer.md --kind inline
jiraiya confluence comment reply 555 answer.md --kind footer --page-id 12345678 --upload-images
jiraiya confluence comment edit 555 revised.md --kind footer
jiraiya confluence comment delete 555 --kind footer
jiraiya confluence comment delete 555 --kind footer --orphan-replies   # it has replies
jiraiya confluence comment resolve 555                     # inline comments
jiraiya confluence comment reopen 555
```

- `list` shows each comment's ID, kind, resolution status, and for inline comments
  their anchored text (`Anchor: "..."` in table output, `ANCHOR` column in CSV and
  plain output). `edit`, `delete`, `replies` and `reply` need the `--kind`, and
  refuse a comment of the other kind, saying which it is, before changing anything.
- `reply` and `edit` need `--page-id` only to embed images, which are looked up
  and uploaded there. It must be the page or blog post the comment is on (for a
  comment on an attachment, the one holding the attachment): another ID is
  refused, naming the right one, with nothing uploaded or changed. A body with
  no image to embed does not use the ID, and it is not checked.
- `add`, `add-inline` and `reply` print the new comment's ID. If Confluence's
  response does not name it, the comment was still made: the command succeeds
  and says so, so do not retry it.
- `replies` lists the replies of a footer comment at every depth, each followed
  by its own replies, and names the comment each reply answers. Listing a
  reply's own replies costs a request per reply, so the walk stops at
  `--limit`, and `--max-depth 1` lists direct replies only. Inline replies all
  join the thread's first comment, so an inline thread has one level. A reply
  deleted while the thread is being read does not fail the command: with a
  warning, it is shown with no replies of its own, or left out if it had been
  edited and who wrote it could no longer be read. `list` leaves out such a
  comment too.
- A footer reply to a reply nests under it, while an inline reply to a reply
  joins the thread's first comment. A reply to a resolved inline thread leaves
  it resolved; `reopen` reopens it. When the thread's first comment cannot be
  read, the reply is still posted and the output says the thread's status is
  unknown.
- `delete` is permanent: comments do not go to the trash. After a `y` it
  deletes nothing if the body changed while the question waited. It refuses a
  comment that has replies, naming them, unless `--orphan-replies` is given;
  `--force` and `--dry-run` do not lift this. With `--orphan-replies` the
  question and `--dry-run` say what becomes of them, and a `--force` delete
  warns of it. A reply posted while the command runs can be missed.
- Cloud does not delete the replies of a deleted comment with it:

  | Deleted                                | Its direct replies become                          |
  |----------------------------------------|----------------------------------------------------|
  | a top-level footer comment             | top-level footer comments                          |
  | a footer reply                         | replies to the comment it replied to               |
  | an inline comment that starts a thread | separate open inline comments, anchored to no text |

  A footer reply that moves keeps its own replies under it. In `comment list`
  and `comment replies`, each moved reply shows the time of the delete as its
  `created` time. The inline ones no longer belong to one thread, even if the
  thread was resolved; `comment audit` lists them as `UNANCHORED`, and `comment
  reanchor` refuses them. An inline reply has no replies of its own. On Server
  and Data Center, what happens to replies is not known: they may be deleted
  too, or left outside the thread.
- Cloud keeps the highlight mark of a deleted inline comment, resolved or not,
  in the body, and makes no new version. Page view no longer highlights the text
  (what the editor does with the mark has not been checked), but
  `confluence read` (`confluence blog read` for a blog post) still shows its
  `annotation-id` span, which looks like one whose comment exists. Deleting the
  comment that starts a thread says so and names the `annotation-id`. To remove
  the mark, `confluence write` (or `confluence blog write`) the content without
  that `annotation-id`, keeping the text; this needs no `--detach-comments`. On
  Server and Data Center, what happens to the mark is not known.
- Cloud would delete a comment named with the wrong `--kind`; jiraiya reads it
  first and refuses.
- `add-inline` anchors to exact text on the page. If the text appears more than
  once, choose with `--match-index` (counting from 1). Text in code blocks does
  not count.
- `resolve` and `reopen` work on the comment that starts an inline thread: a
  reply or a footer comment is refused.
- `edit --expected-version N` fails if the comment changed since you read that
  version (shown by `comment list -o yaml`).
- `add`, `add-inline`, `reply` and `edit` refuse a blank body, naming the file,
  before any request: one with no content, or nothing but empty paragraphs,
  whitespace and line breaks. Confluence refuses one with no content without
  saying why, and would store the others as blank comments.
- `add`, `add-inline`, `reply` and `edit` refuse a body holding media whose
  attachment Confluence cannot find, read as `id=UNKNOWN_MEDIA_ID` (an
  attachment in the trash, say), before any request: Confluence would store each
  as `UNKNOWN_ATTACHMENT`. Restore the attachment and read the body again, or
  remove the media. `--unlink-media` sends the body anyway. `resolve` and
  `reopen` send no body, so they leave a comment's media as they are. See
  [media Confluence cannot find](specs/jfm.md#media-confluence-cannot-find).

Edits to a page can leave an inline comment's anchor behind. `audit` reports
anchors that drifted, and `reanchor` moves one (`--blog` for a blog post's).
Given a footer comment, a reply or a comment on another page, `reanchor` says
which it is and changes nothing. An inline comment with no marker, such as a
reply left behind when the first comment of its thread is deleted, is anchored
to no text: `audit` reports it as `UNANCHORED`, with the highlight Confluence
stores on it, if any, and `reanchor` refuses it, as it has no highlight to move.
Use `add-inline` to comment on the text again.

```bash
jiraiya confluence comment audit 12345678
jiraiya confluence comment reanchor 12345678 --comment 555 \
  --anchor-text "rollout schedule" --dry-run
```

When you edit a page as JFM, keep the `annotation-id` spans around commented
text, so that the comments stay attached. A write that drops the span of an
open comment is refused unless you pass `--detach-comments`, and so is
`confluence restore --version` of a version without the span. `reanchor` writes
the page, so it too is refused for
[unpublished changes in the editor](#unpublished-changes-in-the-editor).

### Labels, watchers and restrictions

```bash
jiraiya confluence label list 12345678
jiraiya confluence label add 12345678 --labels architecture,reviewed
jiraiya confluence label remove 12345678 --labels draft
jiraiya confluence label list 23456789                     # a blog post's, too
jiraiya confluence label list 23456789 --blog              # a blog post, and no page

jiraiya confluence watcher list 12345678                   # who watches the page
jiraiya confluence watcher list 12345678 --include-space   # and who watches its space
jiraiya confluence watcher list --space ENG -o yaml

jiraiya confluence watcher status 12345678                 # you, or --account-id ID
jiraiya confluence watcher add 12345678
jiraiya confluence watcher remove 12345678 --account-id ACCOUNT_ID
jiraiya confluence watcher add --space ENG                 # every new or changed page in a space
jiraiya confluence watcher status --label release-notes    # content with a label

jiraiya confluence restriction get 12345678
jiraiya confluence restriction get 12345678 --inherited    # and what its ancestors pass down
jiraiya confluence restriction grant 12345678 --operation update --account-id ACCOUNT_ID
jiraiya confluence restriction grant 12345678 --operation read --group developers
jiraiya confluence restriction grant 12345678 --operation read --group developers --dry-run
jiraiya confluence restriction revoke 12345678 --operation read --group developers

jiraiya confluence access get 12345678                     # general access, and who is listed
jiraiya confluence access grant 12345678 --operation update --account-id ACCOUNT_ID
jiraiya confluence access set 12345678 --general view-restricted
jiraiya confluence access set 12345678 --general open      # the list stays
jiraiya confluence access revoke 12345678 --account-id ACCOUNT_ID
```

The label commands take a page's or a blog post's ID, and the output says which
it is (`Added 1 label(s) to blog post 23456789: news.`). `--blog` says the ID is
a blog post's, and a page's is then refused, saying to drop it. A folder,
whiteboard, database, embed, slide, attachment or comment is refused by all
three, with or without `--blog`, naming what it is. To tell them apart each reads
the content's labels before it changes anything, `label remove --force` too, and
`label add` after checking its names.

`label add` prints the labels as Confluence stores them, and names those the
content already had apart from those it added (`Added no labels to page
12345678.` then `Already on page 12345678: draft.`). Before sending anything
it refuses a name containing a space, which Confluence would split into several
labels, a name with a character Confluence does not allow in a label
(`! # & ( ) * . : ; < > ? @ [ ] ^`, NUL, or whitespace such as a tab), and a
name longer than the 255 characters Confluence allows (it counts a character
outside the Basic Multilingual Plane, such as an emoji, as two), and names every
such label. It sends at most 20 labels per request, so if a later request fails
the error says how many were sent first. `label remove` tries every label and,
if any cannot be removed, says which were and which were not.

A restriction names an operation, `read` or `update`, and either a user
(`--account-id`) or a group (`--group`). Confluence addresses a group in a
restriction only by its ID, so `--group` takes the group's ID or its name, and
jiraiya looks a name up first: it must match one group's whole name (an exact
match wins over one that differs only in case). A value shaped like a group ID
(a UUID) is looked up as an ID, then as a name. [`group search`](#groups) lists
names and IDs, and `restriction get` shows each group's ID next to its name.

Someone a `read` restriction names can only view, unless an `update` restriction
names them too, even when nothing else restricts editing (as seen on a Cloud
site). So `restriction grant` keeps you from shutting yourself out, granting your
own account before the one it was asked to where needed:

- Where the content has no user or group for the operation yet, and the one
  named is not you, you are granted the operation first.
- The first `read` restriction on content that is not restricted for editing
  grants you `update` first of all, which leaves editing it to you.

```console
$ jiraiya confluence restriction grant 12345678 --operation read --account-id YOUR_ACCOUNT_ID --dry-run
Would grant read restriction on page 12345678 to user YOUR_ACCOUNT_ID: you are granted update too, so that you can still edit.
```

The output of the grant says what you were granted. A user or group the
restriction already names is said so, with nothing sent. Before granting,
`grant` reads your account and the content's restrictions; content that is
missing or in the trash is refused. Where you are to be granted ahead of another
user, that user is looked up first, and one who cannot be is refused. If a grant
fails after one to you was made, yours stays, and the error says so. `--dry-run`
makes the same reads and grants nothing.

The rule is applied when a restriction is granted. Content already restricted for
viewing with no `update` restriction naming you is not repaired by another `read`
grant: grant yourself `update`.

Before asking or revoking, and with `--dry-run`, `restriction revoke` reads what
the content is and its current restrictions (`--force` skips the prompt only).
Its question and result name the content by that type (`folder 23456789`), and a
restriction that is not in place is said so, with nothing revoked. A page, blog
post or folder in the trash is refused as such: Confluence keeps its
restrictions but does not give them, so restore it first. Other content in the
trash is answered as content that does not exist or that you cannot see.

On Confluence Cloud, a user or group holding `update` on view-restricted content
also holds `read`: revoking `read` while `update` is still held either silently
leaves `read` in place or fails with HTTP 400. When another user or group also
holds `read` (so the content stays view-restricted), `restriction revoke
--operation read` refuses and tells you to revoke `update` first (or use
`confluence access revoke` to remove all access). Revoking `read` from the sole
holder of `read` still proceeds and lifts the view restriction.

`restriction get` lists the users and groups a page's restrictions name, one per
row, all of them however long the list. `read` restricts viewing and `update`
editing; an operation with no user or group is not restricted on the page
itself. It takes a blog post's or a folder's ID too. Email addresses are left
out unless `--include-email` asks for them, and Confluence gives some users'
only to some callers.

Confluence passes view restrictions down to everything under a page or folder,
and edit restrictions to nothing
([Atlassian's article](https://support.atlassian.com/confluence-cloud/docs/add-or-remove-page-restrictions/)).
`--inherited` also lists each ancestor that has a view restriction, from the top
of the space down, in the `FROM ID`, `FROM TYPE` and `FROM TITLE` columns. To
view the content, a user must be named, directly or through a group, by every
view restriction listed: the content's own and each ancestor's. They are listed
apart for that reason, and are not added together. It takes a read of the
ancestors and one of each ancestor's restrictions, and fails, naming the
ancestor, if one cannot be read. A blog post has no ancestors. Neither form
shows space permissions, or says who is in a group.

With `-o yaml` or `-o json` the result holds `id`, `type`, `title` and
`restrictions`, one entry per `operation` with its `users` (`account_id`,
`display_name`, `account_type`, and `email` with `--include-email`) and
`groups` (`id`, `name`). `--inherited` adds `inherited`, a list of ancestors
(`id`, `type`, `title`, `users`, `groups`), empty when none restricts viewing:

```yaml
id: '23456789'
type: page
title: Q3 plan
restrictions:
- operation: read
  users: []
  groups: []
- operation: update
  users:
  - account_id: ACCOUNT_ID
    display_name: Ada Lovelace
    account_type: atlassian
  groups: []
inherited:
- id: '12345678'
  type: folder
  title: Planning
  users: []
  groups:
  - id: GROUP_ID
    name: developers
```

`watcher status`, `add` and `remove` take a page ID, `--space KEY` or `--label
NAME`, one of the three. Confluence watches a space by its key, not its ID, and
refuses a watch on a label no content has yet.

`watcher list` takes a page's or blog post's ID, or `--space KEY`, and lists
every watcher, one per row. A page's listing holds the watches of the page
itself. Confluence also notifies the watchers of the page's space, which
`--include-space` adds, with `WATCHES` saying which each row is: a user who
watches both has a row for each. There is no listing for a label's watchers,
since Confluence has none; `watcher status --label` answers for one user.

Email addresses are left out unless `--include-email` asks for them, and
Confluence gives some users' only to some callers. With `-o yaml` or `-o json`
the result holds `total`, the number of entries, and `watchers` (`account_id`,
`display_name`, `account_type`, `watches`, which is `page` or `space`, and
`email` with `--include-email`):

```yaml
total: 1
watchers:
  - account_id: ACCOUNT_ID
    display_name: Ada Lovelace
    account_type: atlassian
    watches: page
```

The `confluence_watcher_list` MCP tool also takes `offset`, to go on from an
answer that was cut at the response size limit.

With an [OAuth login](oauth.md#scopes-the-default-set-leaves-out), `--space`
needs two scopes that `jiraiya login` does not ask for unless `--scope` names
them. `watcher list` is not supported on Server and Data Center.

#### General access and specific access

`confluence access` works with the two settings of Confluence's Share dialog,
through REST API v2, on a page, blog post, folder, whiteboard or database:

- **General access** is `open` (no restriction of its own),
  `edit-restricted` (only those listed with `update` may edit) or
  `view-restricted` (only those listed may view or edit).
- **Specific access** lists users and groups, each once, with `read` (view) or
  `update` (view and edit).

Confluence keeps the two apart, unlike the `restriction` commands, where adding
a restriction can change general access. `access grant` and `access revoke`
change only the list, and `access set` only general access. Entries stay listed
while general access leaves them without effect (every entry of open content,
and a `read` entry of edit-restricted content), and `restriction get` leaves
those out.

```console
$ jiraiya confluence access get 12345678
General access of page 12345678: view-restricted

OPERATION  TYPE  ID
---------  ----  --
update     user  ACCOUNT_ID

View restrictions inherited from ancestors are not included: see `confluence restriction get --inherited`.
```

Confluence gives the list by account ID and group ID alone, so no names or email
addresses are shown: [`user get`](#users) names an account, and
`restriction get` names those whose entries have an effect. With `-o yaml` or
`-o json` the result holds `id`, `type`, `general_access`, `set_at` and `set_by`
(who restricted it, for a restriction) and `specific_access`, one entry per user
or group with its `operation`, `principal_type` and `principal_id`. `csv` and
`plain` repeat the general access on each row, and give it a row of its own when
nobody is listed.

**Locking yourself out.** Confluence refuses a change that would remove your own
edit access, and jiraiya has no option to override that. Being a space
administrator does not count, but membership of a listed group does. So before
restricting, check with `access get` that you, or a group you are in, are listed
with `update` (Confluence may already list the creator), and list yourself
otherwise:

```bash
jiraiya confluence access grant 12345678 --operation update --account-id YOUR_ACCOUNT_ID
jiraiya confluence access set 12345678 --general view-restricted
```

`access grant --operation read` for a user or group listed with `update` takes
its editing away, and the output says what it was listed with. `access set` and
`access revoke` ask for confirmation unless `--force`, and take `--dry-run`.
Each command reads the content first, trying pages, blog posts, folders,
whiteboards and databases in turn until one has the ID, and sends nothing when
there is nothing to change. Replacing the whole list, or emptying it in one go,
is not offered.

Changing another's content needs edit permission or space administration, and
restrictions need Confluence Standard or higher. With an OAuth login, a
whiteboard or database needs scopes [the default set leaves
out](oauth.md#scopes-the-default-set-leaves-out).

#### Checking permitted operations

`confluence permissions` checks what the authenticated user is permitted to do
on a Confluence page, blog post, folder, whiteboard, database, Smart Link
(embed), or space (`GET /wiki/api/v2/{collection}/{id}/operations` and
`GET /wiki/api/v2/spaces/{id}/operations`, Confluence Cloud only):

```bash
jiraiya confluence permissions 12345678                       # all permitted operations on content
jiraiya confluence permissions 12345678 --operation update,delete
jiraiya confluence permissions --space ENG                    # permitted operations in a space
jiraiya confluence permissions --space ENG --operation create:page -o yaml
```

Give either a content ID (or page/blog post URL) or `--space` (key, numeric ID,
or space URL), not both. `--operation` is repeatable and comma-separated, and
accepts either `<operation>` (such as `update`, matching any target type) or
`<operation>:<target_type>` (such as `create:page`). When `--operation` is
given, the table reports each requested check (`yes` or `-`) and structured
output (`-o yaml` or `-o json`) includes `all_allowed` and `checks` alongside
the full `operations` list Confluence returned. With an OAuth login, checking a
whiteboard, database, or Smart Link needs scopes [the default set leaves
out](oauth.md#scopes-the-default-set-leaves-out).

### Bulk changes by CQL

`confluence bulk` makes one change to every page and blog post a CQL query
matches:

```bash
# See what the query matches, and how many. Nothing changes.
jiraiya confluence bulk label add --cql 'space = ENG AND label = "draft"' --labels reviewed --dry-run

# Change them, if the query still matches that many.
jiraiya confluence bulk label add --cql 'space = ENG AND label = "draft"' --labels reviewed --expect-count 12

jiraiya confluence bulk label remove --cql 'space = ENG AND type = page' --labels draft --expect-count 40 --force
jiraiya confluence bulk move --cql 'label = "to-archive" AND type = page' --target 12345678 --expect-count 3
jiraiya confluence bulk delete --cql 'label = "obsolete" AND type = page' --expect-count 5
jiraiya confluence bulk restrict --cql 'ancestor = 12345678 AND type = page' --operation update --group editors --expect-count 8
jiraiya confluence bulk watch --cql 'space = ENG AND type = page AND creator = currentUser()' --expect-count 7
jiraiya confluence bulk unwatch --cql 'label = "release-notes"' --expect-count 2
```

A query can easily match more than was meant, so:

- `--dry-run` lists every match with its ID, type, space and title, says what
  each would get, and gives the number matched.
- Every run that changes anything needs `--expect-count N`, with `--force` or
  without, and the query must match exactly `N` results when it runs.
  Otherwise nothing is changed. Confluence's search follows changes with a
  delay, so the number can differ from that of a moment before.
- Without `--force` the matches are listed and the command
  [asks first](#commands-that-ask-first).
- A run takes at most 500 results; a query that matches more is refused.
- A query that matches anything the command does not take (a comment,
  attachment, folder, space and so on, and for `move` a blog post too) refuses
  the whole run rather than pass it over. Add `type = page`, or
  `type IN (page, blogpost)`.
- The number does not tell one set of matches from another of the same size.
  To act on exactly what a dry run listed, name its IDs:
  `--cql 'id IN (12345678, 87654321)'`.

| Command        | What each match gets                                        | Left as it is                                |
|----------------|-------------------------------------------------------------|----------------------------------------------|
| `label add`    | the `--labels` it lacks                                     | when it has them all                         |
| `label remove` | those of the `--labels` it has, removed                     | when it has none of them                     |
| `move`         | moved under `--target`, a page or folder, as its last child | when it is already directly under the target |
| `delete`       | moved to the trash                                          |                                              |
| `restrict`     | the `--operation` restriction granted to a user or group    | when it already names them                   |
| `watch`        | your watch                                                  |                                              |
| `unwatch`      | your watch removed                                          |                                              |

`watch` and `unwatch` change only your own watch, and report a match as changed
whether or not you were watching it.

`move` takes pages only. A matched page that is under another matched page is
not moved by itself, since it goes with that one: moving both would take it out
from under it. Everything under a page moves with it, matched or not. Pages are
moved in the order the query gives them, so `ORDER BY title` appends them by
title. Before anything moves, the run is refused when the query matches the
target or a page above it, or a page to be moved is in another space than the
target's and `--allow-cross-space` is not given.

`delete` only moves to the trash; there is no bulk purge.
[`confluence restore`](#drafts-the-trash-and-old-versions) brings a page back.
Pages and folders under a deleted page that the query does not match move up to
its parent, and restoring the page does not move them back.

`restrict` takes `--account-id` or `--group`, and keeps you from shutting
yourself out, both as [`restriction grant`](#labels-watchers-and-restrictions)
does:

- Where a match has no user or group for the operation yet, and the one named is
  not you, your own account is granted first.
- Someone a view restriction names can edit only if an edit restriction names
  them too. So the first `read` restriction on content that is not restricted
  for editing grants you `update` first, which leaves editing it to you.

The dry run says where either happens. A user other than you is looked up
before anything is granted. If a grant on a match fails after one to you was
made, yours stays, the report says so, and the run stops, since the next would
likely fail the same way: the matches still to be granted are `not tried`.

A label change reads each match's labels to say, in the dry run too, which would
be added or removed.

Confluence has no bulk form of these requests, so the matches are changed one at
a time, each with the requests of the single-page command. One that fails does
not stop the rest (but for a grant, as above): the report gives every match's outcome (`changed`,
`unchanged`, `failed` or `not tried`) with the reason, and the command exits
non-zero. `-o json` or `-o yaml` gives `operation`, `cql`, `dry_run`,
`matched`, the IDs by outcome (`ids`), `notes` and the `results`, and `failure`
when the run did not do all it set out to.

These commands are for Confluence Cloud. With an [OAuth login](oauth.md) they
need no scope beyond those of the single-page commands and of
`confluence search`.

### Tasks

Tasks are the action items (`- [ ]` in JFM) on pages and blog posts.

```bash
jiraiya confluence task list --assignee me --status incomplete
jiraiya confluence task list --space ENG --due-to 2026-12-31
jiraiya confluence task list --page 12345678 -o json
jiraiya confluence task get 301
jiraiya confluence task complete 301
jiraiya confluence task reopen 301
```

`task list` shows each task's ID, status, due date, assignee, the page or blog
post holding it, and its text on one line. It filters by `--status`
(`incomplete` or `complete`), by `--assignee`, `--created-by` and
`--completed-by` (an account ID, or `me`), by `--space` (a key), `--page` and
`--blog-post`, and by inclusive date ranges: `--due-from`/`--due-to`,
`--created-from`/`--created-to` and `--completed-from`/`--completed-to`. A date
alone is a whole UTC day; a due date is midnight in the assigner's time zone, so
give a timestamp with an offset (`2026-12-31T00:00:00+11:00`) for an exact
boundary. Only tasks you can view are listed.

`task complete` and `task reopen` change only the status, and need permission to
edit the page. Each change adds a version to the page, so a document read before
it is out of date: read the page again before writing it, since a write of the
older document is refused (and with `--ignore-version` would put the old task
state back). Nothing is sent when the task already has the status.

### Users

```bash
jiraiya confluence user search --query "alice"            # display names only
jiraiya confluence user get --account-id ACCOUNT_ID
```

To search by email, use `jira user search`.

### Groups

```bash
jiraiya confluence group search --query dev               # names containing "dev"
jiraiya confluence group search --limit 0                 # every group
```

`group search` lists each group's name and ID. The query matches anywhere in a
name, ignoring case.

### Bulk download

`confluence download` saves a page or folder and everything under it, or a whole
space. With `--blog` it saves one blog post (which has nothing under it), and
its JFM file says `content_type: blogpost`, so `blog write` takes it back.

```bash
jiraiya confluence download 12345678 --output-dir ./pages
jiraiya confluence download --space ENG --output-dir ./eng
jiraiya confluence download --space ENG --format adf --max-depth 3
jiraiya confluence download --space ENG --title-filter auth
jiraiya confluence download --space ENG --include-attachments
jiraiya confluence download --space ENG --output-dir ./eng --resume
jiraiya confluence download --space ENG --output-dir ./eng --on-conflict skip
jiraiya confluence download --space ENG --format html --include-attachments --output-dir ./eng-html
```

Each item has its own directory, `<id>-<title>`, inside its parent's:

```text
eng/
├── manifest.json            # pages downloaded here, by ID
├── download.log             # what each run did
└── 12345678-architecture/
    ├── index.md             # index.json with --format adf, index.html with html
    ├── meta.json
    ├── attachments/         # with --include-attachments
    └── 23456789-storage/
        ├── index.md
        └── meta.json
```

- `--title-filter` downloads pages whose title contains the text, in any case;
  the pages under the others are still searched.
- `--on-conflict` says what to do with a page or attachment file that exists:
  `backup` (default) copies it under `.backups/<time>/` and replaces it, `skip`
  leaves it, `overwrite` replaces it.
- `--resume` skips pages whose files are already there and restores deleted
  pages and attachments. It does not fetch a skipped page again because the page
  changed on the site. `manifest.json` separates paths with `/` on every
  platform, so a download started on Windows resumes on macOS or Linux, and the
  reverse.
- A `manifest.json` in the output directory that is a symbolic link, or is not a
  regular file, is not read: the command fails before it requests anything. The
  output directory itself may be a link.
- `--concurrency` (default 8) limits parallel requests. `--max-depth 0`, the
  default, is unlimited. Pages download side by side, so each `Attachment:` line
  names the page it is of.
- The command downloads all it can, then fails if any page or requested
  attachment could not be fetched, or any children could not be listed.
  `download.log` names each failure.

A page renamed or moved since an earlier download into the same directory, with
or without `--resume`, is written to its new directory. Once the new copy and
`manifest.json` are written, the old files are moved under
`.backups/<time>/<old path>`, so nothing is deleted. Moved are `index.md` or
`index.json`, `meta.json`, and the files in `attachments/` that this run saved
again in the new directory; directories left empty are removed. Anything else stays
where it is and is listed: other files of yours, a copy in the other format
(with `meta.json` beside it), attachments that were not downloaded again, and
pages below that this run did not fetch. The whole old copy is left, with the
reason, when

- `--on-conflict` is `skip`;
- nothing shows that the page was renamed or moved on the site, as when one
  download of a tree and another of a part of it share a directory. A
  `manifest.json` written by an earlier version does not record where its
  download started, so with one a move of something above a page may not show;
- the `meta.json` beside it does not name the page, the content file is
  read-only, or there is a symbolic link on the way to it.

These lines, and the `[old-moved]` and `[old-left]` entries in `download.log`,
appear only in the run that wrote the new copy: `manifest.json` then records
the new path. A run that ends in an error says how many pages' old files it
moved.

### Export to HTML

`confluence download --format html` (MCP: `confluence_download` with `format:
"html"`) writes a page tree, a space or a blog post to read in a browser. Each
page is an `index.html` in the directory it would have as JFM, holding what the
page shows (its [rendered view](#reading-a-page-as-it-shows), with macros
expanded), and the output directory gets an `index.html` listing the pages. Open
that one. The export is read-only: like a rendered read, it is refused as a
body.

```bash
jiraiya confluence download 12345678 --format html --include-attachments --output-dir ./export
```

What works offline:

- Links between exported pages, each page's links up to the pages above it and
  down to those below it, and the list of pages.
- With `--include-attachments`, the PNG, JPEG, GIF, WebP, AVIF and BMP images
  attached to the exported pages.
- With `--include-attachments`, links to attachment files of these types:
  `.avif`, `.bmp`, `.csv`, `.doc`, `.docx`, `.gif`, `.gz`, `.jpeg`, `.jpg`,
  `.json`, `.md`, `.mov`, `.mp3`, `.mp4`, `.odp`, `.ods`, `.odt`, `.pdf`,
  `.png`, `.pptx`, `.txt`, `.webp`, `.xlsx` and `.zip`.

What does not:

- Any other image is not shown, so that opening a page loads nothing: one on
  another web site, one attached to a page outside the export, an SVG (which can
  hold script), and every image without `--include-attachments`. The page has a
  link to where the image is instead, or only its name where no link can be
  made. Emoji and small icons become their text.
- An embedded frame is a link to what it showed.
- A link to anything outside the export goes to the site, or wherever it led. So
  does a link to an attachment of a type not listed above, such as HTML or SVG:
  the file is saved in `attachments/`, and is not linked. Treat what is in that
  folder as you would any download. A link that is not an `http`, `https` or
  `mailto` one, or is over 2048 bytes, is only its text.
- A link to a page that could not be exported goes to that page on the site, or
  to the copy an earlier run left.
- Emoji with no character of their own show as `:name:`.
- What Confluence leaves to the browser is missing, as in a rendered read;
  single Jira issues and page trees are filled in the same way.

The pages are written from a list of what they may hold, so no script, event
handler, form or form field, frame or `javascript:` or `data:` address of a
page's is in them, and of a page's own styling only text and background colours
and alignment are kept. Each also carries a Content-Security-Policy that allows
only its style sheet, inline styles, and images from local files (or, if the
export is put on a web server, from that server), should anything get past.

- An export needs its own directory: one holding pages downloaded as JFM or ADF
  is refused, since `manifest.json` would then no longer list those files for
  `confluence push`.
- An `index.html` in the output directory that is not an export's list of pages
  is left as it is, and no list is written.
- The list of pages covers every page `manifest.json` records, so exporting a
  second tree into the same directory adds it. Links are only made between the
  pages of one run.
- A list of pages that changes is copied under `.backups/` first, unless
  `--on-conflict` is `overwrite`. With `skip` it is left as it was, so it does
  not list pages that are new.
- `--resume` and `--on-conflict skip` leave a page that is there as it is, so
  its links and images are those of the run that wrote it. The exception:
  `--resume` writes a page again if an attachment it may show could not be
  saved, or a page it links to could not be exported (not with `--on-conflict
  skip`, and not without `--include-attachments` where the page was written
  with it). To add the images to an export made without
  `--include-attachments`, run it again without `--resume`.
- Pages are written once all of them are listed, so a cancelled export may have
  none.

There is no PDF or Word export: the published Confluence Cloud REST APIs (v1
and v2) have no operation for either. Confluence's own export menu does both,
and a browser can print a page of the HTML export to PDF.

### Publishing a folder

`confluence push` is the counterpart to `confluence download`: it walks a local
directory of JFM/Markdown (`.md`) files in parent-before-child order and
publishes it as a Confluence Cloud page tree.

```bash
jiraiya confluence push ./docs --space ENG --dry-run
jiraiya confluence push ./docs --space ENG --parent 12345678
jiraiya confluence push ./docs --space ENG --title-prefix "Draft: " --force
jiraiya confluence push ./eng --message "Refresh handbook"
```

Both hand-authored folders and `confluence download` directories work:

- `index.md` at the root becomes the root page (under `--parent`, frontmatter
  `parent_id`, or the top level of the space), and sibling `.md` files and
  subdirectories go under it. Without a root `index.md`, each top-level `.md`
  file or subdirectory container is a separate root.
- A subdirectory `<sub/>` with `.md` files inside takes `<sub/>/index.md` or a
  paired sibling `<sub/>.md` as its container page (having both, or neither, is
  refused). Directories without `.md` files (such as `assets/`), `attachments/`
  and hidden entries (`.git`, `.backups`) are skipped during page discovery, and
  symbolic links or paths resolving outside `DIR` are refused.
- Titles come from frontmatter `title`, else a leading `# Heading` (which is
  stripped from the body so the title is not shown twice), else the file or
  directory name, with `--title-prefix` prepended when given.
- Local images (`![alt](relative/path.png)`) inside `DIR` are uploaded as
  attachments on their page (or given a new attachment version when their
  SHA-256 changes). One on a line of its own becomes a Confluence `file` media
  node (a `mediaSingle`); one among other text, in a heading, a table cell or a
  list item beside text, becomes an inline image (a `mediaInline` of `type`
  `image`), as it does with `--upload-images`, and the plan warns that it shows
  in the line. The inline one has no layout, caption or `link`, and a mark
  around it (such as bold) is not kept on it. An image inside a link,
  `[![alt](x.png)](url)` among text, is not uploaded: it keeps only its alt text
  (its address, with none), linked to `url`, and `push` warns that it is not
  uploaded. The same rules apply to an image among text as to one on a line of
  its own, so one whose path is not an image, is absolute, leads outside `DIR`,
  or names a file that is not there now fails the whole push, where it used to
  be written as a link. The error names the page and the path:
  `index.md: Refusing to upload ...: must have one of the extensions ...`,
  `index.md: Refusing the absolute image path ...`,
  `index.md: ...resolves outside the pushed directory`, or
  `index.md: Failed to read image file ...: it does not exist`. A heading's
  title is made of its image's alt text, as before. The second push of a folder
  that is unchanged uploads nothing and writes nothing, for an inline image as
  for a block one. The width and height Confluence adds to a stored image are
  not taken for a change, and so a size added to or taken off an image in the
  Markdown (`{width=50}`) is not seen as one either, inline or block: edit
  something else on the page to push it.
  Relative `.md` links between pages in `DIR` (preserving `#fragment` anchors)
  are rewritten to their Confluence page URLs, including forward links to pages
  created later in the same push.
- A page may be text someone else wrote, so `push` uploads an image under the
  rules of [`--upload-images`](specs/jfm.md#embedding-attachments-by-name): a
  path relative to the Markdown file, with an image extension (`png`, `jpg`,
  `jpeg`, `gif`, `webp`, `svg`, `bmp`, `tif`, `tiff`, `ico`, `avif`, `heic`, in
  any case), naming a regular file (not a symbolic link) that is still inside
  `DIR` once resolved, of at most 25 MiB. The extension is checked by name, not
  by content. A query or fragment (`shot.png?v=2`) is not part of the name,
  while a file named `shot#2.png` can be written as it is; see the same section
  for how the two are told apart. An image that breaks a rule fails the whole
  push, dry runs included, before anything is uploaded or written. A link to a file,
  `[spec](spec.pdf)`, uploads nothing and is sent as written. To put another
  kind of file or a larger one on a page, use `confluence attachment upload`.
- What is uploaded is what was checked. `push` hashes each image as it checks
  it, and reads it again, one at a time, to upload it, from a file opened where
  it was checked. An image that has changed, or that a link now stands in the
  way of, is not uploaded and ends the push there: the pages already written
  stay, `manifest.json` records them, and running the push again carries on. A
  hard link inside `DIR` to a file outside it, a file system mounted inside
  `DIR`, or a directory moved into the place of another, is not told apart from
  the other files there.
- The `.md` files and `manifest.json` are read the same way, from where `push`
  found them: one that a link stands in the way of by the time it is read ends
  the push before anything is sent. A page swapped for a link while the folder
  is still being walked is not caught if the link leads to another file inside
  `DIR`; one leading outside is refused. `push` also does not write
  `manifest.json` once `DIR` has become a link to somewhere else, or lies below
  one. What it wrote on Confluence is then not recorded, and the error names the
  pages it created and updated. A link put there in the instant between that
  check and the write is still followed.
- `manifest.json` in `DIR` records each page's ID, path (`/`-separated),
  `parent_id`, `space_key`, `version` and attachment SHA-256 digests, preserving
  any `root` entry written by `confluence download`. Re-pushing an unchanged
  folder skips unchanged attachments and pages without creating new versions.
  The progress line of each page (`v3`), and `pages[].version` of the MCP
  result, give a version only when Confluence named it: none for an updated
  draft, which stays at version 1, or when the answer does not say. A
  page in `manifest.json` whose local `.md` file was removed is left untouched
  on Confluence with a warning.
- `--dry-run` checks the folder, titles, parents, inline-comment anchors and
  editor drafts and prints planned creates, attachment uploads/updates and
  unified JFM diffs without writing (and validates locally with a warning when
  no credentials are configured). Updates honour `--message`, `--ignore-version`,
  `--detach-comments`, `--overwrite-editor-draft` and `--unlink-media`, and ask
  for confirmation unless `--force`.

### Attachments

```bash
jiraiya confluence attachment list 12345678                    # shows attachment IDs
jiraiya confluence attachment upload 12345678 diagram.png --comment "First draft"
jiraiya confluence attachment update 12345678 att98765 diagram-v2.png
jiraiya confluence attachment download att98765 --out-file ./downloads/
jiraiya confluence attachment delete att98765                  # to the trash
jiraiya confluence attachment restore att98765                 # from the trash; asks first
```

- `upload` adds a new attachment. A name the page already has, in any case, is
  refused; use `update` to add a version. On Cloud, `upload` prints the
  attachment's media `file_id` UUID alongside its attachment `id` (it is also
  in `attachment list <page-id> -o yaml`). To embed an uploaded image or video
  in a page's JFM body, reference that `file_id` with
  `collection=contentId-<page-id>` and write the page:

  ```markdown
  ![Diagram](){type=file id=UUID collection=contentId-12345678}
  ```

  It also prints that image as a `jfm:` line, and `confluence write`,
  `confluence blog write` and the `comment add`, `add-inline`, `reply` and
  `edit` commands (`reply` and `edit` with `--page-id`, the page or blog post
  the comment is on) embed `![alt](attachment:<id or filename>)` as an
  attachment of the page or blog post, and with `--upload-images` upload and
  embed images given by a local path, relative to the input file. So do
  `confluence patch` (in the section's new content), `confluence edit` (where a
  local path is relative to the directory of the document being edited) and
  their `blog` forms. See "Embedding attachments by name" in the
  [JFM specification](specs/jfm.md).

  For a non-image file, embed it inline with
  `:media-inline[]{id=UUID collection=contentId-12345678}` instead (Confluence
  keeps `mediaSingle` only for images and videos). On Cloud a
  [draft](#drafts-the-trash-and-old-versions) page or blog post, never
  published, takes uploads too, and its attachments download, here and with
  `confluence download --include-attachments`.
- `update` adds a version and keeps the attachment's name unless `--filename`
  renames it, and its comment (shown as the description) unless `--comment`
  gives another; `--comment ""` clears it. It also takes `--minor-edit`. An
  attachment in the trash is refused, with nothing uploaded: Confluence would
  leave it there and add the file as a new attachment. Restore it from the
  trash first (restoring its page, if that is there too, brings it back), or
  add the file to a page that is not in the trash with `upload`.
- `download` writes to the attachment's name in the current directory, or to
  `--out-file` (a directory keeps the name). The name loses its
  [control and bidirectional characters](#text-from-the-site-in-your-terminal),
  and may [change on Windows](#attachment-file-names-on-windows).
  It replaces a file only with `--overwrite`.
- `delete` moves an attachment to the trash. One that is already there is
  refused, with nothing deleted, by `--dry-run`, the question and `--force`
  alike.
- `delete --purge` deletes an attachment permanently and needs space
  administrator permission. Confluence purges only what is in the trash, so one
  that is not there yet is moved there and then purged, as the question and
  `--dry-run` say; if the purge fails, it is left in the trash, and the error
  says so. If a trashed attachment is restored while the question waits,
  nothing is deleted. Nor is anything after a `y` to a purge, of a trashed
  attachment or of one still to be moved there, if the attachment's version or
  name has changed, or it has moved to other content: a version uploaded
  meanwhile would be purged unseen. A move to the trash is not refused for that.
  With `--force` nothing is asked, and there is nothing to compare. Confluence
  has no conditional delete, so a version uploaded between that last read and
  the delete is still not seen.
- `restore` brings a trashed attachment back to `current` status on Confluence
  Cloud (asking for confirmation unless `--force` is given; `--dry-run` runs
  the same checks and prints the planned `PUT` request without restoring). An
  attachment that is not in the trash is refused, as is one whose filename
  another current attachment on the same content has taken since (ignoring
  case). Server/Data Center PAT clients are refused before anything is sent.

A dry run of a trashed attachment:

```text
$ jiraiya confluence attachment delete att98765 --dry-run
Error: Deleting attachment att98765 (diagram.png on page 12345678) would be refused
  Caused by: Attachment att98765 is already in the trash; pass --purge (MCP: `purge`) to delete it permanently
```

### Content and space properties

```bash
jiraiya confluence property list --page 12345678
jiraiya confluence property get --page 12345678 my.app.meta
jiraiya confluence property set --space ENG my.app.config --value '{"enabled":true}'
jiraiya confluence property set --blog 12345678 my.app.tag --file value.json --message "update tag" --dry-run
jiraiya confluence property delete --comment 98765432 my.app.note --force
```

`confluence property` lists, reads, sets, and deletes Confluence Cloud REST API
v2 properties on a page (`--page`), blog post (`--blog`), comment (`--comment`),
or space (`--space`). `--page`, `--blog`, and `--space` also accept a pasted
Confluence URL; `--space` accepts either a space key (such as `ENG`) or a
numeric space ID.

- `set` creates the property when the key does not exist yet (`POST`) or updates
  it with an automatically incremented `version.number` (`PUT`) when it already
  exists; `--message` records a version message on update. Pass JSON via
  `--value <JSON>` or `--file <PATH>` (`-` for standard input).
- `--dry-run` on `set` and `delete` resolves the target and any existing
  property and prints the exact request that would be sent without modifying
  anything.
- `delete` prompts for confirmation unless `--force` is passed.
- Confluence Cloud only: Server/Data Center PAT clients are refused before
  anything is sent.

### Endpoints Atlassian does not publish

A few calls to Confluence Cloud use endpoints that Atlassian's published API
descriptions do not list, so they can change or go without notice:

- **`GET /wiki/rest/api/content/{id}`**, which reads any content by ID alone.
  jiraiya needs to read content without knowing its type in five places, and
  first asks the published v2 reads of the types that matter there:

  | Read for                                                  | v2 reads asked first |
  |-----------------------------------------------------------|----------------------|
  | The parent of a new page or folder                        | pages, folders       |
  | A move: what moves, its target, and the read-back         | pages, folders       |
  | Whether content refusing an upload or download is a draft | pages, blog posts    |
  | What an ID that is no page or blog post is                | folders              |
  | What a download's root is, where an OAuth login cannot    | blog posts           |

  The last is made only when the root is no page, no read of a container has
  it, and an OAuth login was refused one of those reads. It uses the v1 read
  only when the v2 reads in the table do not answer with the content: for any
  other type (such as a whiteboard, database, Smart Link, slide, comment or
  attachment), for an ID that does not exist or that you may not view, and when
  a v2 read, or the read of the space's key, fails. Where only the space's read
  failed, and the v1 read is gone or refused, a move reports the space read's
  failure. v2 also publishes reads of
  whiteboards, databases and Smart Links. The table leaves them out, as their
  scopes (`read:whiteboard:confluence`, `read:database:confluence` and
  `read:embed:confluence`) are not in the default set of an
  [OAuth login](oauth.md). They are asked where the type's own read is wanted:
  by `confluence download`, to find a root that is not a page, and by a move,
  after the page and folder reads, to read the space of what moves or of its
  target; what moved is then read back by the read of its type alone. A read
  refused for its scope (or with a 403) does not stop the next being asked. A
  download [copes with a login that lacks the
  scopes](oauth.md#scopes-the-default-set-leaves-out). A move does not: when no
  read finds the content, it is refused, naming the scopes the login lacks.
  `--allow-cross-space` (MCP `allow_cross_space`) moves it without them, but
  also drops the check that keeps a move within one space.
- **`PUT /wiki/rest/api/content/{id}`**, for `confluence folder restore` and
  `confluence attachment restore`. v2 publishes folder create, read and delete
  and attachment read and delete, but no update or restore.
- **`/wiki/api/v2/slides/{id}`** with its `ancestors` and `direct-children`, for
  the children, download root and ancestors of slide content. v2 publishes no
  slide operations.

Atlassian listed the v1 content read and update for removal in
[RFC-19](https://community.developer.atlassian.com/t/rfc-19-deprecation-of-confluence-cloud-rest-api-v1-endpoints/71752).
They answered an API token when last tried (December 2026). With an
[OAuth login](oauth.md), `GET /wiki/rest/api/content/{id}` answers `410 Gone`
(verified December 2026), as others had
[reported](https://github.com/sooperset/mcp-atlassian/issues/1598): what only
that endpoint serves fails under OAuth and needs an API token (while
`confluence download` handles the `410` and names the opt-in container read
scopes).

Attachment downloads follow the link Confluence gives for each attachment. When
tried on Cloud, for a page, a draft and a blog post, it was
`/wiki/rest/api/content/{id}/child/attachment/{attachmentId}/download`, which v1
publishes. The [development information](#history-and-development-information)
of Jira uses endpoints that are not published either. On Server and Data Center,
`/rest/api/content/{id}` is that product's own REST API.

### Confluence Server and Data Center

With a personal access token (`--auth-mode bearer`, `ATLASSIAN_PAT`), jiraiya
treats the site as Confluence Server or Data Center. Those serve only the v1
REST API, at `/rest/api` under the instance URL (which holds any context path),
not Cloud's `/wiki/rest/api` or REST API v2 (`/wiki/api/v2`). They store bodies
in storage format rather than ADF, and name users by user name rather than
account ID. A command either calls the v1 endpoint, or is refused before
anything is sent:

```text
Error: Reading a Confluence page or blog post is not supported on Confluence Server/Data Center yet: it reads or writes the body as ADF, and Server and Data Center use storage format instead (`--format storage`, MCP `format: "storage"`, on `confluence` and `confluence blog` `read`, `write` and `create`, and on `comment list/add/reply/edit`, passes it through as it is), so nothing was sent. See "Confluence Server and Data Center" in the user guide for what works there
```

These commands, and their MCP tools, work with a personal access token:

| Area        | Commands                                                                                                                                                            |
|-------------|---------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Search      | `search` (CQL or the filters), and the Confluence half of `jiraiya search`                                                                                          |
| Labels      | `label list`, `label add`, `label remove`                                                                                                                           |
| Tree        | `children` (an ID or `--space`, and `--recursive`)                                                                                                                  |
| Spaces      | `space list`, `space get`, `space pages`                                                                                                                            |
| History     | `history`                                                                                                                                                           |
| Blog posts  | `blog list`, `blog delete`                                                                                                                                          |
| Bodies      | `read`, `write`, `create`, `blog read/write/create` and `comment list/add/reply/edit`, with `--format storage` ([below](#storage-format-on-server-and-data-center)) |
| Deleting    | `delete` (single page to the trash, or with `--purge`), `comment delete`                                                                                            |
| Attachments | `attachment list`, `download`, `upload`, `update`, `delete`                                                                                                         |
| Watchers    | `watcher status/add/remove` on a page or a space                                                                                                                    |
| Users       | `user get`                                                                                                                                                          |
| Tasks       | `long-task status`                                                                                                                                                  |
| Other       | `auth status --service confluence`                                                                                                                                  |

Some of them answer differently there, because the v1 API does:

- **Paging.** `space list`, `space pages`, `blog list` and `attachment list`
  return the offset of the next response as `next_cursor`. Pass that number back as the cursor; any other
  cursor is refused.
- **Users.** Server and Data Center have no account IDs, so the author that
  `space pages`, `blog list` and `history` report is the user name (or the
  user key when there is no name). Where a command takes an account ID,
  `user get --account-id` and `watcher --account-id` (MCP: `account_ids`,
  `account_id`) take a user name there, or `key:` and a user key, such as
  `--account-id key:402880824ff933a4014ff9345d7c0002`. A blank value is
  refused, or for `user get` recorded as an error. `user get` shows the user
  name, key and display name, and no email address or account type. Naming
  another user to `watcher` needs a Confluence administrator.
- **Search.** `--excerpt` sends `highlight`, `indexed` or `none`. Titles and
  excerpts are as the server sends them, apart from the highlight markers,
  which are removed, so they may hold HTML entities. A user hit's ID is the
  user name (or the user key). The CQL is read by the server, so a type or
  field that only Cloud has (such as `folder` or `whiteboard`) is its error to
  report. A response with no link to the next one, but a `totalSize` beyond
  it, is followed by a request for the next `start`. `user search` and `bulk`
  stay refused.
- **`long-task status`.** Server and Data Center do not say whether a task has
  finished, so there is no `finished` field: `table` shows a `State` of
  `incomplete`, `complete` (100%) or `complete, not successful`, and the
  task's messages. No command that waits for a task runs there.
- **Children.** Only pages hold pages there: no folders, whiteboards or
  databases.
- **`space get`** takes a space key (v1 has no lookup by space ID). It shows
  no permitted operations, creator or creation date, since v1 has none to give.
- **`space pages`** lists only current pages, in the server's order, so a
  `--status` other than `current` and every `--sort` are refused before
  anything is sent.
- **`history`** sends one request per version, newest first, because v1 has no
  version listing there. `--limit` (20 by default) and `--since` bound it.
  A version deleted from the page's history is skipped.
- **`blog list`** lists in the server's order, so `--sort` is refused before
  anything is sent. Its statuses are `current` and `trashed`, and the space
  it reports is the space's numeric ID.
- **Deleting.** v1 deletes content of any type by ID, so `delete`,
  `blog delete`, `attachment delete` and `comment delete` first read the ID
  and refuse it, with nothing deleted, when it names another type, when the
  server does not say its type, or (for `comment delete`) when it names a
  comment of the other `--kind`. `comment delete` also lists the comment's
  replies, and refuses it without `--orphan-replies` when it has any.
  `--purge` sends a second request, `DELETE ...?status=trashed`, which purges
  the item from the trash. `--draft` (discarding a draft) is refused: the
  Server and Data Center REST reference does not say that deleting a draft
  leaves a published page alone, so discard it in Confluence itself.
- **Attachments.** One v1 listing serves pages and blog posts alike, and the
  download link is resolved under the instance URL, context path included.

`open`, and `--web` on `read`, `blog read` and `search`,
[open the browser](#opening-in-the-browser) without sending a request, so they
work too.

These are refused until each gets its Server/Data Center form:

- **Rendered reads** (`read --rendered`), which use REST API v2.
- **Bodies** (ADF on Cloud, storage format there) without `--format storage`,
  and every command that does not take it: `edit`, `patch`, `publish`,
  `restore` from the trash, `download`, `push`, `compare`, `create --template`
  and `comment replies/add-inline/audit/reanchor`.
- **Discarding a draft**: `delete --draft` and `blog delete --draft`.
- **Cloud-only endpoints**: `delete --recursive`, `move`, `copy`,
  `restore --version`, `archive`, `views`, `likes`, `stale`, every `folder`,
  `whiteboard`, `database`, `smart-link`, `status` and `task` command,
  `comment resolve/reopen`, `restriction get/grant/revoke`,
  `access get/set/grant/revoke`, `permissions`, `group search`, `user search`,
  and `watcher` on a label.
- **A different request or response**: `space create/update/delete`,
  `attachment restore`, `property` and `watcher list`.
- **Account IDs**: `set-owner`.

#### Storage format on Server and Data Center

Server and Data Center hold a body in storage format, an XHTML dialect.
`--format storage` passes it through as it is: a read gives the string
Confluence holds, a write sends the input whole, and nothing is converted,
trimmed or added. JFM is not available there
([ADR-0012](adrs/adr-0012.md) records why).

```bash
jiraiya confluence read 12345678 --format storage --out-file page.xml
# stderr: The page is at version 7: a write with --format storage takes --expected-version 7
jiraiya confluence write 12345678 page.xml --format storage --expected-version 7 --dry-run
jiraiya confluence write 12345678 page.xml --format storage --expected-version 7
jiraiya confluence create body.xml --format storage --space ENG --title "New page" --parent 12345678

jiraiya confluence blog read 23456789 --format storage
jiraiya confluence blog create body.xml --format storage --space ENG --title "News"

jiraiya confluence comment list 12345678 --format storage -o yaml   # body_storage, replies included
jiraiya confluence comment add 12345678 comment.xml --format storage
jiraiya confluence comment reply 34567890 reply.xml --kind footer --format storage
jiraiya confluence comment edit 34567890 comment.xml --kind footer --format storage --expected-version 2
```

The MCP tools `confluence_read`, `confluence_write`, `confluence_create`, their
`confluence_blog_*` forms, `confluence_read_to_file` and
`confluence_comment_list/add/reply/edit` take `format: "storage"`. A read
returns the body and then, apart from it, the version, which a write takes as
`expected_version`.

- **The version.** A body carries none, so a write of a page or blog post needs
  `--expected-version`, or `--ignore-version` to replace whatever is there. The
  update also names the version it makes, so Confluence refuses it when an edit
  lands in between. `comment edit` takes `--expected-version` as it does on
  Cloud, optionally.
- **What a write changes.** The body, and with `--message` the version message.
  The title, parent and labels stay. A body Confluence already holds is not
  sent (`--allow-unchanged` sends it). A blank body is not written over one
  that is not blank, and a comment is never blank.
- **What is refused as input.** A JFM document, an ADF document and a section or
  rendered read. Markdown without frontmatter cannot be told apart from storage
  format, so it is sent as it is.
- **Creating** takes `--space` and `--title`, and for a page `--parent`. A dry
  run of a create checks the input alone: it reads nothing from the site.
- **Comments.** New comments and replies are footer comments. Adding an inline
  comment, and replying to one, are refused.
- **What Confluence does with it.** Confluence checks the XHTML, and may
  rewrite what it stores (adding macro IDs, for one), so a later read need not
  match the file byte for byte.
- **Cloud** gives storage format to `read` only, and refuses it for a write, a
  create or a comment.

These requests are written from Atlassian's Data Center REST reference and
tested against a mock server. They have not been sent to a Server or Data
Center site.

## Combined search

`jiraiya search <QUERY>` searches Jira (`text ~`) and Confluence
(`siteSearch ~`) concurrently and returns merged results, each carrying its
source (`jira` or `confluence`), content type (`issue`, `page`, `blogpost`,
`comment`, `attachment`, `folder`, `space`, …), ID (issue key or content ID),
container (project or space key), last-updated date, title, URL and plain-text
excerpt (mirrors the `atlassian_search` MCP tool).

```bash
jiraiya search "deploy pipeline"
jiraiya search "login timeout" --sort date --limit 10
jiraiya search "architecture" --project PROJ --space ENG
jiraiya search "oauth" --source confluence --excerpt none -o json
```

- `--source jira,confluence` narrows the search to one product (default: both).
- `--project <KEY>` scopes the Jira side (also takes a project URL) and
  `--space <KEY>` scopes the Confluence side (also takes a URL in the space);
  either is refused when its product is excluded by `--source`.
- `--sort relevance` (the default) keeps each product's server-side relevance
  order and interleaves hits round-robin so neither product buries the other.
  `--sort date` sorts newest first by last-updated timestamp across both
  products.
- `--excerpt highlight|indexed|none` controls excerpts for both products
  (`highlight` is the default). Jira excerpts are extracted from the issue's
  description (`none` skips fetching descriptions).
- If one product fails while both are searched (for example on a site with only
  Jira, or an OAuth login missing one product's scope), the other product's
  results are still returned alongside a warning and `sources.<product>.error`
  in JSON/YAML output. If all requested products fail, the command exits with
  an error.

## Activity report

`jiraiya activity` (also aliased as `jiraiya standup`) builds a standup / user
activity report across Jira and Confluence for a time window (mirrors the
`atlassian_activity` MCP tool):

1. **Jira issues** the user created or updated in the window (`updatedBy`),
   enriched with their field-level changelog entries via bulk changelog fetch;
2. **Jira worklogs** the user logged in the window (`worklogAuthor` +
   per-issue worklog fetch), with summed `total_time_spent` /
   `total_time_spent_seconds`;
3. **Confluence content** (pages, blog posts, comments, etc.) the user
   contributed to (`contributor`) that was modified in the window.

```bash
jiraiya activity                                    # last 24h (1d)
jiraiya standup --since 7d                          # last 7 days
jiraiya activity --since 2026-12-01 --until 2026-12-05
jiraiya activity --project PROJ --space ENG --limit 50
jiraiya activity --source confluence -o json
jiraiya activity --account-id 557058:00000000-0000-0000-0000-000000000000
```

- `--since <DUR_OR_TS>` sets the inclusive start of the window (default: `1d`).
  Accepts relative durations (`30m`, `2h`, `1d`, `2w`), dates (`YYYY-MM-DD`,
  midnight UTC), or RFC 3339 timestamps.
- `--until <DUR_OR_TS>` sets the inclusive end of the window (default: now).
  A date-only `YYYY-MM-DD` runs through end-of-day UTC (`23:59:59.999Z`), so
  `--since 2026-12-05 --until 2026-12-05` covers the full day.
- `--source jira,confluence` narrows the report to one product (default: both).
  `--source confluence` without `--account-id` queries Confluence directly with
  `contributor = currentUser()` without contacting Jira.
- `--account-id <ID>` reports on another Atlassian Cloud user instead of the
  authenticated user.
- `--project <KEY>` and `--space <KEY>` scope Jira and Confluence respectively
  (both accept pasted project/space URLs) and are refused if their product is
  excluded by `--source`.
- `--limit <N>` caps each section independently (default `25`, `0` for all).
- `-o table` prints grouped standup sections; `-o csv` and `-o plain` flatten
  all activity into fixed columns (`SOURCE`, `KIND`, `ID`, `CONTAINER`,
  `TIMESTAMP`, `TITLE`, `DETAIL`, `URL`).
- If one product fails while both are queried, the other product's activity is
  still returned alongside a warning and `sources.<product>.error`.
- **Notes and caveats**: Cloud only (refused on Server and Data Center).
  Confluence CQL `contributor` matches any content the user ever edited whose
  last modification falls in the window, even if another user made the latest
  edit. Jira issues where the user only added or edited a comment appear in
  `jira_issues` with empty `changes` when their `updated` timestamp falls in
  the window.

## Offline conversion

`convert` translates between JFM and ADF without credentials or network access.

```bash
jiraiya convert to-adf page.md > page.json
jiraiya convert to-adf page.md --compact
cat issue.md | jiraiya convert to-adf
jiraiya convert from-adf page.json > page.md
jiraiya convert to-adf page.md --source-map
jiraiya convert splice page.md edited.json > new.md
```

- `to-adf` drops the frontmatter of a whole document and checks the result
  against the Confluence content model; `--no-validate` skips the check. The
  `atlassian_convert` MCP tool runs the same check, and `validate: false` skips
  it there.
- `from-adf --strip-local-ids` omits `localId` attributes, for easier reading.
  Do not write such output back: the IDs identify task items and other stateful
  nodes. It keeps the `annotation-id` spans of inline comments.

### Source lines of each block

`to-adf --source-map` tells an editor or a preview which lines each top-level
block came from, so that it can show or edit the source of one block:

```json
{
  "adf": { "version": 1, "type": "doc", "content": [] },
  "sourceMap": [{ "startLine": 5, "endLine": 6 }]
}
```

`sourceMap[i]` belongs to `adf.content[i]`. Lines count from 1 in the input as
given, frontmatter included, and `endLine` is the block's last line: its
`{…}` attributes line if it has one, never a blank line after it.

Adding `--text-map` also prints `textMap`, which says where the text itself is,
so that an editor can carry a cursor between the source and the document. Each
entry is a stretch of one text node that stands character for character on one
source line:

```json
{ "path": [0, 1, 0, 0], "offset": 0, "line": 7, "column": 3, "length": 5 }
```

`path` is the `content` indices that lead from the document to the text node,
`offset` where the stretch starts in that node's text, and `line` and `column`
where it starts in the input, both counted from 1. `column`, `offset` and
`length` are in UTF-16 code units, as JavaScript counts. Each entry is checked
by parsing its block again with a marker at that place, and one that does not
hold is left out: text written some other way than it reads, such as an escaped
or generated character, and nodes without text, such as mentions and statuses,
have no entry. The checks on one block are limited in number, so a large block
where many places are in doubt can lack a few more.

### Writing edited ADF back into JFM

`from-adf` writes a whole new document, in its own style. `splice` instead takes
the JFM the ADF was read from and the edited ADF (a file, or standard input),
and changes only what differs:

```bash
jiraiya convert to-adf page.md > page.json
# … edit page.json …
jiraiya convert splice page.md page.json > new.md
```

- The frontmatter, and every block the edit leaves alone, keep their source byte
  for byte. With no edit, the output is the input.
- A changed block is rewritten as narrowly as it can be while reading back as
  the edited ADF: where that fails, the block is rendered anew, then its
  neighbours, and at worst the whole body.
- A rewritten part may lose your style there, such as line wrapping, the padding
  of a pipe table, or the spelling of a bare link.
- One line on standard error says what happened:
  `splice: merged=1 rendered=0 added_or_removed=0 full_rewrite=false lossy=false`.
  The counts are of blocks, `full_rewrite=true` says the whole body was written
  anew, and `lossy=true` says the result does not read back as exactly the
  edited ADF, because JFM cannot say it. Check the result before writing it to
  Jira or Confluence when it does.
- `splice` does not check the content model; run `to-adf` on the result to check it.

`jiraiya resources show specs/jfm` prints the JFM specification, and
`jiraiya resources show specs/ai-workflow` a short
[guide](specs/ai-workflow.md) to changing an issue or page, to give an
assistant.
