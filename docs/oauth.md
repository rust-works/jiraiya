# Signing in with OAuth 2.0 (3LO)

`jiraiya login` signs in to Atlassian Cloud in your browser, as an alternative
to an [API token](../README.md#authentication). Jira and Confluence then see
requests made on your behalf by an OAuth app, with only the scopes you gave that
app. The login is kept in `~/.jiraiya/settings.json` and refreshed on its own, so
it also serves the MCP server.

Atlassian's token exchange needs the app's client secret, so jiraiya ships no
app of its own: you register one once (about five minutes) and tell jiraiya its
client ID and secret. Use an API token instead when you do not want that, or
for Server and Data Center, which OAuth 2.0 (3LO) does not cover.

> jiraiya's tests run against mock servers, and parts of this page are written
> from Atlassian's documentation and published API descriptions. A login against
> a real app has settled much of it; [what is not verified](#what-is-not-verified)
> lists the rest.

## 1. Register the app

1. Open the [developer console](https://developer.atlassian.com/console/myapps/)
   and choose **Create**, then **OAuth 2.0 integration**. Name it, for example,
   `jiraiya`.
2. Open **Authorization**, choose **OAuth 2.0 (3LO)** and **Configure**, and set
   the **Callback URL** to
   `http://localhost:8976/callback`. It must match exactly, port included; to
   use another port, register that one and pass it with `--port` or
   `JIRAIYA_OAUTH_REDIRECT_PORT`.
3. Open **Permissions** and add the **Jira API** and the **Confluence API** to the
   app, then **Configure** each and add the scopes in [Scopes](#scopes). For Jira
   platform and Confluence REST v1 these are the *classic* scopes; for Jira
   Software and Confluence REST v2 they are *granular* scopes, which the console
   lists under a separate tab. Add only the products you use; `login --scope`
   asks for fewer.
4. Open **Settings** and copy the **Client ID** and the **Secret**.

Anyone who has the client secret can act as the app, so keep it like a password.
It never appears in the output of a jiraiya command.

## 2. Tell jiraiya about the app

| Variable                      | Meaning                                                              |
|-------------------------------|----------------------------------------------------------------------|
| `JIRAIYA_OAUTH_CLIENT_ID`     | The app's client ID (not a secret)                                   |
| `JIRAIYA_OAUTH_CLIENT_SECRET` | The app's client secret; also `_FILE`, `_COMMAND` and `_ENV` forms   |
| `JIRAIYA_OAUTH_REDIRECT_PORT` | The loopback port of the callback URL; default `8976`                |

Without `--profile`, jiraiya reads them from the process environment or from the
`env` map of `settings.json`. Under `--profile`, the client ID and secret are read
only from that profile's own `env` map, never from the process environment, as the
credentials are. Keep them in the map:

```json
{ "env": { "JIRAIYA_OAUTH_CLIENT_ID": "...", "JIRAIYA_OAUTH_CLIENT_SECRET_COMMAND": "op read op://Private/jiraiya/secret" } }
```

The client secret is read like every other secret, so a password manager can
supply it (see [secret commands](secret-commands.md)).

The app is your own configuration. `login` never writes the client ID or secret
and `logout` never removes them, in any form. A login that used an app taken from
the process environment says so at the end: whatever refreshes the login later
(another `jiraiya` call, and the MCP server too) needs the same variables in its
own environment, or the keys in `settings.json`, to renew the access token.

## 3. Log in

```bash
jiraiya login                         # opens the browser
jiraiya login --no-browser            # prints the URL instead
jiraiya login --site example          # when the account reaches several sites
jiraiya --profile work login          # keep the login in a profile
jiraiya auth status                   # who you are, the site, scopes, expiry
jiraiya logout                        # removes the login and revokes it
```

| Flag           | Meaning                                                                          |
|----------------|----------------------------------------------------------------------------------|
| `--site`       | The site, by URL or name, when the login reaches more than one                   |
| `--scope`      | The scopes to ask for, separated by spaces or commas, replacing the default set  |
| `--port`       | The loopback port; default `JIRAIYA_OAUTH_REDIRECT_PORT`, then `8976`            |
| `--timeout`    | Seconds to wait for the browser; default `300`                                   |
| `--no-browser` | Print the URL rather than opening it (also the default with no display)          |

What happens:

1. jiraiya listens on `127.0.0.1` and `[::1]` at the port (on `127.0.0.1` alone
   where the machine has no IPv6 loopback; a port taken on either is refused),
   and opens `https://auth.atlassian.com/authorize` with the app's client
   ID, the scopes, a random `state`, `audience=api.atlassian.com` and
   `prompt=consent`. The consent page lists the sites to allow.
2. The browser returns to `http://localhost:<port>/callback`. The listener
   accepts the one request that carries the right `state`, answers it with a
   fixed page that shows nothing from the request, and stops. Any other request,
   or one with the wrong `state`, is refused and the wait goes on. A refusal on
   the consent page (`error=access_denied`) ends the login at once. A browser
   sends every cookie it holds for `localhost`, so the listener reads up to
   64 KiB of headers; a larger request gets a page saying to delete those
   cookies and reload.
3. The code is exchanged at `https://auth.atlassian.com/oauth/token` for an
   access token and, because the scopes include `offline_access`, a refresh
   token.
4. The sites the token reaches are listed (`/oauth/token/accessible-resources`),
   a site listed once per product counting once. One site is used without asking.
   With several, `--site` chooses; without it a terminal is asked, and with no
   terminal the login stops and names the sites.
5. The account the login is for is looked up (`/wiki/rest/api/user/current`, or
   Jira's `/rest/api/3/myself` when that fails), with the default scopes
   `read:confluence-user` or `read:jira-user`. This is what lets a Confluence
   comment be [queued offline](user-guide.md#commenting-offline-and-sending-later).
   If neither answers within 30 seconds or at all, `login` says so and carries on.
6. The login is saved: `ATLASSIAN_INSTANCE_URL` (the site), the cloud ID, the
   tokens, when the access token expires, the scopes granted and the account ID. It replaces an
   API token, a PAT or an earlier OAuth login saved in the same map (an earlier
   login is then [revoked](#replacing-a-login)). The app's client ID and secret
   are not written.

It stops before the browser opens if a token of another kind is exported in the
shell (that would outrank the file), if a token is fetched by a `_COMMAND`, if the
app's client ID or secret is missing, if the port is in use, or if `--site` is a
URL that is refused as an instance URL or that an exported
`ATLASSIAN_INSTANCE_URL` contradicts. A `--site` given by name, and the single
site of a login, are only known after the exchange; if one of those checks then
fails, jiraiya revokes the tokens it just received, says so, and saves nothing.
When the revocation is refused it says that too, and names
<https://id.atlassian.com/manage-profile/apps> where the grant can be removed.
Nothing is saved unless the whole login succeeds.

The page the browser lands on is the same whatever happened: it asks you to return
to the terminal, which reports the outcome.

`login` warns when the token was granted fewer scopes than were asked for, naming
them, and when `--scope` leaves out `offline_access` (no refresh token is issued
then, so the login ends with the access token, in about an hour) or names a scope
Atlassian does not publish.

### Where the login lives

The keys are `ATLASSIAN_OAUTH_ACCESS_TOKEN`, `ATLASSIAN_OAUTH_REFRESH_TOKEN`,
`ATLASSIAN_OAUTH_EXPIRES_AT` (Unix seconds), `ATLASSIAN_OAUTH_CLOUD_ID`,
`ATLASSIAN_OAUTH_SCOPES`, `ATLASSIAN_OAUTH_ACCOUNT_ID` and
`ATLASSIAN_OAUTH_ACCOUNT_TOKENS`, beside `ATLASSIAN_INSTANCE_URL`. The file is `0600`. An OAuth
login and an API token or a PAT in the same map conflict, as an API token and a
PAT do. `auth login` replaces an OAuth login, and `login` replaces the others.

`ATLASSIAN_OAUTH_ACCOUNT_TOKENS` is a digest of the access and refresh tokens
the account ID was saved with. The account ID is used only while the tokens in
use are those two, read from `settings.json`: not after they are edited by hand,
supplied by the environment or a `_FILE`, `_COMMAND` or `_ENV` form, or taken
from another profile. A refresh writes the new digest beside the new tokens.
A login, `auth login` and `logout` replace or remove both keys. Neither is read
from the environment or from a repository's settings.

The cloud ID and the site are only meaningful together, so the site is read
from where the cloud ID is: both from the process environment, or both from the
same `env` map. An exported `ATLASSIAN_INSTANCE_URL` or
`ATLASSIAN_OAUTH_CLOUD_ID` that does not match the stored login is refused, not
combined with it, and so is a cloud ID with no site beside it (`auth status`
and `atlassian_auth_status` call that `incomplete`).

`jiraiya logout` revokes the refresh token `settings.json` holds, with the
file locked until the login is removed, so that a refresh at the same time
cannot replace the token in between. It waits at most 30 seconds for the
revocation. When it cannot revoke (the token is kept in a `_FILE`, `_COMMAND`
or `_ENV` form, which logout does not read, the file does not load, or
Atlassian refuses or does not answer) it says so, names
<https://id.atlassian.com/manage-profile/apps>, and still removes the login
from `settings.json`.

A login exported as environment variables works for requests, but a refresh
needs somewhere to write the rotated refresh token, so one that comes from the
environment, or from a `_FILE`, `_COMMAND` or `_ENV` form, is never refreshed:
`auth status` says so, and when the access token expires the error says to set
a new one or to log in.

### Replacing a login

`jiraiya login` or `jiraiya auth login` over a saved OAuth login removes it from
that `env` map and then revokes its refresh token, which ends [that login
only](#revoking-a-login): its access token and refresh token stop working at
once, also in any copy of them, and other logins of the same account and app
keep working. The new credentials are saved first, and the command waits at most
30 seconds for the revocation, with the client ID and secret of the app
configured for that map. It says on standard error that it is revoking, and then
how it went. If you interrupt it in between, the new credentials stay saved, but
the old login may still work: end it as described below.

When the replaced login cannot be revoked, the new credentials are saved all the
same, and the command says why:

- there is no plain refresh token in `settings.json` to read: the login never had
  one (it was made without `offline_access`), or it is kept in a `_FILE`,
  `_COMMAND` or `_ENV` form, which login does not read;
- the app's client ID or secret is not set, or the secret cannot be read;
- Atlassian refuses the revocation or does not answer.

The tokens of that login, or a copy of them (in an old backup of
`settings.json`, say), may then still work, and each use of a refresh token
renews it: the 3LO guide gives 90 days without use as its expiry. jiraiya cannot
tell whether you have removed the app's access since, so the note also appears
when what is replaced is already dead; there is nothing to do then.

To end it, remove the app's access at
<https://id.atlassian.com/manage-profile/apps>, signed in to the account of the
login that was replaced. Atlassian keeps [one grant per app and
account](#revoking-a-login), and the app stops working wherever that account used
it: in other profiles and on other machines, and for the login just made if it is
of the same account and app. Run `jiraiya login` again then.

### Revoking a login

What Atlassian published, as read on 2026-12-05:

- The [3LO guide](https://developer.atlassian.com/cloud/jira/platform/oauth-2-3lo-apps/)
  describes no way for an app to revoke a token or a grant, only the user doing
  it: "The user revokes the grant. The app cannot work anywhere after a user has
  revoked their consent to the app." It also says "Only one grant exists per app
  for a given Atlassian account", and that further sites are added to that grant.
- The authorization server's [discovery
  document](https://auth.atlassian.com/.well-known/openid-configuration) does
  name `https://auth.atlassian.com/oauth/revoke` as its `revocation_endpoint`.
- On the developer community, the answer in October 2023 to whether an app can
  revoke a user's access was ["Atlassian has not implemented that capability for
  apps"](https://community.developer.atlassian.com/t/revoke-access-refresh-token-from-3lo-app-on-behalf-of-user/73838).

Verified against a real app (2026-12-06): `POST https://auth.atlassian.com/oauth/revoke`
accepts the refresh token with `HTTP 200`, immediately invalidates that login's
access token (Jira answers `401`, Confluence `404`) and refresh token
(refreshing it fails with `HTTP 403: unauthorized_client: refresh_token is
invalid`), and leaves another login of the same account and app working (both
its access token and a later refresh succeed). So `jiraiya logout`, a login that
[replaces another](#replacing-a-login), and a login that [could not be
saved](#3-log-in) and revokes its new tokens, end only that login, not other
profiles or machines.

## How requests are sent

- An OAuth token is not accepted at the site's own address. Requests are sent to
  `https://api.atlassian.com/ex/jira/{cloud ID}/rest/...` and
  `https://api.atlassian.com/ex/confluence/{cloud ID}/wiki/...` (the `/wiki`
  stays). Jira Forms is at `/ex/jira/{cloud ID}/forms/...`. The mapping is one
  table in `src/atlassian/oauth/gateway.rs`; the rest of jiraiya still builds
  its URLs from the site.
- The token goes to `api.atlassian.com`, and to `auth.atlassian.com` for the
  token endpoint, and nowhere else. A request for another host is refused. A
  redirect is followed by jiraiya itself, only for a `GET` and at most five
  times; the `Authorization` header goes along only while the target is the
  gateway or this login's own site, and a host that was left never gets it back.
  This is what lets a Jira attachment download follow Atlassian's redirect to its
  media host without the token.
- The access token lasts about an hour. It is refreshed a minute before it
  expires, and once more if Atlassian answers `401`, and the request is sent
  again (unless it changes the site and its MCP call has been
  [cancelled](mcp.md#cancellation)). Refresh tokens rotate: every refresh returns a new one and spends the
  old one. jiraiya takes the settings file's lock, reads the file again (another
  process may have refreshed), writes the new tokens **before** it uses the new
  access token, and only then continues, so two jiraiya processes (a CLI call
  beside the MCP server, say) never spend one refresh token twice. If the new
  tokens cannot be written, they are not used and the command that asked fails,
  saying to log in again, even while the old access token still works; that
  process does not send the spent refresh token again (a process started later
  cannot know it is spent). Tokens are adopted or refreshed only while the cloud
  ID and site in the file are those the client was made with: after a
  `jiraiya login` for another site, a client still running says the login
  changed. A refresh token that has expired (Atlassian's documentation gives 90 days of
  disuse) or been revoked is answered `invalid_grant` or `403`
  `unauthorized_client: refresh_token is invalid`, both of which jiraiya reports
  as an unaccepted refresh token: log in again.
- A login is for one site. `--instance` and the MCP `instance` parameter must name
  that site; unlike an API token it does not reach the other sites of an account.
  Log in to another site in another profile.
- The MCP server needs no change: it reads the same login, refreshes it in
  mid-session and writes it back, and `atlassian_auth_status` reports it (`has_oauth`,
  `auth_mode: oauth` and an `oauth` block with the cloud ID, scopes, expiry and
  whether it can be refreshed; never a token). `--profile`, `--instance` and a
  read-only server behave as with an API token.

### What OAuth cannot do

- **`/wiki/download/...` links.** The site serves them itself and does not take
  an OAuth token, so a request for one fails with a message that says so. Against
  a real site, Confluence gave attachments a REST download link instead, and
  `confluence attachment download` and `confluence download --include-attachments`
  worked. If one fails with that message, use an API token for it.
- **Server and Data Center.** OAuth 2.0 (3LO) is Cloud only.
- **Development information** (`jira dev`, the `jira_dev` tool). It is not
  supported with an OAuth login: it uses internal endpoints
  (`/rest/dev-status/...`) that Atlassian does not publish, and a token holding
  `read:jira-work` was refused there with `401 ... scope does not match`. No
  scope is known to open them. Use an API token for it, in a profile of its own
  to keep the OAuth login.

## Scopes

`jiraiya login` asks for the union of the scopes the Jira and Confluence
operations jiraiya makes need, but for [sixteen it leaves
out](#scopes-the-default-set-leaves-out), plus `offline_access`, 42 in all. One
table, `src/atlassian/oauth/scopes.tsv`, lists each operation by API, method and
path with the scopes Atlassian's OpenAPI description of that API gives it. The default set,
the list below and the hint printed on a refusal all come from it, and a test
checks that every scope in it is a scope Atlassian publishes
(`scope_catalogue.tsv`), so a typo cannot ship. In test builds, a request for a
Cloud operation with no row fails the test that sends it; only the read of a
slide has none, as Atlassian publishes no scope for slides.

`--scope` replaces the default set. Everything outside it is refused by Atlassian
with `401`, which jiraiya turns into an error naming the scopes *that
operation* needs and saying to add them to the app under **Permissions** in the
developer console **and** to run `jiraiya login` again, because a token keeps
the scopes it was issued with. When the token already has every scope listed for
the operation, the error says so instead: adding scopes is unlikely to help.

The names below are the ones in Atlassian's descriptions. Names that look
plausible but do not exist (`manage:jira-software`, `read:confluence-content`,
`read:confluence-space`) are not used, and `login --scope` warns of them.

### Jira platform REST v3: classic scopes

`read:jira-work`, `write:jira-work`, `read:jira-user`, `manage:jira-project`,
`manage:jira-configuration`.

### Jira Software (agile REST): granular scopes

`read:board-scope:jira-software`, `write:board-scope:jira-software`,
`read:board-scope.admin:jira-software`, `read:sprint:jira-software`,
`write:sprint:jira-software`, `delete:sprint:jira-software`,
`read:epic:jira-software`, `write:issue:jira-software`, and, from the Jira
platform's granular set that the agile API also lists, `read:project:jira`,
`read:issue-details:jira`, `read:jql:jira`.

### Confluence REST v1: classic scopes

`search:confluence`, `read:confluence-content.all`,
`read:confluence-content.summary`, `write:confluence-content`,
`write:confluence-file`, `read:confluence-user`, `read:confluence-groups`,
`read:confluence-space.summary`, `read:content-details:confluence`. Not asked
for by default: `manage:confluence-configuration`,
`readonly:content.attachment:confluence`, `write:confluence-space`.

### Confluence REST v2: granular scopes

`read:page:confluence`, `write:page:confluence`, `delete:page:confluence`,
`read:comment:confluence`, `write:comment:confluence`,
`delete:comment:confluence`, `read:folder:confluence`, `write:folder:confluence`,
`delete:folder:confluence`, `read:space:confluence`,
`read:attachment:confluence`, `delete:attachment:confluence`,
`read:hierarchical-content:confluence`, `read:content.metadata:confluence`,
`read:task:confluence`, `write:task:confluence`. Not asked for by default:
`read:whiteboard:confluence`, `read:database:confluence`,
`read:embed:confluence`, `write:whiteboard:confluence`,
`write:database:confluence`, `write:embed:confluence`,
`delete:whiteboard:confluence`, `delete:database:confluence`,
`delete:embed:confluence`, `write:space:confluence`,
`read:watcher:confluence`, `read:user:confluence`
(the last two for a REST v1 operation).

### Jira Service Management: internal comments

`jira comment add --internal` (MCP `jira_comment` with `internal: true`) posts
through the Service Management API, `POST
/rest/servicedeskapi/request/{issueIdOrKey}/comment`, which needs the classic
scope `write:servicedesk-request`. `jiraiya login` does **not** ask for it, so
an app registered as above logs in as before. To use the option with OAuth:

1. In the developer console, add the **Jira Service Management API** to the app
   under **Permissions** and configure it with `write:servicedesk-request`.
2. Log in again, naming it with every other scope you want (`--scope` replaces
   the default set; `jiraiya auth status` shows the current ones):

```bash
jiraiya login --scope "<the scopes auth status shows> write:servicedesk-request"
```

Without the scope the internal comment is refused with an error naming it, and
nothing is posted in its place. An API token needs none of this.

The option was tried with a login that had both `read:servicedesk-request` and
`write:servicedesk-request`. Atlassian's description asks only for the `write`
scope for this operation, but a login without the `read` one has not been tried.

### Admin-level scopes

A few operations are listed under an administrator-level scope even though they
only read, because that is the scope Atlassian's description gives them. The
default set includes these:

- `manage:jira-configuration`: creating, deleting and restoring projects (`jira
  project create|delete|restore`), `GET /rest/api/3/priority/search` (`jira
  priority list`), `GET /rest/api/3/field/{fieldId}/context` with its
  `/option` listing (`jira field options`), `GET /rest/api/3/group/member`
  (`jira group members`), `GET /rest/api/3/role` (`jira project roles
  --global`), `GET /rest/api/3/workflows/search` with
  `POST /rest/api/3/workflows` and `GET /rest/api/3/workflows/capabilities`
  (`jira workflow list`, `show`, `export` and `capabilities`), and the
  workflow, issue type, issue type screen and field scheme reads (`jira project
  schemes`, `jira project create --shared-with` and `jira workflow-scheme
  list|show`); the workflow writes (`jira workflow copy`, `create`, `update`,
  `validate` and `delete`, with `GET /rest/api/3/statuses` and the workflow
  usage reads); the workflow scheme writes (`jira workflow-scheme create`,
  `update`, `delete` and `assign`, with the scheme's project usage read);
  creating and changing screen schemes (`jira screen-scheme create|update`),
  reading, changing and assigning issue type screen schemes (`jira
  issue-type-screen-scheme`), and finding what a screen or screen scheme change
  reaches;
  and writing custom fields and field schemes: creating, changing, trashing
  and restoring fields, their contexts and options, associating them with
  projects (`jira field create|update|trash|restore|context|option|associate`),
  and reading, cloning, assigning and changing field schemes (`jira field
  scheme`). A token with it can change the fields of every project on the site,
  including which are required or shown;
- `manage:jira-project`: `GET /rest/api/3/screens`,
  `GET /rest/api/3/screens/{screenId}/tabs` and
  `GET /rest/api/3/screens/{screenId}/tabs/{tabId}/fields` (`jira screen list`
  and `jira screen show`), `GET /rest/api/3/screenscheme` (`jira project
  schemes` and `jira screen-scheme list`), creating, changing and deleting
  screens, their tabs and fields (`jira screen
  create|update|delete|tab|field`), deleting screen schemes (`jira
  screen-scheme delete`), plus creating, changing, merging and
  deleting project components and versions, and setting or deleting project
  entity properties (`jira property set|delete --project`) and updating a
  project (`jira project update`). A token with it
  can also change projects beyond them.

So the token the default login asks for can do more than a read-only use needs.
To narrow it, name the scopes you want with `--scope` (it replaces the default
set; keep `offline_access`), and leave those out; the commands that need them are
then refused with an error naming the scope. The set was not tiered: asking for
the least is your choice.

```bash
jiraiya login --scope "read:jira-work write:jira-work read:jira-user offline_access"
```

### Scopes the default set leaves out

An app needs under **Permissions** every scope a login asks for, so these sixteen
are asked for only when `--scope` names them, and an app set up with the default
set need not have them:

- `manage:confluence-configuration`, a global-settings administrator scope, used
  only by `GET /wiki/rest/api/settings/systemInfo`. jiraiya reads the site's time
  zone there to check that a blog post's title is free on the day it is created
  or published. Without the scope the command goes on without the check, which
  `blog publish` and a `--dry-run` say and a plain `blog create` does not;
  Confluence itself refuses a new post whose title is taken. Renaming or
  restoring a blog post does not need it.
- `read:whiteboard:confluence`, `read:database:confluence` and
  `read:embed:confluence`, used to read one whiteboard, database or Smart Link
  (embed) by its ID (`confluence whiteboard|database|smart-link get` and
  `delete`; MCP: `confluence_{whiteboard,database,smart_link}_{get,delete}`),
  and by `confluence move` (MCP: `confluence_move`) to read the space of a
  whiteboard, database or Smart Link that moves, or is moved under (`confluence
  bulk move`, MCP `confluence_bulk_move`, reads that of such a target).
  Without them `confluence move` of one, or under one, is refused unless
  `--allow-cross-space` (MCP: `allow_cross_space`) is passed. That moves it
  with no more scopes, but also drops the check that keeps a move within one
  space, and warns that what moved could not be read. A bulk move under such a
  target is refused either way. Without them `confluence download` (MCP:
  `confluence_download`) also cannot take one as its root. Because the v1 content fallback
  (`GET /wiki/rest/api/content/{id}`) answers `410 Gone` under OAuth, jiraiya
  cannot tell from it whether a non-page, non-folder, non-blog-post ID is a
  whiteboard, database, Smart Link or nothing, and names all three scopes
  (`read:whiteboard:confluence`, `read:database:confluence` and
  `read:embed:confluence`). A folder is still found.
  `confluence children` of a whiteboard, database or Smart Link works with the
  default scopes (`read:hierarchical-content:confluence`), and a download of a
  page, folder or space that holds one is not meant to need these scopes. The
  two `read:` scopes of whiteboards
  and databases are also what `confluence access` needs to read theirs, and all
  three are what `confluence permissions` needs to check permitted operations on
  them.
- `write:whiteboard:confluence`, `write:database:confluence` and
  `write:embed:confluence`, used to create whiteboards, databases and Smart
  Links (`confluence whiteboard|database|smart-link create`; MCP:
  `confluence_{whiteboard,database,smart_link}_create`), and (for whiteboards
  and databases) by `confluence access set`, `grant` and `revoke` (MCP:
  `confluence_access_*`). Pages, blog posts and folders need no scope beyond the
  default set.
- `delete:whiteboard:confluence`, `delete:database:confluence` and
  `delete:embed:confluence`, used to move whiteboards, databases and Smart Links
  to the trash (`confluence whiteboard|database|smart-link delete`; MCP:
  `confluence_{whiteboard,database,smart_link}_delete`). Deleting one also reads
  it first with its `read:` scope.
- `readonly:content.attachment:confluence`, the scope Atlassian's description
  gives `GET /wiki/rest/api/content/{id}/child/attachment/{attachmentId}/download`,
  which attachment downloads follow when Confluence gives that link. A login with
  the default set, which lacks it, [downloaded from a real
  site](#what-oauth-cannot-do), so it is not asked for. If a download is refused
  naming it, add it.
- `read:watcher:confluence` and `read:user:confluence`, used only to list the
  watchers of a space, `confluence watcher list --space` (MCP:
  `confluence_watcher_list` with `space`): `GET
  /wiki/rest/api/space/{spaceKey}/watch`, for which Atlassian's reference names
  no classic scope. Listing a page's watchers, `--include-space` too, uses
  `read:confluence-content.summary`, which the default set has. Under a real
  default OAuth login, both page watcher listings succeed, and
  `confluence watcher list --space` is refused with `401` naming
  `read:watcher:confluence` and `read:user:confluence`.
- `write:space:confluence` and `write:confluence-space`, used to create,
  update and delete Confluence spaces (`confluence space create`, `update` and
  `delete`; MCP: `confluence_space_create`, `confluence_space_update` and
  `confluence_space_delete`) and to write or delete Confluence space properties
  (`confluence property set` and `delete` with `--space`; MCP:
  `confluence_property_set` and `confluence_property_delete` with
  `entity_type: space`): `POST /wiki/api/v2/spaces` and space property writes
  (`POST`/`PUT`/`DELETE /wiki/api/v2/spaces/{id}/properties...`) need
  `write:space:confluence`, and `PUT` and `DELETE /wiki/rest/api/space/{spaceKey}`
  need `write:confluence-space`. Reading spaces, their pages and their
  properties needs only `read:space:confluence` and `read:page:confluence`,
  which the default set has.
- `write:servicedesk-request`, used only by `jira comment add --internal`. It
  also needs the Jira Service Management API added to the app: see [Jira Service
  Management: internal comments](#jira-service-management-internal-comments).

To have any of them, add it to the app under **Permissions** and name it with
`--scope`, along with every other scope you want. `jiraiya auth status` shows
the current ones after `Scopes:`:

```bash
jiraiya login --scope "<the scopes auth status shows> read:whiteboard:confluence read:database:confluence read:embed:confluence"
```

### Where the table comes from

The scopes were read on 2026-12-03, and those of rows added since on 2026-12-05
(the `descendants` listing of a page on 2026-12-14),
from the `security` entry of each operation in Atlassian's published
descriptions:

| API                     | Description                                                               |
|-------------------------|---------------------------------------------------------------------------|
| Jira platform v3        | `https://dac-static.atlassian.com/cloud/jira/platform/swagger-v3.v3.json` |
| Jira Software           | `https://dac-static.atlassian.com/cloud/jira/software/swagger.v3.json`    |
| Confluence v1           | `https://dac-static.atlassian.com/cloud/confluence/swagger.v3.json`       |
| Confluence v2           | `https://dac-static.atlassian.com/cloud/confluence/openapi-v2.v3.json`    |
| Jira Service Management | `https://developer.atlassian.com/cloud/jira/service-desk/swagger.v3.json` |
| Jira Forms              | `https://dac-static.atlassian.com/cloud/forms/swagger.v3.json`            |

The Jira Service Management and Jira Forms descriptions were read on
2026-12-13.

Some rows are assumptions, marked as such in the table's last column: the
published Confluence v1 description is a trimmed subset that leaves out the
content reads and writes (`GET`, `PUT` and `DELETE /wiki/rest/api/content/{id}` and
the comment listing), which are given the content scopes of the operations next to
them, and the `dev-status` endpoints of Jira are not described at all (listed
with `read:jira-work`, though [they refuse an OAuth
token](#what-oauth-cannot-do)). Nor are the endpoints of slides: their
`ancestors` and `direct-children` listings are given the scopes of the same
listings of other containers, and the read of a slide has no row; under a real
default OAuth login, both `GET /wiki/api/v2/slides/{id}` and
`GET /wiki/api/v2/slides/{id}/direct-children` are refused with `401`. The two
rows of page analytics (`confluence views` and `stale`) have the classic scope
the REST reference page of each operation recommends, read on 2026-12-05, and
`confluence views` succeeds under a real default OAuth login. The same holds of
the two watcher listings of a page (`confluence watcher list`, with and without
`--include-space`), and the listing of a space's watchers has the granular
scopes its reference page gives, which names no classic one (refused with `401`
under the default login). When jiraiya still calls the content endpoints, and
why, is in [Endpoints Atlassian does not
publish](user-guide.md#endpoints-atlassian-does-not-publish). Nothing compares the
table with the published descriptions automatically.

## What is not verified

The tests run against mock servers. By hand, against a real app and a test site,
these worked:

- Classic and granular scopes together in one app and one authorization request,
  and the default set of 42 scopes in one authorization URL.
- `http://localhost:8976/callback` as the callback URL, including when the
  browser delivers the redirect over the IPv6 loopback `[::1]`.
- The Confluence gateway keeping `/wiki` in `/ex/confluence/{cloud ID}/wiki/...`,
  following `_links.next` across multiple pages in both Confluence v1 search and
  Confluence REST v2 listings (`confluence space pages --limit 0` over three
  pages, and `confluence space list --limit 1` with `--cursor`).
- Refreshing an expired access token (rotating the refresh token and keeping
  `settings.json` at `0600`).
- Reads of Jira, Jira Software and Confluence (including `confluence views`,
  `confluence watcher list` with and without `--include-space`, and
  `confluence children` of whiteboards, databases and Smart Links), and a sample
  of writes (pages, blog posts, comments, labels, attachments, folders,
  transitions, watchers, sprints and versions).
- A login narrowed with `--scope` (`read:jira-work offline_access`): in-scope
  commands (`jira project list`, `jira search`) succeed, and out-of-scope
  commands (`auth status`, `jira create`, `jira board list`,
  `confluence space list`) fail with `401` naming the missing scopes.
- **`jiraiya logout` and [revocation](#revoking-a-login)**:
  `POST https://auth.atlassian.com/oauth/revoke` returns `200`, immediately
  invalidates that login's access token (Jira `401`, Confluence `404`) and
  refresh token (`403 unauthorized_client: refresh_token is invalid`), and
  leaves another login of the same account and app working (both access and a
  forced refresh succeed).
- **`jiraiya auth login` over an OAuth login** (2026-12-13): it revokes the
  [replaced login](#replacing-a-login), whose access token Jira then refuses with
  `401` and whose refresh token is no longer accepted, and another saved login of
  the same app keeps working. `jiraiya login` over an OAuth login runs the same
  revocation and has only been tried against mock servers.
- **`jira comment add --internal`** (2026-12-13), with a login that had both
  `read:servicedesk-request` and `write:servicedesk-request`, on a Service
  Management project: Jira reports the comment as internal, and an issue that is
  not a customer request is answered `404`. No login without either scope has
  tried it, and the portal was not checked as a customer.
- **Default OAuth login on whiteboards, databases, Smart Links, slides and v1
  content reads**: `GET /wiki/api/v2/{whiteboards,databases,embeds,slides}/{id}`
  and `GET /wiki/api/v2/slides/{id}/direct-children` return `401` (with scope
  hints for the first three, and handled by `confluence children` for slides);
  `GET /wiki/api/v2/{whiteboards,databases,embeds}/{id}/direct-children` return
  `200`; `GET /wiki/rest/api/content/{id}` returns `410 Gone` (for whiteboards,
  databases, Smart Links and unknown IDs alike), which `confluence download`
  treats as not saying what the ID is and answers by naming
  `read:whiteboard:confluence`, `read:database:confluence` and
  `read:embed:confluence`. `confluence watcher list --space` returns `401`
  naming `read:watcher:confluence` and `read:user:confluence`.

Not settled:

- Whether the published descriptions **match what the live gateway enforces** for
  the operations that were not tried, including the remaining assumed rows
  (`PUT` and `DELETE /wiki/rest/api/content/{id}`, and the opt-in whiteboard,
  database, Smart Link and space write/delete scopes when granted).
- Whether an app that is not shared may be authorized by accounts other than its
  owner (the console's **Distribution** page).
- **PKCE** is not used. Atlassian does not document it for 3LO, and the app is a
  confidential client whose secret protects the code exchange. The `state` is 256
  random bits and is compared in constant time.

## Checking it against a real app

With an app registered as above and a test site:

1. `jiraiya login --no-browser`, open the URL, consent, and confirm the command
   prints the site and the scopes granted without a warning of missing scopes.
2. `jiraiya auth status` and `jiraiya auth status --service confluence` both
   succeed.
3. Try one command per API: `jira read KEY-1`, `jira search 'project = KEY'`,
   `jira board list` and `jira sprint list BOARD` (Jira Software),
   `confluence read ID`, `confluence search`, and `confluence space list` (Confluence v2).
   A `401` naming scopes is a row of the table to correct.
4. Set `ATLASSIAN_OAUTH_EXPIRES_AT` in `settings.json` to a past time and run
   `jira read KEY-1`: it succeeds, `ATLASSIAN_OAUTH_REFRESH_TOKEN` has changed,
   and the file is still `0600`.
5. Download a Jira attachment and a Confluence one; both work.
6. `jiraiya logout`, then confirm a copy of the old login fails (both its access
   token and a refresh) while another login of the same account and app still works.
7. Repeat with `--scope read:jira-work offline_access` and `jira create ...`:
   the error names `write:jira-work` and says to add it and log in again.

## Troubleshooting

| Symptom                                                              | Cause and fix                                                                                                                   |
|----------------------------------------------------------------------|---------------------------------------------------------------------------------------------------------------------------------|
| `JIRAIYA_OAUTH_CLIENT_ID is not set`                                  | Register an app and set both variables ([step 2](#2-tell-jiraiya-about-the-app)).                                                |
| Browser shows `redirect_uri_mismatch` or a similar error             | The callback URL in the console is not exactly `http://localhost:<port>/callback`.                                              |
| `cannot listen on 127.0.0.1:8976` or `[::1]:8976`                     | Something else uses the port. Register another and pass `--port`.                                                               |
| `the login reaches several sites`                                    | Pass `--site <url or name>`.                                                                                                    |
| `the token was not granted ...` at login                              | The app lacks those scopes under **Permissions**; add them and log in again.                                                    |
| `401 ... the token's scopes do not match`                             | Same, for the operation named: add the scopes, then log in again.                                                               |
| `... is a whiteboard, which this OAuth login could not read`          | The [default set leaves the scope out](#scopes-the-default-set-leaves-out): add it, and name it with `--scope`.                 |
| `refused this OAuth login the read of a page` (or `a folder`, `a space`) from `confluence move` | The login was made with an older default scope set, or narrowed with `--scope`: run `jiraiya login` again, after adding the scope to the app if it lacks it. |
| `No read as a page, ... found content` from `confluence move`        | If it is a whiteboard, database or Smart Link, [add its scope](#scopes-the-default-set-leaves-out), or pass `--allow-cross-space` (MCP `allow_cross_space`), which also drops the cross-space check. A slide, or an ID that does not exist, is not helped by a scope. |
| `` `jira dev` ... is not supported with an OAuth login ``              | Use an API token for it ([what OAuth cannot do](#what-oauth-cannot-do)).                                                        |
| Page says `Request too large`                                         | Delete the browser's cookies for `localhost` and reload.                                                                        |
| `the OAuth login in settings.json changed`                            | `jiraiya login` chose another site while this client ran. Run the command again.                                                |
| `the OAuth login records no site`                                     | A cloud ID is set without `ATLASSIAN_INSTANCE_URL` beside it ([where the login lives](#where-the-login-lives)).                 |
| `Atlassian does not accept the refresh token` or `sign in again`      | The refresh token expired, was revoked, or was already used. Run `jiraiya login`.                                                |
| `is set in the process environment, which outranks settings.json`    | Unset the exported variable (or use a profile; exported credentials are ignored there).                                        |
| `an OAuth login ... conflicts with ATLASSIAN_API_TOKEN or ATLASSIAN_PAT` | Both kinds are configured in one place; `jiraiya login` or `jiraiya auth login` replaces the other.                         |
