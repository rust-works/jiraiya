# Signing in with OAuth 2.0 (`jiraiya login`)

`jiraiya login` signs in to Atlassian Cloud in your browser, so no API token has
to be created, pasted or stored. It uses OAuth 2.0 (3LO) with an OAuth app **you
register yourself**: Atlassian's token exchange needs the app's client secret,
so jiraiya ships none. Registering an app costs nothing.

Compared with an API token, a sign-in grants only the scopes you accept, can be
revoked in your Atlassian account, and its access token expires after an hour
(jiraiya refreshes it on its own). It is for Atlassian Cloud only; Server and
Data Center have no sign-in of this kind and keep using personal access tokens.

`jiraiya auth login` (instance URL, email, API token) is unchanged, and API-token
and PAT credentials work as before.

> **Verified against mocks only.** This feature was written without an OAuth app
> to try it on. Everything is tested against mock servers; Atlassian's
> documentation does not say how a few things behave, and the code assumes them.
> [What is not verified](#what-is-not-verified) lists them, with a checklist for
> trying them on a real app.

## 1. Register the app

In the [Atlassian developer console](https://developer.atlassian.com/console/myapps/)
(the labels there change from time to time):

1. Create an app of the **OAuth 2.0 integration** type.
2. Under **Permissions**, add **Jira API** and **Confluence API**, and configure
   the classic scopes below.
3. Under **Authorization**, choose **OAuth 2.0 (3LO)** and set the **callback
   URL** to exactly
   `http://localhost:8976/callback`
   (the port is [yours to change](#the-callback-url)).
4. Under **Settings**, copy the **client ID** and **secret**.

Scopes jiraiya asks for by default:

| Product    | Scopes                                                                                                                                                                                                                                                                                                                                    |
|------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Jira       | `read:jira-work` `write:jira-work` `read:jira-user` `manage:jira-project` `manage:jira-configuration`                                                                                                                                                                                                                                     |
| Confluence | `read:confluence-content.all` `read:confluence-content.summary` `write:confluence-content` `read:confluence-space.summary` `write:confluence-space` `write:confluence-file` `read:confluence-props` `write:confluence-props` `search:confluence` `read:confluence-user` `read:confluence-groups` `readonly:content.attachment:confluence` |
| Both       | `offline_access`, which makes Atlassian issue a refresh token. It is always requested.                                                                                                                                                                                                                                                    |

Add every scope you request to the app: Atlassian refuses a sign-in that asks
for a scope the app lacks, and `jiraiya login` then names the scopes and says to
add them. To ask for fewer, repeat `--scope`, or separate scopes with spaces or
commas; they replace the defaults:

```bash
jiraiya login --scope read:jira-work --scope read:confluence-content.all
```

The Jira Software (agile board and sprint) endpoints are expected to need only
the Jira scopes above; this is not verified.

## 2. Give jiraiya the app

| Variable                      | Meaning                                                                            |
|-------------------------------|------------------------------------------------------------------------------------|
| `JIRAIYA_OAUTH_CLIENT_ID`     | The app's client ID                                                                |
| `JIRAIYA_OAUTH_CLIENT_SECRET` | The app's secret. It also takes `_FILE`, `_COMMAND` and `_ENV`, like the tokens do |
| `JIRAIYA_OAUTH_REDIRECT_PORT` | The loopback port of the callback URL, instead of `--port`; default `8976`         |

Export them, or put them in `settings.json`; the secret should come from a file
or a password manager rather than your shell history (see
[secret commands](secret-commands.md)):

```bash
export JIRAIYA_OAUTH_CLIENT_ID=...
export JIRAIYA_OAUTH_CLIENT_SECRET_COMMAND='op read op://Private/jiraiya-oauth/secret'
jiraiya login
```

Login saves the client ID and the secret, in the form you gave them, next to the
tokens, so the MCP server, which does not inherit your shell, can refresh the
tokens too, and says which keys it saved. A secret you gave as a literal is
saved as a literal, in the owner-only `settings.json`, as an API token would be;
give it as `_COMMAND`, `_FILE` or `_ENV` to keep the value itself out of the
file (the command, path or variable name is saved instead).

## 3. Sign in

```bash
jiraiya login
jiraiya --profile work login          # into a profile that is already in settings.json
jiraiya login --site example          # which site, when the sign-in covers several
```

Login binds `127.0.0.1` on the callback port, prints the sign-in URL, opens it in
your browser, waits for Atlassian to send the browser back, and saves the result.
If the URL cannot be opened (no display, or an SSH session) it is printed for you
to open; on a machine without a browser, open it on one that has, and make that
machine's loopback port reach this one's (`ssh -L 8976:127.0.0.1:8976 host`).

| Flag                  | Effect                                                                                                     |
|-----------------------|------------------------------------------------------------------------------------------------------------|
| `--site <URL\|NAME>`  | The site to save, when the grant covers several. Without it, a prompt on a terminal and an error otherwise |
| `--scope <SCOPE>`     | Replaces the default scopes (repeat it, or separate scopes by spaces or commas)                            |
| `--port <PORT>`       | The callback port; the registered callback URL must name it                                                |
| `--timeout <SECONDS>` | How long to wait for the browser (default 300)                                                             |
| `--no-browser`        | Print the URL and open nothing                                                                             |
| `--pkce`              | Send a PKCE challenge, which Atlassian does not document; off by default                                   |

Login refuses, before opening a browser, when the app is not configured, when
`ATLASSIAN_API_TOKEN`, `ATLASSIAN_PAT` or an OAuth token is set in the process
environment (it would shadow or conflict with what is saved), or when the
profile fetches an OAuth token through a `_COMMAND`. A `--profile` must already
exist in `settings.json`.

It saves, in the `env` map of the active profile (the base map without one):

| Key                                                                                           | Value                                                  |
|-----------------------------------------------------------------------------------------------|--------------------------------------------------------|
| `ATLASSIAN_INSTANCE_URL`                                                                      | the site's URL                                         |
| `ATLASSIAN_OAUTH_CLOUD_ID`                                                                    | the site's cloud ID, which the gateway addresses it by |
| `ATLASSIAN_OAUTH_ACCESS_TOKEN`                                                                | the access token                                       |
| `ATLASSIAN_OAUTH_REFRESH_TOKEN`                                                               | the refresh token                                      |
| `ATLASSIAN_OAUTH_EXPIRES_AT`                                                                  | when the access token expires (Unix seconds)           |
| `ATLASSIAN_OAUTH_SCOPES`                                                                      | the scopes granted                                     |
| `JIRAIYA_OAUTH_CLIENT_ID`, `JIRAIYA_OAUTH_CLIENT_SECRET` (or its `_FILE`, `_COMMAND`, `_ENV`) | the app                                                |

and removes `ATLASSIAN_EMAIL`, `ATLASSIAN_API_TOKEN` and `ATLASSIAN_PAT` from the
same map, since one map holds one kind of credential. The tokens are two of
jiraiya's registered secrets, so they also accept the `_FILE`, `_COMMAND` and
`_ENV` forms, but then they cannot be refreshed (see below).

The tokens work for one site. To use another site, sign in again under another
profile.

### The callback URL

The redirect URI is `http://localhost:<port>/callback` and must match the one
registered in the app exactly, so the port is fixed (default `8976`) rather than
chosen at random: set `--port` or `JIRAIYA_OAUTH_REDIRECT_PORT`, and register
that URL. The listener is IPv4 only (`127.0.0.1`), and a browser that resolves
`localhost` to `::1` first is expected to fall back to it. The listener answers
only that path on `127.0.0.1`, only for the
`Host` `localhost:<port>` or `127.0.0.1:<port>`, ignores requests for anything
else, refuses a redirect whose `state` is not the random one it sent, accepts the
code once, and closes. If you refuse consent, login says so and saves nothing.

## What happens afterwards

Every Jira and Confluence request, from the CLI and from the MCP server, goes to
Atlassian's API gateway, `https://api.atlassian.com/ex/jira/<cloudId>/...` or
`https://api.atlassian.com/ex/confluence/<cloudId>/...`, with the access token.
The token is sent only there and to Atlassian's authorization server, never to
the site's own address. A request that the gateway cannot serve is refused with a
message saying so rather than sent to the site. That includes, for now,
downloading Confluence attachments from `/wiki/download/...` paths (use an API
token for them), and any URL that is not on your site.

The access token is refreshed when it is about to expire, and once more if a
request is answered with 401. Atlassian **rotates** refresh tokens: using one
disables it and the answer carries the next. So a refresh:

1. takes a lock on `settings.json.lock`, so that two processes (a command and the
   MCP server) do not both spend the same token;
2. re-reads the tokens from `settings.json`: if another process already rotated
   them, those are used;
3. saves the new tokens, **then** uses them. If they cannot be saved, nothing is
   used, and the error says so.

If the refresh token is no longer usable (it was revoked, or unused for the
inactivity period, 90 days by default), the error says to run `jiraiya login`
again.

Tokens that come from the process environment, or from a `_FILE`, `_COMMAND` or
`_ENV` source, cannot be rewritten.
They are used until they expire; a refresh then fails with an error that names
what is read-only, never a silent fallback to something else. Supply a fresh
token, or run `jiraiya login` to store credentials jiraiya can refresh.

## Status and logout

```bash
jiraiya auth status        # mode, scopes, expiry, whether it can refresh, then who you are
jiraiya logout             # or: jiraiya auth logout
```

`auth status` (and the MCP tool `atlassian_auth_status`, which does not call
Atlassian) shows the mode, the scopes, when the access token expires and, if the
tokens cannot be refreshed, why. It never shows a token.

`logout` removes the tokens, the site, the cloud ID, the scopes and the expiry
from the active profile's map, then asks Atlassian to revoke the refresh token.
The app's client ID and secret stay for the next login. Atlassian's
documentation lists no revocation endpoint, so the request may be refused; then
`logout` says so, and you can remove the app's access under the connected apps of
your Atlassian account. `auth logout` removes API-token and PAT credentials as it
always has, and OAuth ones too.

## Security

- A token is never printed, logged or put in an error, in `--help`, in
  `auth status`, or in the request log. Requests to the authorization server are
  logged without headers or bodies, whatever the log is set to capture.
- The gateway is the only place a token is sent to, besides Atlassian's
  authorization server. A redirect from the gateway to another host (the
  media service an attachment download goes through) is followed without the
  token.
- `state` is 32 random bytes; the authorization code is single use.
- The tokens sit in `~/.jiraiya/settings.json`, which is owner-only (`0600`).
  Anyone who can read it can act as you until the access token expires, or the
  refresh token is revoked or unused; revoke the app in your Atlassian account if
  it leaks.

## What is not verified

Atlassian's documentation does not state the following, and no OAuth app was
available to check. The code depends on them; the first two are the likeliest to
need a change.

| Assumption                                                                                                                                                                                                                                        | Where it lives                                         | If it is wrong                                                                            |
|---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|--------------------------------------------------------|-------------------------------------------------------------------------------------------|
| Confluence under the gateway keeps its `/wiki` prefix: `/ex/confluence/<cloudId>/wiki/rest/api/...` and `/wiki/api/v2/...`. Atlassian's one example omits it (`/rest/api/space`). Community reports show the prefixed form working for v1 and v2. | the table `ROUTES` in `src/atlassian/oauth/gateway.rs` | Confluence calls fail with 404; edit the table                                            |
| `http://localhost:<port>/callback` is accepted as a registered redirect URI.                                                                                                                                                                      | `src/atlassian/oauth/listener.rs`                      | Login ends at an Atlassian error page; a different callback host would need a code change |
| Jira REST v3 and agile (`/rest/agile/1.0/...`) work under `/ex/jira/<cloudId>` as v2 does.                                                                                                                                                        | `ROUTES`                                               | Those commands fail with 404                                                              |
| Which classic scope the agile endpoints need (assumed `read:jira-work` and `write:jira-work`).                                                                                                                                                    | scope lists in `src/atlassian/oauth.rs`                | A 401 or 403 from board and sprint commands; add the scope                                |
| PKCE is ignored by the authorization server, or supported.                                                                                                                                                                                        | `--pkce` (off by default)                              | Nothing depends on it                                                                     |
| `https://auth.atlassian.com/oauth/revoke` revokes a token.                                                                                                                                                                                        | `AuthServer::revoke`                                   | `logout` warns and the grant stays until removed by hand                                  |
| Attachment and media URLs behave with a bearer token.                                                                                                                                                                                             | `ROUTES`                                               | `/wiki/download/...` is refused for now; REST attachment URLs go through the gateway      |

### Checklist for a real app

With an app registered as above, and a site you may change:

1. `jiraiya login`: the browser reaches Atlassian, consent returns to the
   terminal, `jiraiya auth status` prints your name for both `--service jira`
   and `--service confluence`.
2. `jiraiya jira read PROJ-1`, `jiraiya jira board list`, a sprint listing,
   `jiraiya confluence read 123456`, `jiraiya confluence search "text"` and one
   Confluence v2 command (a comment or a folder listing): none fails with 404 or
   a scope error.
3. Set `ATLASSIAN_OAUTH_EXPIRES_AT` in `settings.json` to `1` and run any
   command: the token is refreshed and `settings.json` holds a new refresh
   token. Run `jiraiya auth status` from two terminals at once after doing it
   again: both succeed.
4. `jiraiya jira attachment download` for an issue with an attachment, and
   `jiraiya confluence download` of a page with one: record whether the REST
   attachment URLs work.
5. `jiraiya logout`: note whether Atlassian accepted the revocation, and whether
   the app is still listed among your connected apps.
6. `jiraiya login --pkce`: note whether it still signs in.
