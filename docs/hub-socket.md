# The Hub socket

Every instance of a space, and every run of a script or a document, has a
Unix socket on which the Hub answers. Through it an application asks for
an external service's token for the viewer it is serving, a job asks for
its owner's token, and, if the owner allows it, a space reads its own
state. The path of the socket is in the environment as
`OPENSEAT_HUB_SOCKET`.

This is the third milestone of stage 2b. It builds on
[integrations](./integrations.md): an administrator registers an
integration, and users connect their accounts on the account page.

## What the socket is

*   **One per unit.** Each instance and each run has a directory of its
    own, `/run/openseat/h/<instance id>/`, with the socket `s` in it. On
    the `systemd` backend the directory belongs to the Hub's user and to
    the space's group, mode 0750, and it is bound read-only into that unit
    and no other. A unit of another space does not see it, by its path or
    through `/proc`.
*   **It identifies the space.** The Hub serves a connection only if the
    connecting process runs as the space's user, and closes any other at
    once. Units of the same space share that user, so one of them can
    reach another's socket; everything the socket gives belongs to the
    space anyway. Which unit asks is not checked.
*   **It stays.** When the Hub restarts, it binds the socket again in the
    same directory, and the instance's next request is answered; the
    instance does not restart. When the unit ends, the directory is
    removed.
*   **HTTP/1.1 with JSON.** The host name of a request is ignored. A body
    is at most 16 KiB (`413` `request.too_large` beyond). Each socket takes
    10 requests a second with bursts of 20, and all the sockets of one
    space together five times that (`429` `request.rate_limited`, with
    `Retry-After: 1`). The Hub logs such a refusal, at most once a second
    per socket, with the unit and the space, which allowance refused, what
    it held, the time since a request last took from it and the requests
    the socket admitted in the last second.
*   **One request per connection.** The Hub closes a connection after its
    answer. A request must arrive whole, headers and body, within 10
    seconds of the connection (`400` `request.invalid` for a body that
    does not); a connection that sends nothing, or only part of its
    headers, is closed after that time without an answer, and no
    connection stays open longer than 60 seconds. At most 8 connections
    may be open at once on one socket, 40 on all the sockets of a space,
    and `limits.hub_socket_connections` (4096 by default, at least 160:
    4 times the limit of a space) on all the Hub's sockets together; a
    connection beyond that is closed at once without an answer. At its
    least, 160, four spaces that each hold their 40 connections fill it,
    and every other space's connections are closed until theirs end
    (within 60 seconds each); raise it on a Hub with many spaces whose
    code may not be trusted.
    Open a connection for each request, as the examples below do.

On the `process` backend, which is for testing only, every process runs
as the Hub's own user, so the socket's directory separates nothing.

## Requests

| Request | What it does | Allowed when |
| --- | --- | --- |
| `POST /v1/integrations/{name}/token` | Hands out a token; see below. | The integration is attached to the space in a way that fits. |
| `GET /v1/space` | The space, as `GET /api/v1/spaces/{name}` shows it. | The space's self-access is on. |
| `GET /v1/space/instances` | The space's instances. | As above. |
| `GET /v1/space/versions` | The space's versions, newest first. | As above. |
| `POST /v1/space/runs` | Starts a run, as the owner would through the API; its trigger is `self`. | As above, and the space is a script or a document. |

**Self-access** is off by default. The owner switches it on with
`openseat settings -s <space> --self-access on`, with a recent sign-in.
In a space that a [galaxy](./galaxies.md) owns, whoever holds
`space.access.manage` there does it, such as an `admin` of the galaxy. A
bundle cannot switch it on, and a space that gets another owner has it off
again.

Through the API it is `self_access` in `PATCH /api/v1/spaces/{name}`,
which takes the revision the caller read in `If-Match`. The title and the
self-access are stored together, and only on that revision, or on the one
the request's own settings left: a space changed in between is answered
`409` `conflict.revision` and nothing more is stored. They are not taken
together with settings that restart the space's instances (which the API
answers `202` with a change that can still fail): such a request is
refused with `400` `request.invalid`; send the settings and the title or
self-access in separate requests. Self-access counts as a change of the
space, and raises its revision.

With self-access on, a script or a document can start runs of itself
with `POST /v1/space/runs`, and each of those can start more. What limits
this is what limits any run: the space's `concurrency` (with the default
`skip`, a request while a run is queued or running is refused with
`run.already_active`; with `queue` the requests wait; with `allow` they
run side by side, each a unit of its own with its own CPU and memory
limits), the run time limit, and the request limit of the socket (10 a
second). A run started this way is
recorded with the trigger `self` and counts as started by the owner; in a
galaxy's space it names no account (`requested_by` is `null`). A
space that keeps itself running needs `concurrency = "skip"` or
`"queue"` and its owner's attention; switching self-access off stops it
from starting more.

### Asking for a token

The body is a JSON object with two optional members:

*   `identity`: the identity token of the request the application is
    handling, the value of its `X-OpenSeat-Identity` header. Needed for an
    integration attached for viewers. An instance started for one user
    (`identity = "start"`) receives the header too and must send it: its
    bound user is no substitute, since the instance outlives the user's
    sessions.
*   `return`: a path on the space's address to send the viewer back to
    after connecting or agreeing; `/` if absent. It must begin with one `/`
    that is not followed by `/` or `\`, and hold no control character and
    no `..` segment (also not percent-encoded).

An answer that succeeded:

```json
{ "access_token": "...", "token_type": "bearer", "expires_at": "2026-12-03T10:00:00Z",
  "scopes": ["repo"], "account": "octo-alice" }
```

`expires_at` is `null` if the service's tokens do not end, and for a
service integration's token. The application may keep the token until
then. The Hub refreshes a token that ends within a minute before it hands
it out.

| Attached as | The Hub checks | It hands out |
| --- | --- | --- |
| `viewer` | The identity token is genuine and names this space; its content session and the sign-in session behind it are going; the viewer's account is enabled and may open the space; the viewer has a working connection; the viewer agreed for this space, and the account, the scopes and the space's owner are those they agreed for; for a galaxy's space also the members and the roles of the galaxy (see [below](#in-a-galaxys-space)). | The viewer's token. |
| `service` | The integration is of kind `service`. | The integration's own token, from the client-credentials flow, kept in memory only. |
| `owner` | An account owns the space, not a galaxy; the space is a script or a document; the owner attached it; the owner's account is enabled; the space's state is one the owner put in place or approved, no deployment is under way, and every run of the space was made from that state (see [the owner's approval](#the-owners-approval)); the owner has a working connection. | The owner's token. |

A refusal is an error body as the API gives it. For
`integration.not_connected`, `integration.reconnect_needed` and
`integration.consent_needed` of a viewer it also holds `url`: send the
viewer's browser there with an ordinary link or redirect. The page is on
the Hub host; it lets the viewer connect and agree, then sends the browser
back to `return` on the address the viewer came from.

| Code | HTTP | Meaning |
| --- | --- | --- |
| `integration.not_attached` | 403 | The integration is not attached to this space in a way that fits. |
| `integration.identity_invalid` | 403 | The identity token is missing, not genuine, for another space, or its session ended; or the viewer may no longer open the space. |
| `integration.not_connected` | 409 | The viewer has no connection. Has `url`. |
| `integration.reconnect_needed` | 409 | The connection must be made again. Has `url`. |
| `integration.consent_needed` | 409 | The viewer has not agreed for this space, or what they agreed for changed. Has `url`. |
| `integration.owner_approval_needed` | 409 | The owner's token is withheld until the owner approves the space's state. |
| `integration.unavailable` | 503 | The service did not answer and the stored token has ended, or the Hub could not decide. |
| `hub.self_access_off` | 403 | The space's self-access is off. |
| `request.invalid` | 400 | The body is not a token request, or `return` cannot be used. |

Every token request is counted in the metric
`openseat.integration.token_requests`, by space, integration and result.

## From Python

The standard library is enough:

```python
import http.client, json, os, socket

class UnixHTTPConnection(http.client.HTTPConnection):
    def __init__(self, path, timeout=30):
        super().__init__("hub", timeout=timeout)
        self.unix_path = path

    def connect(self):
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self.unix_path)
        self.sock = sock

def hub(method, path, body=None):
    connection = UnixHTTPConnection(os.environ["OPENSEAT_HUB_SOCKET"])
    data = None if body is None else json.dumps(body).encode()
    connection.request(method, path, body=data,
                       headers={"Content-Type": "application/json"})
    answer = connection.getresponse()
    return answer.status, json.loads(answer.read() or b"null")

# In a request handler of a web framework:
status, body = hub("POST", "/v1/integrations/github/token",
                   {"identity": request.headers["X-OpenSeat-Identity"],
                    "return": "/report"})
if status == 200:
    token = body["access_token"]
elif "url" in body:
    redirect_to(body["url"])  # connect, or agree
```

## From R

With the `curl` package, which `httr2` also uses:

```r
library(curl)

hub <- function(method, path, body = NULL) {
  h <- new_handle(unix_socket_path = Sys.getenv("OPENSEAT_HUB_SOCKET"),
                  customrequest = method)
  if (!is.null(body)) {
    handle_setopt(h, postfields = jsonlite::toJSON(body, auto_unbox = TRUE))
    handle_setheaders(h, "Content-Type" = "application/json")
  }
  r <- curl_fetch_memory(paste0("http://hub", path), handle = h)
  list(status = r$status_code, body = jsonlite::fromJSON(rawToChar(r$content)))
}

answer <- hub("POST", "/v1/integrations/github/token",
              list(identity = req$HTTP_X_OPENSEAT_IDENTITY))
```

Base R alone cannot speak HTTP over a Unix socket.

## From a shell

```bash
curl --unix-socket "$OPENSEAT_HUB_SOCKET" http://hub/v1/space
curl --unix-socket "$OPENSEAT_HUB_SOCKET" -X POST -H 'Content-Type: application/json' \
     -d '{}' http://hub/v1/integrations/github/token
```

The `curl` program is not in every base system; the R and Python ways need
nothing beyond what the space's environment has.

## Attaching an integration

| As | Who | Further rule |
| --- | --- | --- |
| `viewer` | The space's owner | The integration is of kind `user`. In `host` mode the space must have a custom domain, because any other space on the content host could otherwise act as the viewer towards this one. This is checked again at every token request and on the connect and consent pages: once the space's last domain is removed, its viewers' tokens are refused with `integration.not_attached` until it has one again, and `openseat addresses remove` says so. |
| `service` | An administrator | The integration is of kind `service`. |
| `owner` | The space's owner | The integration is of kind `user`; the space is a script or a document; the owner has a working connection. The request carries the state the owner saw (see [the owner's approval](#the-owners-approval)). |

```bash
openseat integrations attach team-repos github --as viewer
openseat integrations attached team-repos
openseat integrations detach team-repos github
```

In a space that a galaxy owns there is no owner in person:

*   `viewer`: whoever holds `space.deploy` there attaches and detaches it,
    such as the maker of the space or an `admin` of the galaxy. They control
    the program that asks for the viewers' tokens, and the consent page says
    so.
*   `service`: whoever holds `server.integrations.manage` attaches and
    detaches it, such as an administrator. Nobody of the galaxy detaches it.
*   `owner`: refused with
    [`space.galaxy_owned`](./troubleshooting.md#spacegalaxy_owned), for a
    galaxy has no account at a service. A space moves into a galaxy only
    after such an integration was detached (`galaxy.owner_attachment`).

The space's owner may detach any integration from it, one attached as
`service` included; a holder of `server.integrations.manage` may detach a
`service` one.

An integration is attached in one way at a time; attaching it another way
ends the grants given for it. Attaching, detaching, approving and switching
self-access need a sign-in with `openseat login` within the last 15
minutes, and are recorded as events. A token from `openseat tokens create`
never counts as such a sign-in. They take effect at the next request on
the socket.

## Consent

The first time an application asks for a viewer's token, the viewer is
sent to the consent page. It shows the space and its owner; who else
controls what the space does: the people and the groups (by name) that
the owner lets deploy or change its settings or secrets, and how many
administrators the Hub has. An account that is disabled now is shown and
counted too, and the page says that it is disabled: nobody is asked again
when it is enabled. The page also shows the
viewer's account at the service and the scopes of the connection, with
the sentence "This space will be able to do everything these scopes
allow, as you." If the Hub cannot read who controls the space, it shows
no consent page. Agreeing stores a grant; declining stores nothing.
Either way the browser goes back to the space.

The page cannot be framed. It trusts nothing in its address: it checks the
signed-in user, that the space may be opened by them, that the integration
is attached for viewers, that the address belongs to the space, and
`return`; the form it posts is checked again. The form also carries the
account and the version of the connection that the page showed, and the
owner of the space: if the
viewer connected another account, or the connection's scopes or tokens
changed, or the space got another owner, since, agreeing stores nothing and
the page is shown again. The
grant is stored in one step with a check that the integration is still
attached for viewers and the connection is still the one shown, so a
detach or a disconnect at the same moment never leaves a grant behind.

A grant ends, and the viewer is asked again, when:

*   the viewer withdraws it on the account page or with `openseat
    integrations grants --withdraw <id>`;
*   the viewer connects another account, or connects again with other
    scopes;
*   the space gets another owner, also when it moves into a galaxy or out of
    one;
*   the members or the roles of the galaxy that owns the space change
    ([below](#in-a-galaxys-space));
*   the integration is detached from the space, or attached another way;
*   the user, the space, the connection or the integration is removed.

A new deployment does not end it, nor does a change of the space's own
rules, of a role on an account's space, or of the members of a group.
Withdrawing stops the Hub from handing
out the token to that space; a token already handed out stays valid at the
service until it expires. To end it sooner, revoke the application's access
in your account settings at the service.

### In a galaxy's space

The page names the galaxy, says that no single person owns the space, and
lists who may deploy or change the settings or the secrets, by where they
have it from:

*   each galaxy role that gives it, with how many accounts hold it and the
    names of the groups that do;
*   the space's own rules, with the names of the accounts and the groups;
*   how many administrators the Hub has;
*   accounts whose rule sleeps because they are no members of the galaxy now,
    and counts again when they return.

A grant holds only for the members and the roles that the page was made
with. The viewer is asked again when:

*   a member joins or leaves the galaxy, or gets another galaxy role;
*   a galaxy role that is held in the galaxy changes what it may do;
*   a space role that such a galaxy role gives changes what it may do.

If one of these happens while the page is open, agreeing stores nothing and
the page is shown again. If it happens while the Hub renews the viewer's
token, the token stays in the Hub.

**The viewer is not asked again when only the members of a group change**,
also when that group is a member of the galaxy, and not when the space's own
rules change. Whoever adds an account to a group that is a member must hold
what the group's galaxy role gives, and whoever adds a rule must hold what it
gives; but the viewer is not told. The page says so. If the viewers of a
space must know of every person, make accounts members of the galaxy and not
groups.

## The owner's approval

This is about a space that an account owns. A galaxy's space has no owner's
approval; the requests answer `409` `space.galaxy_owned`.

A job attached `as owner` gets its owner's token only while the space's
state (its active version, its settings, its secrets and the backend it
runs on) is one the owner put in place or approved. The owner's own deployment, rollback, change of
settings or secrets approves the part it changed, and only that part: a
part the owner never approved, such as the version a collaborator
deployed first, stays unapproved however many other parts the owner
changes. A deployment or rollback with `keep_settings` (`openseat deploy
--keep-settings`) does not set the settings, so it approves the version
only: settings a collaborator changed stay unapproved. `[compat]` is no
part of the approved settings: it describes the bundle and changes only
what the proxy tells the application, so a change of it needs no approval
beyond the version's. A deployment from a foreign bundle takes `[compat]`
from the generated project file even with `keep_settings`. The same
changes by a collaborator approve nothing, so the next
run is refused with `integration.owner_approval_needed` until the owner
runs:

```bash
openseat integrations approve nightly-sync
```

The command shows which parts differ from what was approved, who changed
each last, and what changed where the Hub knows it: the number of the
version now active, and the names of the settings and secrets changed
(never their values). It asks before it approves. It approves the state it
showed: `POST /api/v1/spaces/{name}/owner-approval` carries that state as
`{"state": "<current_state>"}`, the digest from `owner_approval` in `GET
/api/v1/spaces/{name}`, and is refused with `409` `conflict.revision` if
the state changed in between.

Attaching an integration as the owner's takes the same `state`: `PUT
/api/v1/spaces/{name}/integrations/{integration}` with `{"as": "owner",
"state": "<current_state>"}`, refused with `409` `conflict.revision` if
the state is no longer that one and with `400` `request.invalid` without
it. `openseat integrations attach <space> <integration> --as owner` shows
the state, what differs from what was approved and who changed it, and
asks first, also the first time (`--yes` skips the question). Attaching
approves that state while the space has no complete approval by its
current owner: while some part (the version, the settings or the
secrets) was never approved by them, for instance for a space the owner
created and deployed to but never set a secret of. Once every part was
approved, attaching, detaching and attaching again, or attaching another
integration as the owner's approves nothing: the approval is the space's,
not the integration's, and only the owner's own changes and `approve`
change it.

**The backend.** The backend a space runs on (see
[configuration.md](./configuration.md)) is part of what the owner
approves, so that the owner's token is never handed to code on a backend
the owner has not seen. The owner's first deployment of a space approves
the backend it was given, since the owner chose it; so does a later
deployment of the owner's while every deployment of the space so far was
the owner's own, with no Git source. After that, only `openseat
integrations approve` approves a backend: an owner's deployment or
rollback approves the version and the settings as before, but not the
backend, and attaching an integration as the owner's keeps the backend the
owner approved before. When an administrator moves the space to another
backend, the next run is refused with `integration.owner_approval_needed`,
and `approve` shows the part `backend`, the backend you approved and the
one the space is on now, and approves the new one. The state's digest
covers the backend, so an approval given on one backend, and a run made
on it, never count on another. `owner_approval` in `GET
/api/v1/spaces/{name}` has `backend`, the backend the space runs on, and
`backend_unprotected` when the Hub found that backend unprotected; each
`changed` entry of the part `backend` has `approved_backend`, the one you
approved, if any.

Whether a backend is unprotected is not part of the approval. A backend
found unprotected, at start or later, gives no external token to any
content (see
[`safeguards.backend_unprotected`](./troubleshooting.md#safeguardsbackend_unprotected)),
whatever the owner approved;
once it is protected again, the approval holds as it was, with nothing for
the owner to do.

An installation without `[[backends]]` sees no change: at the upgrade,
every space with a deployment and every approval by a space's owner are
given the backend `default`, and the approval and the state's digest stay
what they were.

A deployment from a Git source counts as the owner's only if the owner
also set the source. The owner sees `owner_approval` in `GET
/api/v1/spaces/{name}`; nobody else does.

**The decision is the space's, not the run's.** The runs of a space share
its user, so a run can reach another run's socket. The owner's token is
therefore handed out, on any socket of the space, only when all of this
holds at the moment of the request:

*   the space's current state (its active version, its settings, the
    revision of its secrets and its backend) is the state its current
    owner put in place or approved, and the integration was attached by its current owner;
*   no deployment of the space is under way (a deployment's own run, such
    as a document's render, is made from a version that is not active
    yet);
*   every run or instance of the space that exists was made from exactly
    that approved state. The Hub records the state each run is made from
    when it starts it. A run of another version, or one made before a
    secret or a setting changed, keeps the owner's token from every run of
    the space until it ends. So does a unit whose state the Hub does not
    know: an instance; a run that was already running when the Hub
    restarted; and the unit of a run the Hub ended or gave up while it
    could not stop that unit, until a later stop succeeds or the run's
    start, its time limit (the one it started with), the grace of a stop
    and a minute have passed, when the unit has surely ended; also the
    unit of a start that reported an error that does not show that no
    unit was made (any error but `run.failed`, such as a helper whose
    answer did not come in time): that unit may appear only after the
    Hub stopped it and found nothing, so it counts until that same bound
    whatever a stop finds, the Hub stops it again from time to time, and
    the run is not tried again. This is kept in the database, so it holds
    across a restart of the Hub.

**A limit of this: the wall clock.** The end of the time a unit of
unknown state counts is a time of the wall clock, compared with the
host's clock. A clock set forward, by hand or by a time service
correcting a large drift, ends that time early: the unit no longer counts
while it may still run, and the owner's token can be handed out beside
it. A clock set back makes it count longer. Keep the host's clock
synchronised, and stop such a unit by hand (`systemctl stop`, see
[jobs.md](./jobs.md#the-time-limit-and-the-hub)) before changing the
clock by much.

**What the approval does not cover: the data directory.** The approved
state is the version, the settings and the secrets. The space's data
directory (`OPENSEAT_DATA_DIR`) is not part of it: it is shared by every
run and instance of the space, of every version, and each of them can
write to it. A run of a version the owner never approved, which a
collaborator deployed, gets no owner's token, but it can leave files there
that the owner's approved code reads later, with the owner's token in
hand. Approved code should treat what it reads from the data directory as
input from anyone who can deploy to the space: not run it, not load it as
code or as a configuration that decides what is done with the token. Give
the people who may deploy to a space with an owner's integration the
trust that this needs, or keep such a job in a space only its owner
deploys to.

For example: the owner deployed version 1 and attached the integration; a
collaborator deploys version 2, starts a run of it that keeps running, and
rolls back to version 1. The space's state is the approved one again, but
while the run of version 2 lasts, a run of version 1 is refused with
`integration.owner_approval_needed` as well; once it ended, the owner's
token is handed out again.
