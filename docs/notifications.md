# Notifications

A space's owner can have the Hub call an address when a run of the space
ends and when a deployment of it ends: a chat channel, a pager, another
program. The call carries codes, ids and times, and is signed so that the
receiver knows it came from the Hub. Mail ([mail.md](./mail.md)) is for
people; a notification is for programs. A space has at most one.

Notifications are off until the operator sets `notifications.enabled = true`
(see [configuration.md](./configuration.md#notifications)). While they are
off, nothing is written or sent, and setting one is refused with `409`
`notify.disabled`; what was set is kept.

## For owners: setting one

```bash
openseat notify -s nightly-load --url https://alerts.example.com/hooks/abc --on failure
openseat notify -s nightly-load                  # show: host, on, set by, last outcome
openseat notify -s nightly-load --rotate-secret  # a new signing secret, shown once
openseat notify -s nightly-load --test           # one delivery of the kind "test"
openseat notify -s nightly-load --clear
```

Setting, rotating, testing and clearing need `space.notifications.manage`,
which the space's owner and administrators hold; reading needs
`space.settings.read`, which a collaborator holds too. A token needs the same
permission in its scope: the word `deploy` gives the first, `read` the second.

*   The address must be `https://`, with a host name, no user name or
    password, and at most 2,000 characters. The Hub does not show the address
    again: `openseat notify` shows the host only. Put no secret in the
    address that you would mind the Hub keeping: it is stored sealed with
    the Hub's keys, like a secret of the space.
*   Setting an address makes the **signing secret**, `oshn_` and 32 random
    bytes. It is shown once, in the answer to the command that made it, and
    written nowhere else. Keep it with the receiver.
*   Setting the same address again changes `--on` only, and the secret stays.
    The command needs `--url` for it, since the Hub does not show the
    address. Setting another address makes a new secret, and what waits is
    sent to the new address.
*   `--on failure` (the default) calls for a run that failed, timed out or was
    lost, and for a deployment that failed. `--on always` calls for every run
    that succeeded as well, and for every deployment that succeeded.
*   `--rotate-secret` makes a new secret at once; the old one stops being used
    for the calls made after it.
*   `--clear` removes the notification and deletes what waits to be sent.

### Which ends call

*   A run of a script or a document that **ends** calls once, with the same
    rules as mail: runs started by the API, a schedule, the space itself or a
    retry; not those of a deployment, a rollback or a refresh. A cancelled run
    calls for nobody. A run that will be tried again calls only for its last
    attempt.
*   **Every deployment** that succeeds or fails calls, including those that a
    followed source made and those that rebuilt an environment. A cancelled
    one does not. A deployment that a restart of the Hub found interrupted
    calls too, and so does one that the cleaning after a node was declared
    gone, or a newer deployment at its join, ends: the writer of that end
    adds the call, once.
*   A notification and mail are independent: a space may have both.

### When the owner changes

A space gets another owner when it moves into a [galaxy](./galaxies.md) or
out of one. That suspends its notification: its waiting calls are
deleted, nothing more is written, and `openseat notify` shows
`suspended: owner_changed`. The new owner sets an address again, which makes a
new secret and lifts the suspension, or clears it. Nothing else lifts it, and
that includes a rotation. `notify.suspended` is recorded. Rotating or testing
a suspended notification answers `409` `notify.suspended`; showing and
clearing it still work.

In a galaxy's space, an `owner` or `admin` of the galaxy sets the
notification. It stays when the person who set it leaves the galaxy.

## What the call is

```http
POST /hooks/abc HTTP/1.1
Host: alerts.example.com
Content-Type: application/json
User-Agent: OpenSeat-Hub/<release>
X-OpenSeat-Event: run.ended
X-OpenSeat-Delivery: 0193c2d0-...
X-OpenSeat-Signature: t=1765432100,v1=9b5c...
```

```json
{
  "event": "run.ended",
  "delivery": "0193c2d0-...",
  "occurred_at": "2026-12-11T07:00:05Z",
  "hub": "hub.example.com",
  "space": {"id": "...", "name": "nightly-load", "url": "https://nightly-load.apps.example.com/"},
  "run": {
    "id": "...", "state": "failed", "reason": "run.failed", "trigger": "schedule",
    "attempt": 1, "version": 4, "started_at": "...", "finished_at": "..."
  }
}
```

For `deployment.ended` the `run` field is a `deployment` field: its `id`, its
`state` (`succeeded` or `failed`), its error code, its `trigger`, the `version`
it made and, for a followed one, the `commit`. A `test` call has neither.

The body holds codes, ids and times only: never the title, the run's message,
its parameters, its log or its output. The address is the one the Hub made
from the space's name, never an alias or a custom domain.

### Checking the signature

`X-OpenSeat-Signature` is `t=<seconds>,v1=<hex>`: the HMAC-SHA-256, with the
signing secret as the key, of the text `<seconds>.<body>`, where `<body>` is
the exact bytes received. Compute it, compare it in constant time, and refuse
a call whose `t` is more than five minutes away from your clock. Each try
carries a new `t`, so a signature cannot be replayed for long.

```python
import hashlib, hmac, time

def verify(secret: str, header: str, body: bytes) -> bool:
    parts = dict(p.split("=", 1) for p in header.split(","))
    if abs(time.time() - int(parts["t"])) > 300:
        return False
    signed = parts["t"].encode() + b"." + body
    wanted = hmac.new(secret.encode(), signed, hashlib.sha256).hexdigest()
    return hmac.compare_digest(wanted, parts["v1"])
```

### Delivered at least once

The Hub sends, then records. A Hub that stops between the two, or loses its
lease, sends the call again: a receiver may get a call twice, and should drop
a second copy by `X-OpenSeat-Delivery`, which is the same for every try of one
call. Calls of one space arrive oldest first, one at a time.

## How the Hub sends

*   Any answer `2xx` is delivered. `429`, `5xx`, no connection, a refused TLS
    handshake and no answer within ten seconds leave the call to be tried
    again: the space waits 1 minute, then 5, then 30, then 2 hours between
    tries, or as long as a `Retry-After` says (at least 1 minute, at most 2 hours). While
    the space waits, only its oldest call is tried at each step.
*   Any other answer, a `3xx` too, gives the call up at once: no redirect is
    followed, since following one is how a public name reaches an internal
    one. The space waits as above.
*   A call is given up 24 hours after it was written, whatever the space's
    wait. `openseat notify` shows the last outcome and when it was, and how
    many calls were given up and dropped since the notification was set.
*   Ten seconds for the whole call; the answer's body is not read.
*   At most four calls at once for the whole Hub, each space one at a time.
    Spaces are taken by their oldest waiting call, the one that waited longest
    first. A space is *proven* when its receiver answered `2xx` at least once
    and the last tries did not fail; every other space is *failing*. Up to two
    of the four places go to failing spaces, so one that never answers never
    holds all four, and a failing space does not wait behind every proven one.
    One receiver that never answers therefore costs the Hub at most two calls
    of ten seconds per retry step.
*   A space holds at most 100 waiting calls, and 10 once its last call was
    given up with nothing delivered since; the spaces of one owner, an account
    or a galaxy, hold 1,000 together and the Hub 10,000. The oldest call is dropped to make room, so the
    newest end is kept. `notify.dropped` says so, once per space and hour.

`notifications.allow_hosts` is checked again when a call is made: a stored
address whose host is no longer listed is given up as `address_refused`.

### Events

| Event | When |
| --- | --- |
| `notify.set` | An address or `on` was set: host, `on`, the person. |
| `notify.secret_rotated` | The signing secret was replaced: the person. |
| `notify.cleared` | The notification was removed: the person. |
| `notify.suspended` | The space's owner changed: the earlier and the new owner. |
| `notify.failed` | Calls were given up, once per space and hour: how many at that first report (later ones in the hour are in the count `openseat notify` shows) and the last cause: a status code, `redirect`, `connect`, `timeout`, `tls`, `address_refused`, or `expired` for a call given up for its age. Never the address. |
| `notify.dropped` | Calls were dropped to make room, once per space and hour: how many at that first report and the cap, `space`, `dead_space`, `owner` or `hub`. |

## For operators

```toml
[notifications]
enabled = true
# When not empty, the only hosts a notification may be set to.
allow_hosts = ["alerts.example.com"]
# Hosts that may be called although they are, or resolve to, a private address.
allow_private_hosts = ["alerts.internal.example.com"]
```

The Hub calls with the same client as for integrations, with a list of its
own: a host in `integrations.allow_private_hosts` is not reachable by a
notification, and the refusal names `notifications.allow_private_hosts`. The
rules of [integrations.md](./integrations.md#the-hubs-calls-to-services)
apply: a name is judged by the address actually connected to, at every call
and not only when it is set, so a name that answers with a public address now
and a private one later is refused at the connection and its call given up
with `address_refused`; no redirect is followed; the system's authorities and
`integrations.ca_file` are trusted; `server.outbound_proxy` is used if set,
and then the proxy must refuse private addresses itself (`openseat-hub check`
warns).

*   **Split DNS.** A name that is public elsewhere may resolve to a private
    address on the Hub's network, and is then refused. List the host in
    `notifications.allow_private_hosts`.
*   The `notifications.*` keys must be the same on every node of a
    cluster: a node that differs is kept `joining` with `node.mismatch`.
*   The sender runs on the node that holds the `scheduler` lease, with the mail
    outbox. `openseat-hub rotate-keys` seals the address and the secret again
    with the new key like every sealed value.

## On the dashboard

A space's page has a Notifications part for collaborators and the owner (not for
a viewer): the host, what the notification is told, whether it is active, the
last delivery and the counts. The address and the secret are never shown. The
owner can clear the notification there: a review of the first strength (`notify_clear`,
see [reviews.md](reviews.md)) that names the space and the host, and does what
`openseat notify --clear` does, including the event `notify.cleared`. Setting
one, making a new secret and a test delivery are done with the command line,
which the part shows, because the dashboard never sees a secret. See
[dashboard.md](dashboard.md#notifications).

## A notification that starts a run

This release has no run hooks yet. When they come, a notification may point at
a run hook of the same Hub, to start one job when another ends. A run hook will
have the power of `space.runs.start:<space>` and no other: it starts runs in
its one space. It ignores the body, and its limits bound a loop of a space that
starts itself: sixty runs an hour at most per hook, and `concurrency`.

## API

| Request | Who | Answer |
| --- | --- | --- |
| `GET /api/v1/spaces/{name}/notify` | `space.settings.read` | `host`, `on`, `set_by`, `revision`, `suspended`, `last_outcome`, `last_outcome_at`, `given_up`, `dropped`; `last_outcome` is `delivered`, a status code, `redirect`, `connect`, `timeout`, `tls`, `address_refused` or `expired`; `404` `notify.not_set`. |
| `PUT /api/v1/spaces/{name}/notify` | `space.notifications.manage` | `If-Match` with the `revision` read, `0` when none is set; `{url, on}`; the settings and, when the secret is new, `secret`, once. `409` `conflict.revision` for a stale revision, `400` `notify.address_invalid`, `notify.host_not_allowed` or `notify.address_refused`. |
| `POST /api/v1/spaces/{name}/notify/rotate` | `space.notifications.manage` | The settings and the new `secret`, once. `404` `notify.not_set`; `409` `notify.suspended`. |
| `POST /api/v1/spaces/{name}/notify/test` | `space.notifications.manage` | `202`; one call of the kind `test` is queued. `404` `notify.not_set`; `409` `notify.suspended`. |
| `DELETE /api/v1/spaces/{name}/notify` | `space.notifications.manage` | `204`; the waiting calls are deleted. |
