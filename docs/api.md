# HTTP and realtime API

All endpoints live under `/api`. Requests and responses are JSON unless noted.

- Success: HTTP 2xx with `{ "data": <payload> }`.
- Failure: HTTP 4xx/5xx with `{ "error": { "code": "<snake_case>", "message": "<human readable>" } }`.
- Authentication: an HttpOnly `session` cookie (`SameSite=Lax`, `Secure` when `APP_URL` is https), or, when single
  sign-on is configured, an `Authorization: Bearer <api-key>` header introspected against the identity provider. The
  cookie holds a random token; the database stores only its SHA-256 hash. Sessions last 30 days and slide on use.
  API keys are scoped: `read` covers `GET`/`HEAD` and read-only queries (`POST /bases/resolve-pages`,
  `POST /bases/:id/rows/query`, `POST /synced-blocks/lookup`), and `write` covers mutating `POST` routes; a missing
  scope fails with `403 forbidden`. Session-management endpoints (`/auth/logout`, `/auth/change-password`,
  `/auth/sessions`, `/auth/sessions/revoke`) and `/ws` require a session cookie.
- Every endpoint requires authentication unless marked **public**.
- IDs are UUIDs. Pages also have a `slugId` (10 base-62 chars); endpoints taking `:page` accept either.
- Timestamps are ISO strings.

## Roles and permissions

Workspace roles: `owner`, `admin`, `member`. Owners and admins manage settings, members, groups and all
spaces. An admin can never change, deactivate or delete an owner. Users cannot deactivate or delete themselves.

Space roles: `admin`, `writer`, `reader`, granted to users directly or through groups. A user's role in a space
is the highest of their direct and group grants. Workspace owners/admins can see every space in admin views but
need membership to read pages.

| action | space role needed |
|---|---|
| read pages, comments, versions; export a page | reader |
| create, edit, move, duplicate, trash, restore pages; upload files; share pages; comment | writer |
| permanently delete pages; edit space settings and members; delete or export the space | admin |
| edit or delete a comment | its author (space admins may also delete) |

## Setup and auth

| method | path | body / query | returns |
|---|---|---|---|
| GET | `/setup` **public** | | `{ needsSetup }` |
| POST | `/setup` **public** | `{ workspaceName, name, email, password }` | `{ user }`; creates the owner, the workspace, the default group `Everyone`, and a `General` space with the owner as admin; signs in. Fails with 403 once a user exists. |
| POST | `/auth/login` **public** | `{ email, password }` | `{ user }`. Rate limited (10/min per IP). Deactivated users get the same error as a wrong password, and so do accounts linked to the identity provider while single sign-on is on. |
| POST | `/auth/logout` | | `{}`; for a session started through single sign-on, `{ logoutUrl }`: the browser goes there to end the identity provider's session too. |
| POST | `/auth/forgot-password` **public** | `{ email }` | `{}` always; emails a 30-minute reset link `/reset-password?token=…` if the user exists, is active and, while single sign-on is on, isn't linked to the identity provider. |
| POST | `/auth/reset-password` **public** | `{ token, password }` | `{ user }`; revokes all sessions, signs in. Fails with 400 when the link is invalid or expired, its user is deactivated, or, while single sign-on is on, its user is linked to the identity provider. |
| POST | `/auth/change-password` | `{ currentPassword, newPassword }` | `{}`; revokes other sessions, emails a notice. |
| GET | `/auth/sessions` | | `[{ id, userAgent, ip, createdAt, lastSeenAt, current, connector, connectorAccess }]`; `connector` is the name an MCP client registered with on the access a person gave it (see "MCP connector"), otherwise `null`; `connectorAccess` is what they let it do, `read` or `write` (read and edit), otherwise `null`. Revoking one disconnects that client. |
| POST | `/auth/sessions/revoke` | `{ id }` | `{}` |
| GET | `/auth/config` **public** | | `{ sso: { enabled, localLogin } }`; without single sign-on `{ enabled: false, localLogin: true }`. |

Passwords: 8–70 characters. Names: 1–50 characters.

### Single sign-on

Only when `AUTH_ISSUER` is set (README, "Single sign-on (optional)"); otherwise these answer 404 like unknown endpoints.

| method | path | body / query | returns |
|---|---|---|---|
| GET | `/auth/login` **public** | `?returnTo=<local path>` | `302` to the identity provider, with a 5-minute `__Host-login` cookie. Rate limited (60/min per IP). |
| GET | `/auth/callback` **public** | the provider's `code` and `state` | For a sign-in started from the MCP consent page, see "MCP connector". Otherwise `302` to `returnTo`, signed in. On failure `302` to `/login?sso_error=<reason>`: `login_failed`, `access_denied`, `unavailable`, `no_email`, `account_exists` (the email belongs to an account linked to someone else), `deactivated` (the account is deactivated here), `rate_limited`. Rate limited (60/min per IP). |
| POST | `/auth/events` **public** | a signed event (`application/secevent+jwt`, read whatever the content type) | `202 {}`; `400` when it doesn't verify; `503` when the provider's keys can't be fetched, so it is sent again. No origin check. |

With single sign-on on and `AUTH_LOCAL_LOGIN` off, `POST /setup`, `/auth/login`, `/auth/forgot-password`,
`/auth/reset-password` and `/auth/change-password` fail with 403 `local_login_disabled`, and so do invitations
(below). With `AUTH_LOCAL_LOGIN` on, an account linked to the provider still signs in only through it: `/auth/login`
answers it as an unknown address (401 `invalid_credentials`), `/auth/forgot-password` sends it nothing, and
`/auth/reset-password` refuses its links. The first person to sign in through the provider sets up an empty
workspace as `POST /setup` would, with the provider's role.

## Current user

| method | path | body | returns |
|---|---|---|---|
| GET | `/me` | | `{ user, workspace }`. With single sign-on on, `user.ssoManaged` says whether this person is linked to the identity provider (which then sets their name and role, and is their only way to sign in), and `user.ssoManagedEmail` whether it manages their email too (it verified it at their last sign-in), and `user.hasPassword` whether they have a password here (people single sign-on created have none). `/me/update` and the avatar routes answer `user` the same way. |
| POST | `/me/update` | `{ name?, email?, currentPassword?, locale?, timezone?, preferences? }` | `{ user }`. Changing email requires `currentPassword`, except, with single sign-on on, for a linked person with no password (`hasPassword: false`). With single sign-on on, changing a linked person's name, or an email the provider manages (`ssoManagedEmail`), fails with 403 `sso_managed`. `preferences` merges keys: `fullPageWidth`, `pageEditMode` (`read`/`edit`), `editorToolbar`, `theme`, and notification switches `notifyPageUpdates`, `notifyPageMentions`, `notifyCommentMentions`, `notifyComments`. |
| POST | `/me/avatar` | multipart `file` (png/jpeg/webp/gif ≤ 10 MB) | `{ user }` |
| POST | `/me/avatar/remove` | | `{ user }` |

`user` shape: `{ id, email, name, avatarUrl, role, locale, timezone, preferences, createdAt, lastLoginAt }`.

## Workspace

| method | path | body | returns |
|---|---|---|---|
| GET | `/workspace/public` **public** | | `{ name, logoUrl }` |
| POST | `/workspace/update` (admin) | `{ name?, description?, emailDomains?, settings? }` | `{ workspace }`. `settings` keys: `sharingDisabled`, `trashRetentionDays` (≥ 1, default 30), `defaultPageEditMode`. |
| POST | `/workspace/logo` (admin) | multipart `file` | `{ workspace }` |
| POST | `/workspace/logo/remove` (admin) | | `{ workspace }` |

`workspace` shape: `{ name, description, logoUrl, emailDomains, settings, defaultSpaceId, createdAt }`.

### Members

| method | path | body / query | returns |
|---|---|---|---|
| GET | `/members` | `?query&limit&offset` | `{ items: [user + { deactivatedAt, ssoManaged? }], total }`; `ssoManaged` is present only with single sign-on on. |
| POST | `/members/role` (admin) | `{ userId, role }` | `{ user }`; only an owner can grant or remove `owner`; the last owner cannot be demoted. |
| POST | `/members/deactivate` (admin) | `{ userId }` | `{}`; revokes their sessions. |
| POST | `/members/activate` (admin) | `{ userId }` | `{}` |
| POST | `/members/delete` (admin) | `{ userId }` | `{}` |

With single sign-on on, the identity provider sets the role of members linked to it (`ssoManaged`): `/members/role`
fails with 403 `sso_managed` for them. Their activation stays the workspace's: `/members/deactivate` and
`/members/activate` work for them as for anyone, and a deactivated member's sign-in through the provider is refused
(`sso_error=deactivated`).

### Invitations

| method | path | body | returns |
|---|---|---|---|
| GET | `/invitations` (admin) | | `[{ id, email, role, groupIds, invitedBy, createdAt }]` |
| POST | `/invitations` (admin) | `{ emails[], role, groupIds? }` | `[{ id, email, url }]`; skips existing members; emails each invitee. If `emailDomains` is set, only those domains may be invited. |
| POST | `/invitations/resend` (admin) | `{ id }` | `{ url }`; rotates the token and re-sends. |
| POST | `/invitations/link` (admin) | `{ id }` | `{ url }`; rotates the token without emailing. |
| POST | `/invitations/revoke` (admin) | `{ id }` | `{}` |
| GET | `/invitations/:id` **public** | `?token` | `{ email, workspaceName }` |
| POST | `/invitations/accept` **public** | `{ id, token, name, password }` | `{ user }`; creates the user with the invited role, adds them to `Everyone` and the invited groups, emails the inviter, signs in. |

Invitation URL: `/invites/:id?token=…`. With single sign-on as the only way in, invitations create no accounts:
`POST /invitations`, `/invitations/resend`, `/invitations/link`, `GET /invitations/:id` and `POST /invitations/accept`
fail with 403 `local_login_disabled`, and people appear as members when they first sign in.

### Groups

| method | path | body | returns |
|---|---|---|---|
| GET | `/groups` | | `[{ id, name, description, isDefault, memberCount }]` |
| POST | `/groups` (admin) | `{ name, description? }` | `{ group }` |
| POST | `/groups/:id/update` (admin) | `{ name?, description? }` | `{ group }`; the default group cannot be renamed. |
| POST | `/groups/:id/delete` (admin) | | `{}`; not the default group. |
| GET | `/groups/:id/members` | `?limit&offset` | `{ items: [user], total }` |
| POST | `/groups/:id/members/add` (admin) | `{ userIds[] }` | `{}` |
| POST | `/groups/:id/members/remove` (admin) | `{ userId }` | `{}`; not from the default group. |

Every user belongs to the default group.

## Spaces

| method | path | body / query | returns |
|---|---|---|---|
| GET | `/spaces` | | `[space]` the user is a member of, with `role` |
| GET | `/spaces/all` (workspace admin) | | `[space]` |
| POST | `/spaces` | `{ name, slug, description? }` | `{ space }`; any member may create; creator becomes space admin. Slug: `[a-z0-9-]`, 2–50 chars, unique. |
| GET | `/spaces/:space` | `:space` = id or slug | `{ space }` (members, or workspace admins) |
| POST | `/spaces/:id/update` (space admin) | `{ name?, slug?, description?, settings? }` | `{ space }`; `settings.sharingDisabled` removes existing shares in the space. |
| POST | `/spaces/:id/delete` (space admin) | | `{}`; deletes pages and files. |
| POST | `/spaces/:id/icon` (space admin) | multipart `file` | `{ space }` |
| POST | `/spaces/:id/icon/remove` (space admin) | | `{ space }` |
| GET | `/spaces/:id/members` | | `[{ id, role, user?, group? }]` |
| POST | `/spaces/:id/members/add` (space admin) | `{ role, userIds?, groupIds? }` (≤ 25 each) | `{}` |
| POST | `/spaces/:id/members/role` (space admin) | `{ memberId, role }` | `{}`; the last admin cannot be demoted. |
| POST | `/spaces/:id/members/remove` (space admin) | `{ memberId }` | `{}`; not the last admin. |
| GET | `/spaces/:id/export` (space admin) | `?format=markdown|html&files=1` | zip download |

`space` shape: `{ id, name, slug, description, iconUrl, settings, role, memberCount, createdAt }`.

## Pages

| method | path | body / query | returns |
|---|---|---|---|
| GET | `/spaces/:id/pages` | `?parentId` (omit for root) | `[treeItem]` ordered by position |
| GET | `/pages/:page` | | `{ page, space, breadcrumbs: [treeItem], canEdit }` with `content` and `docVersion` |
| POST | `/pages` (writer) | `{ spaceId, parentId?, title?, icon?, content?, afterId? }` | `{ page }`; placed after `afterId` or last among siblings. |
| POST | `/pages/:id/update` (writer) | `{ title?, icon?, cover? }` | `{ page }` |
| POST | `/pages/:id/content` (writer) | `{ content, append? }` | `{ page }`; replaces the whole document (an import), or with `append: true` adds `content`'s blocks at its end, before the page's footnotes, or in place of a page that holds one empty paragraph; `400` when both the page and `content` have footnotes. Open editors receive it as a step. `400` when it does not fit the document format or is too large, `503` on a copy of the server that does not run realtime. |
| POST | `/pages/:id/move` (writer) | `{ parentId: id|null, afterId: id|null }` | `{ page }`; `afterId: null` = first. Rejects moving under itself or a descendant. |
| POST | `/pages/:id/move-to-space` (writer in both) | `{ spaceId }` | `{ page }`; moves the subtree, becomes a root page at the end. |
| POST | `/pages/:id/duplicate` (writer) | `{ spaceId? }` | `{ page }`; copies the subtree (titles get `Copy of `), copies files, strips comment marks. |
| POST | `/pages/:id/delete` (writer) | | `{}`; moves the page and its descendants to trash, removes their shares. |
| POST | `/pages/:id/restore` (writer) | | `{ page }`; restores the subtree; becomes a root page if its parent is still in trash. |
| POST | `/pages/:id/delete-permanently` (space admin) | | `{}` |
| GET | `/spaces/:id/trash` | | `[treeItem + { deletedAt, deletedBy }]` roots of trashed subtrees |
| GET | `/pages/recent` | `?spaceId&creatorId&limit&offset` | `[treeItem + { updatedAt, space, lastEditor }]` |
| GET | `/pages/:id/versions` | | `[{ id, title, editor, createdAt }]` newest first |
| GET | `/versions/:id` | | `{ id, pageId, title, icon, content, editor, contributors, createdAt }` |
| GET | `/pages/:id/backlinks` | | `[treeItem + { space }]` |
| GET | `/pages/:id/files` | | `[{ id, name, mime, size, url, uploader, createdAt }]` files uploaded to the page, newest first |
| GET | `/pages/:id/export` | `?format=markdown|html&children=1&files=1` | a `.md`/`.html` file, or a zip with children or files |
| GET | `/pages/:id/labels` | | `[{ id, name }]` |
| POST | `/pages/:id/labels` (writer) | `{ names[] }` | `[{ id, name }]`; names are trimmed, lower-cased, spaces become `-`. |
| POST | `/pages/:id/labels/remove` (writer) | `{ labelId }` | `{}` |
| GET | `/labels` | `?query` | `[{ id, name, pageCount }]` |
| GET | `/labels/:id/pages` | | `[treeItem + { space }]` |
| POST | `/synced-blocks/lookup` | `{ refs: [{ pageId, blockId }] }` | `[{ pageId, blockId, content|null }]` (null when missing or not readable) |

`treeItem`: `{ id, slugId, title, icon, parentId, spaceId, position, hasChildren }`.
`page`: treeItem + `{ cover, content, docVersion, creator, lastEditor, contributors, createdAt, updatedAt, deletedAt }`.

Page URL: `/s/:spaceSlug/p/:titleSlug-:slugId`; the slugId is the last `-`-separated segment.

### Favorites and watching

| method | path | body | returns |
|---|---|---|---|
| GET | `/favorites` | | `{ pages: [treeItem + { space }], spaces: [space] }` |
| POST | `/favorites` | `{ pageId } | { spaceId }` | `{}` |
| POST | `/favorites/remove` | `{ pageId } | { spaceId }` | `{}` |
| GET | `/pages/:id/watch` | | `{ watching }` |
| POST | `/pages/:id/watch` | `{ watching }` | `{}` |
| GET | `/spaces/:id/watch` | | `{ watching }` |
| POST | `/spaces/:id/watch` | `{ watching }` | `{}` |

## Comments

| method | path | body | returns |
|---|---|---|---|
| GET | `/pages/:id/comments` | | `[comment]` oldest first |
| POST | `/comments` (writer) | `{ pageId, parentId?, body, quote?, anchored? }` | `{ comment }`; replies are one level deep. The client adds the `comment` mark to the document itself. |
| POST | `/comments/:id/update` (author) | `{ body }` | `{ comment }` |
| POST | `/comments/:id/resolve` (writer) | `{ resolved }` | `{ comment }` (top-level only) |
| POST | `/comments/:id/delete` (author or space admin) | | `{}`; deletes replies too. |

`comment`: `{ id, pageId, parentId, author, body, quote, anchored, createdAt, editedAt, resolvedAt, resolvedBy }`.
`body` is a document in the editor's JSON format.

## Files

| method | path | body | returns |
|---|---|---|---|
| POST | `/files` (writer on the page) | `?pageId&name&replaceId?`; the body is the file's bytes, `Content-Type` its type | `{ id, name, mime, size, url }`; ≤ `FILE_SIZE_LIMIT` (default 50 MB), streamed to storage. `replaceId` replaces a file's content (diagrams). |
| GET | `/files/:id/:name` | | the file, with range support; readers of the page's space (or anyone holding a share key for it via `?share=`). Inline for images, PDF, audio and video; download otherwise. |
| GET | `/images/:name` **public** | | avatars, workspace logo, space icons |

File URLs inside documents are `/api/files/:id/:name`.

## Search

| method | path | query | returns |
|---|---|---|---|
| GET | `/search` | `?q&spaceId&titleOnly&limit&offset` | `[treeItem + { space, highlight, updatedAt }]`; prefix matching on title and text; only spaces the user can read. `highlight` contains `<mark>` around matches; all other text is escaped. |
| GET | `/search/suggest` | `?q&spaceId&users=1&pages=1&limit` | `{ users: [user], pages: [treeItem + { space }] }` for mentions |

## Sharing

| method | path | body | returns |
|---|---|---|---|
| GET | `/pages/:id/share` | | `{ share|null, inheritedFrom|null }` |
| POST | `/pages/:id/share` (writer) | `{ includeChildren?, searchIndexing? }` | `{ share }`; creates or updates. Fails when sharing is disabled for the workspace or space. |
| POST | `/pages/:id/share/delete` (writer) | | `{}` |
| GET | `/spaces/:id/shares` | | `[share + { page: treeItem }]` |
| GET | `/public/shares/:key` **public** | | `{ share, page, tree }`; `tree` is present when `includeChildren` |
| GET | `/public/shares/:key/pages/:page` **public** | | `{ page, breadcrumbs }` when the page is the shared page or (with `includeChildren`) a descendant |
| GET | `/public/shares/:key/search` **public** | `?q` | search limited to the shared pages |

`share`: `{ id, key, pageId, includeChildren, searchIndexing, url, createdAt }`. Public pages have comment marks
removed and file URLs carry `?share=<key>`. Public page URL: `/share/:key/p/:titleSlug-:slugId`.

## Notifications

| method | path | query / body | returns |
|---|---|---|---|
| GET | `/notifications` | `?limit&offset&unread` | `[{ id, kind, actor, page, comment, data, createdAt, readAt }]` |
| GET | `/notifications/unread-count` | | `{ count }` |
| POST | `/notifications/read` | `{ ids[] }` | `{}` |
| POST | `/notifications/read-all` | | `{}` |

Kinds: `comment.created`, `comment.reply`, `comment.mention`, `page.mention`, `page.updated`.
Emails follow the user's notification preferences. Page update notifications go to watchers other than the
editors, at most once per page per user every 7 hours.

## Client errors

| method | path | body | returns |
|---|---|---|---|
| POST | `/client-error` | `{ message, url?, stack? }` | `{}`; logs the report as an error line `client error` with the reporter's `userId`. Rate limited (10/min per IP). |

`message` and `url` are trimmed, at most 1000 characters each; `stack` is kept as sent, at most 4000. The web
app reports each error it did not handle (an uncaught error with an error object, or an unhandled rejection)
once per page load, at most five per page load, with the page's path but not its query string.

Every error log line, these reports included, is pushed to the monitor's event API at `MONITOR_EVENTS_URL` when it
and `MONITOR_EVENTS_TOKEN` are set (`POST`, `Authorization: Bearer <token>`): an `error` event of kind `log.error`
with a fresh id, `threshold` `">0"`, so the monitor alarms on every one, the message as its title and as its
`key`, which the monitor's alarm cooldown groups by, and the line's other fields as its `fields`. A value no field
holds (nested, over 500 characters, past the twentieth) goes in the event's `detail` instead, as a `key: value`
line. Lines are pushed in lists of up to 50, each push with a 5-second timeout; one that can't be delivered or
gets a 5xx is tried once more a second later, with the same ids. That includes the `503` the monitor answers when
the app is over its limits and the push holds an event whose threshold is `">0"`, as every error line's is; its
`Retry-After` is not waited for. A `429`, which the monitor answers only when no event of the push has that
threshold, holds pushing off for its `Retry-After` in seconds, at least 1 and at most 10 minutes, or for a minute
without a number of seconds: meanwhile a line goes to the webhook, as do those the `429` refused. A push that
fails is logged as a warning, `pushing alarms to the monitor failed`, at most once a minute, and its lines go to
the webhook as below; so does a line that finds 1 MiB of alarms still waiting for the monitor.

Without the monitor, or when it can't take a line, the line is posted to `DISCORD_ALARM_WEBHOOK` when it is set:
the message as an embed title (`doc: <message>`, at most 256 characters) and the line's other fields as
`key: value` lines in a code block (at most 4000 characters; adjacent backticks are split by a zero-width space,
so no text closes the block). Each message is posted at most once a minute, and at most ten posts go out a
minute in all. A post the webhook refuses or that can't be delivered is logged as a warning, `sending an alarm
failed`; nothing about an alarm is logged as another error.

## Realtime

One WebSocket per tab at `/api/ws` (session cookie). Messages are JSON objects with a `t` field.

When two copies of the server run side by side, only the one that leads realtime keeps sockets open. Any other
closes them with `1013`, and clients reconnect until they reach the leader. A server shutting down closes its
sockets with `1001`. A socket whose session ends (sign-out, revocation, deactivation) is closed with `4001`, at once
on the leader and within a minute when that happened on another copy.

Client → server:

| t | fields | meaning |
|---|---|---|
| `join` | `pageId, version` | open a page for live editing/viewing |
| `leave` | `pageId` | |
| `steps` | `pageId, version, steps, clientId` | local changes made against `version` |
| `presence` | `pageId, selection: { anchor, head } | null` | caret position |
| `ping` | | keepalive |

Server → client:

| t | fields | meaning |
|---|---|---|
| `joined` | `pageId, version, doc?, readOnly` | `doc` is included when the client's version is too old to catch up step by step |
| `steps` | `pageId, version, steps, clientIds` | confirmed steps after `version - steps.length`; a client's own steps confirm its pending ones |
| `rejected` | `pageId` | steps were not applied (stale version or invalid); the client waits for `steps` and resends |
| `presence` | `pageId, users: [{ clientId, userId, name, color, selection }]` | |
| `event` | `kind, ...` | `tree` (`spaceId`), `page` (`pageId`, title/icon change), `comments` (`pageId`), `notification` |
| `pong` | | |

## MCP connector

Outside `/api`, the server is an [MCP](https://modelcontextprotocol.io) server at `/mcp` and the OAuth 2.1
authorization server MCP clients sign in through. Paths match without regard to case or a trailing slash; another
method answers `405` with `Allow`. OAuth answers are JSON with `Cache-Control: no-store`; errors are
`{ error, error_description }` as RFC 6749 has them, not the API's envelope. Every endpoint but the metadata is rate
limited per IP (`429`).

| method | path | body / query | returns |
|---|---|---|---|
| GET | `/.well-known/oauth-protected-resource`, `/.well-known/oauth-protected-resource/mcp` | | RFC 9728 metadata: `resource` (`APP_URL/mcp`), `authorization_servers`, `scopes_supported` (`doc.read`, `doc.write`). |
| GET | `/.well-known/oauth-authorization-server` | | RFC 8414 metadata: the endpoints below, `code` with PKCE `S256`, the `authorization_code` and `refresh_token` grants, client auth `none`, `client_secret_post` or `client_secret_basic`. |
| POST | `/oauth/register` | RFC 7591 JSON: `redirect_uris` (1–10), `client_name`, `token_endpoint_auth_method`, `grant_types`, `response_types` | `201` with `client_id` (and `client_secret` for a confidential client). Redirect URIs must be `https`, loopback `http`, or an app's own scheme, or with `MCP_REDIRECT_URIS` set, one it lists (loopback still allowed). A client unused for a day after registering, or for 31 days after it last got tokens, is forgotten. 20/min per IP. |
| GET | `/oauth/authorize` | the authorization request: `response_type=code`, `client_id`, `redirect_uri`, `state`, `code_challenge` (S256), `scope` (`doc.read`, `doc.write`), `resource` | The consent page (HTML), where the person chooses whether the client reads, or reads and edits; the choice the scope asks for (`doc.write` asks to edit) is selected at first. A loopback `redirect_uri` matches its registration on any port (RFC 8252 §7.3). Any bad request (unknown client, unregistered redirect URI, missing PKCE, other scope or resource, repeated parameter) gets an error page (`400`); nothing goes to the redirect URI until the person answers the page. |
| POST | `/oauth/authorize` | the consent form (`application/x-www-form-urlencoded`): the request again, `decision` (`allow` or `deny`), `access` (`read` or `write`; reads when missing), and optionally `email` and `password` | Only from this site (`Sec-Fetch-Site: same-origin`, or a matching `Origin`), otherwise `403`. `deny` goes back with `access_denied`. `allow` posted to `/oauth/authorize?via=sso`, the page's "Sign in with SSO" button while single sign-on is on, goes `302` to the identity provider for a fresh sign-in made for this access alone, with a 5-minute `__Host-mcp-consent` cookie, whatever the fields hold; with single sign-on off it shows the page again (`400`). Otherwise `allow` with an email and password signs in as `POST /api/auth/login` does (its rate limit too), and goes back with a 5-minute single-use `code`, `state` and `iss`. `allow` with the fields empty: while single sign-on is on, as `via=sso` (so a server from before the button reads the button's post as single sign-on, when its fields are empty); otherwise the browser's own password session. A refused sign-in shows the page again (`401`, `429`). |
| GET | `/api/auth/callback` | | For a sign-in the consent page started: back to the client with a `code`, or with `access_denied`, `temporarily_unavailable` or `server_error`; the browser's own session is left as it was. An error page when the consent has expired. |
| POST | `/oauth/token` | form: `grant_type=authorization_code` with `code`, `redirect_uri`, `code_verifier`; or `grant_type=refresh_token` with `refresh_token`; and the client's credentials | `{ access_token, token_type: "Bearer", expires_in, refresh_token, scope }`, `scope` being what the person allowed: `doc.read`, or `doc.read doc.write`. Access tokens last an hour; refresh tokens rotate: the one last replaced, presented again, ends the access, and older ones are only refused. Access lasts 30 days from the person's consent, however often it is refreshed. `invalid_client` (`401`), `invalid_grant`, `unsupported_grant_type`, `invalid_request`. 60/min per IP. |
| POST | `/mcp` | one JSON-RPC 2.0 message, `Authorization: Bearer <access token>` | The Streamable HTTP transport with JSON answers only: `initialize`, `ping`, `tools/list`, `tools/call`; a notification answers `202`. No token, or one that isn't valid, answers `401` with `WWW-Authenticate: Bearer resource_metadata=…`. A tool that writes, called with access that only reads, answers `403` with `WWW-Authenticate: Bearer error="insufficient_scope", scope="doc.read doc.write", …`. Batches are refused (`400`). 600/min per IP. |

The access a person gives a client is one of their sessions: `GET /api/auth/sessions` lists it, and it ends with
everything that ends their sessions (revoking it there, signing out other sessions, a password change or reset,
deactivation, the identity provider ending the sign-in it was made with, or the way they signed in being turned
off). Through single sign-on it is re-checked with the provider as a browser session is.

The tools act as the person, through the same routes the app uses, so they see and change what the person can.
Every access reads: `search_pages` (`GET /search`), `list_spaces` (`GET /spaces`), `list_pages`
(`GET /spaces/:id/pages`), `recent_pages` (`GET /pages/recent`), `read_page` (`GET /pages/:page`, and the page's
Markdown export, at most 100,000 characters) and `list_comments` (`GET /pages/:id/comments`). Access that edits also
lists `create_page` (`POST /pages`), `update_page` (`POST /pages/:id/content` for its text, then
`POST /pages/:id/update` for its title), `append_to_page` (`POST /pages/:id/content` with `append`), `add_comment`
(`POST /comments`) and `resolve_comment` (`POST /comments/:id/resolve`). Text comes as Markdown, at most 50,000
characters, converted as a paste into the editor converts it; Markdown nested more than 64 levels deep, too complex
to convert, making more than 3,000 nodes and marks (a long page makes a few thousand) or copying more than 8 MB of lines for blocks inside blocks is refused.
Longer text goes in parts, the rest with `append_to_page`. Writes run one at a time, and a write while three more wait is refused as busy. `append_to_page` puts its text before the
page's footnotes, and refuses text with footnotes of its own on a page that has them. `update_page`
checks a title before it sends anything, so a refused title leaves the text as it was. Nothing deletes or moves pages. What a route refuses comes back as a tool result with
`isError`.

