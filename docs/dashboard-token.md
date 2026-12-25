# The dashboard's token

The dashboard is a web page on a host of its own (`[dashboard]` in
[configuration.md](configuration.md#dashboard)). It has no cookie and no
password. It gets a **token of the form `dashboard`** from the Hub, for the
person who is signed in at the Hub in the same browser. This page says how
it gets it, what the token may do, and when it ends. It is for operators
and for whoever writes a client of the dashboard; people who use the
dashboard need none of it.

## Getting it

1. The dashboard makes a random secret and keeps it for the trip: in the
   memory of the page and, since the page is left for the Hub's, in the tab's
   **session storage**, with the `state`, for five minutes at most (see
   below). It sends the browser to the Hub:
   `GET /auth/dashboard?challenge=<digest>&state=<text>`. The digest is the
   SHA-256 of the secret, in base64url without padding (43 characters). The
   `state` is the dashboard's own, up to 128 characters of letters, digits
   and `-._~`; the Hub gives it back unchanged.
2. The Hub looks at the browser's sign-in session. Without one, it sends the
   browser to the sign-in page and back here. With one, it redirects to the
   dashboard's address, `<dashboard origin>/#code=<code>&state=<state>`. The
   code is good for one minute and one use. It is in the fragment of the
   address, so that no server log and no referrer holds it. The Hub sends
   the browser to the configured dashboard address and to no other: nothing
   in the request names where the code goes.
3. The dashboard calls `POST /api/v1/auth/dashboard-token` with
   `{"code": ..., "secret": ...}` and no credential. The Hub checks that
   the digest of the secret is the challenge the code was made for, uses the
   code up (whatever the outcome), and answers `{"token": "osd_...",
   "expires_at": ..., "expires_in": ...}`: `expires_in` is the seconds the
   token has left by the Hub's own clock.

A code is useless without the secret, which never left the browser (only its
digest went to the Hub). The call
needs no cookie and takes none into account; with the dashboard on, a
browser may make it only from the dashboard's origin.

With the dashboard off, `/auth/dashboard` answers 404.

### Why the secret is in session storage for a while

The browser leaves the page for the Hub and comes back to a page that has lost
its memory, so something must carry the secret and the `state` across the
trip, and a reload of the Hub's sign-in page, or a slow sign-in with a second
factor, must not break it. The tab's **session storage** does: it is not sent
anywhere, not shared with other tabs, and gone when the tab closes. The record
holds the time it was made. It is removed when the exchange reads it, when a
call with the new token has worked, when the person signs out from the
dashboard, and, if the trip was abandoned, when the page next loads and finds
it older than five minutes. A record older than that is never used. The
token itself is never stored; after a sign-in the session storage is empty
(the browser test asserts it).

A tab that is sent back by the Hub without a token that works makes at most
three trips and then says so, so that a Hub that keeps sending it back cannot
make a loop. The count of trips is kept in the session storage too, and is
cleared only when the first authenticated call has worked, not when the
exchange has. Calls the Hub refuses together start one trip, not one each.

## What the token is

| | |
| --- | --- |
| Form | `dashboard`; the value begins with `osd_`. It is not in the list of a person's tokens, `openseat tokens show` answers for it as for a token that does not exist, and no scope the person's role has comes with it. It has no entries: what it may do is the dashboard column below, for each request. |
| Bound to | The sign-in session the code was issued for. |
| Lives | Ten minutes, and never past the end of its session. |
| Renewal | `POST /api/v1/auth/dashboard-token/renew` with the current token as the bearer token gives a successor, which replaces it. Renewing is not activity of the session: a tab left open does not keep a session alive past its idle limit. The dashboard renews a token once: it remembers which token it sent, and after any failure (a refusal, an answer lost on the way, an answer that is not a token) it forgets the token and goes back through the Hub, once, rather than send the same token again (a second renewal of one token is taken for a theft). Calls that come during a renewal wait for it. |
| Its life | The dashboard counts it from the arrival of the answer, on the page's own clock, not against the browser's calendar: the answer's `expires_in` (seconds; the exchange and the renewal both give it, rounded down) if it has one, else `expires_at` less the time in the answer's `Date` header, else a fixed five minutes. It renews two minutes before the end. The Hub sends `expires_in`, so the dashboard counts the token's real life; the fixed five minutes, and the `Date` header (which the dashboard's origin cannot read unless the Hub exposes it), are fallbacks for an answer that has no `expires_in`. |
| Kept | By the dashboard, in the page's memory only. A reload goes through the exchange again, without the person noticing if they are still signed in. |
| Never | Counts as a sign-in in person for the actions that need one; makes a token; changes a password; is accepted by an API extension (Posit Connect's routes). |

### Signing out

The dashboard cannot end the Hub's session itself: the Hub's sign-out is a
form that posts to the Hub (`POST /auth/signout`), which the dashboard's policy
does not allow it to send. It shows a link, **Sign out at the Hub**, to the
Hub's front page, where the Hub's own Sign out button is; the token is
forgotten when the link is followed, and ends with the session.

### When it ends

It stops working when its session does, at once: at sign-out, when the
session's idle or total limit passes, at "sign out the others" for the other
sessions, when the person changes their password, and when an administrator
disables the account (within the delay of the access cache, a few seconds).
Then every call answers `401 auth.invalid_credentials`; the dashboard goes
through the Hub again, which sends the person to sign in.

### A copy of a token

A token that a renewal replaced goes on working for 30 seconds for an
ordinary call, so that a second tab or a call in flight is not taken for a
theft. A **second renewal** of one token (DB-27 (3)) is use of a replaced
token at once, whether it came within the 30 seconds or lost a race with the
first: the Hub ends **every** dashboard token of that session, records the
event `dashboard.token_reused` (with the user, the address of the request and
how many tokens ended, never a token), and answers `401`. After the 30
seconds, any use of the replaced token means the same. The page must go
through the Hub again; each tab makes its own token by its own exchange.

A followed stream (logs, events) keeps the token it was opened with, replaced
or not, for as long as the session lives and the user is enabled. The sweep
leaves the row of a dashboard token alone while its session lives (the row
goes with the session), so a stream does not end when the token's ten minutes
pass (DB-27 (1)). A stream opened with a token that was **already replaced**
ends when that token's 30 seconds end, and ends nothing else (DB-27 (2)): a
replaced token cannot be kept alive by opening streams with it.

### Other rules

*   With `[dashboard]` off, no token is made, renewed or accepted.
*   A session keeps at most ten unused codes; asking for an eleventh drops the
    oldest. Making a code takes the session's row first, as making and ending
    tokens do, so the limit holds when many are made at once (DB-27 (4)).
*   The exchange is exempt from the origin rule only when the request carries
    no cookie.
*   An administrator reaches a space only by the role (not as owner or by a
    grant) after a sign-in by proof within fifteen minutes, for reads and for
    changes.
*   `GET /auth/dashboard` writes a row but is not a use of the session: it does
    not keep it alive.
*   The password exchange (PAM) does not take a dashboard token as the browser
    it knows.

## What it may do

One table says it for every route of the API: the route table
(`crates/openseat-hub/src/api/route_table.rs`), whose dashboard column says
what the dashboard's token may do. A request with a
dashboard token is looked up there by method and path before any handler
runs, whatever scopes the person's role would give. A route that is not in
the table is refused, and a test fails until a new route has a row.

| With a `dashboard` token the API | |
| --- | --- |
| Answers every read the person's role allows | `GET` of spaces, runs, deployments, logs, events, versions, schedules, the person's own tokens (labels, never values), integrations, and so on. Secrets' names, never their values. |
| Answers an administrator's reads only after a fresh sign-in | Users, groups, identities, the server-wide event log, server status, backends, nodes, images, rebuilds. The session must have signed in by proof (the password, or a provider asked to sign the person in again) within fifteen minutes. Otherwise `403 auth.fresh_signin_required`. |
| Shows whom a role reaches only after a fresh sign-in | `GET /roles` and `GET /roles/{kind}/{name}` answer everyone. The counts of who holds a role are there for a person with `server.users.read`, and the tokens that follow it for one with `server.tokens.manage`, both only within fifteen minutes of a sign-in by proof. Without it the same routes answer without them and refuse nothing. |
| Names the node of a pod only after a fresh sign-in | `GET /spaces/{name}/instances` answers whoever may read the logs. The node is there for a person with `server.status.read`, within the same fifteen minutes, and left out otherwise. |
| Performs | Starting a run (`POST /spaces/{name}/runs`), cancelling a run, cancelling a deployment, pausing and resuming a schedule. Each takes the one scope it needs and no other. |
| Refuses everything else | `403 auth.review_required`, before anything is read or changed: every write to a setting, a secret, access, an address, a source, an integration, a user, a group, a role, a backend or the mail settings; uploads; deploying; `POST /tokens`; the password. |

The fresh sign-in is asked for what an account holds beyond its own. Through
the dashboard, a permission that comes only from an every-space role, or any
server permission other than `server.spaces.create`, is used only within 15
minutes of a sign-in by proof. For the six roles of an upgrade, this is the
rule an administrator had before. An account that holds such a role through a
group is asked in the same way, and without a fresh sign-in the dashboard
shows it what its own grants give: the spaces its rules and its ownership
reach, and the public ones.

A change goes through a review ([reviews.md](reviews.md)). Preparing one asks
the person for the permission of the change itself, not for one role: an account
that holds `space.secrets.edit` in a space prepares a change of its secrets and
no other, and an account that holds `server.users.manage` prepares changes of
accounts and of nothing else. The changes that need a server permission also
need the fresh sign-in.

## Settings and limits

There is nothing to set. The token needs the dashboard on (`dashboard.enabled`).
The codes and the tokens are in the database: two tables, `dashboard_codes` and
`dashboard_tokens` (migration 26; see [upgrade.md](upgrade.md)). The sweep the
Hub runs now and then removes expired codes and the rows of tokens that are
gone; it does not remove a dashboard token's own row while the session lives.

Two things the Hub does not do: it does not limit how many codes a browser
asks for (a code is a row that lives a minute; a page of the Hub that anyone
can open makes at most one per request), and it does not tell the dashboard
how long its session has left: the dashboard learns the end of the session
from a `401`.
