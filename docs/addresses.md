# Addresses, the `host` mode, and one instance per user

This page covers three things that belong together: the addresses a space is
served at, the content mode that puts every space on one host, and running
one instance of an application for each user.

What was tested and what was not is stated at the [end](#what-was-tested).

## The addresses of a space

Every space has one address made from its name. An owner can give it up to
five more, called aliases. Where an address is served depends on
`content.mode` in `hub.toml`:

| Mode | The address made from the name | An alias |
| --- | --- | --- |
| `subdomain` | `https://<space>.<content.domain>/` | `https://<alias>.<content.domain>/` |
| `host` | `https://<content.host>/s/<space>/` | `https://<content.host>/<alias>/` |
| `same-origin` | `https://<hub host>/s/<space>/` | `https://<hub host>/s/<alias>/` |

The rules:

*   An alias follows the rule for space names: lower-case letters, digits and
    hyphens, at most 63 characters, starting with a letter.
*   An address belongs to one space at a time. An alias cannot be the name
    or an alias of another space, and no space can be created with a name
    that is an alias. When two people ask for the same alias at the same
    moment, one of them gets it; the other is refused with
    `conflict.address_taken`.
*   The reserved names `www`, `api`, `admin`, `hub` and `s` cannot be
    aliases.
*   A space may have five aliases. The operator changes that number with
    `limits.aliases_per_space`. One more is refused with
    `conflict.address_limit`.
*   Adding, removing and choosing the primary address need the `owner` role
    of the space, and a token needs the `deploy` scope.
*   Every address is under the access rules of its space. An alias is not a
    second way in.

### Commands

```console
$ openseat addresses list sales
ADDRESS  KIND       PRIMARY  URL
sales    generated  yes      https://sales.apps.example.com/
$ openseat addresses add sales shop
$ openseat addresses set-primary sales shop
$ openseat addresses set-primary sales sales
$ openseat addresses remove sales shop
```

| Command | What it does |
| --- | --- |
| `openseat addresses list [SPACE]` | Lists the addresses. Without a name it uses the space of `openseat.toml` in the current directory. |
| `openseat addresses add <SPACE> <ALIAS>` | Adds an alias. It serves at once. |
| `openseat addresses remove <SPACE> <ALIAS>` | Removes an alias. It stops serving at once: the address answers `404`, also for a browser that still has a session for it. The name is then free for any space. |
| `openseat addresses set-primary <SPACE> <ADDRESS> [--no-wait]` | Makes an alias the primary address. Give the space's own name as `<ADDRESS>` to return to the address made from the name. |

The address made from the name cannot be removed. The primary address cannot
be removed either: choose another primary address first. Deleting a space
removes all its addresses.

### The primary address

The primary address is the one the Hub shows for the space, in `openseat
status`, after `openseat deploy` and in the API, and the one an application
is told in `OPENSEAT_URL`. In `host` and `same-origin` mode it also decides
`OPENSEAT_BASE_PATH`.

Because the application is told its address when it starts, a new primary
address replaces the instances of the space, in the same way as a change of
settings: an instance with the new address must become ready before the old
ones are replaced. If it does not, the old primary address stays and the
command fails; the space keeps serving. The other addresses of the space
keep working all the time.

An application reached through an address that is not the primary one gets
the prefix of the address in use in `X-Forwarded-Prefix`. `OPENSEAT_URL` and
`OPENSEAT_BASE_PATH` name the primary address.

### Sessions in the browser

In `subdomain` mode each address is a host of its own, so a browser has a
separate content session for each. When a browser arrives without a session,
it is sent to the Hub and comes back to the address it asked for. A session
made for one address is not accepted at another address, also not at another
address of the same space.

A new alias works at once on the Hub that made it. So does a removal.

## The `host` mode

`content.mode = "host"` serves every space on one host under a path. It
needs one DNS name and one ordinary certificate for content, where
`subdomain` mode needs a wildcard record and a wildcard certificate.

```toml
[content]
mode = "host"
host = "apps.example-apps.com"
tls_cert = "/etc/openseat/apps.crt"
tls_key = "/etc/openseat/apps.key"
```

**Spaces are not protected from each other in this mode.** All spaces share
one browser origin. A page of one space can read and change, as the person
looking at it, every space that person may open, whether they visited it or
not. It can also set cookies for the whole host. Use `host` mode only where
every publisher is trusted with the viewers of every other publisher. The
Hub says so at every start, in `openseat-hub check` and in `openseat admin
status`.

The Hub itself stays protected. Its host is a different origin from the
content host, so a page of a space cannot read the Hub's pages or call its
API with the viewer's session, and the Hub refuses a state-changing request
that carries a cookie and comes from another origin
(`auth.origin_refused`).

`content.host` must differ from `server.hub_host`. Use a name that is not
under the Hub's host and that the Hub's host is not under.

What the Hub does in this mode:

*   A request for `/s/<space>/...` or `/<alias>/...` on the content host
    goes to the space. `/s/<space>` and `/<alias>` redirect to the address
    with the closing `/`. `/s/<alias>/` and `/<space>/` are not addresses
    and answer `404`. No space is served on the Hub's host.
*   A path with an encoded `/` (`%2f`), an encoded or plain `\`, or a `.` or
    `..` segment, written plainly or encoded, is refused with `400` before
    anything else looks at it.
*   The application is asked for the path without the prefix. It receives
    the prefix in the `X-Forwarded-Prefix` header, in `OPENSEAT_BASE_PATH`
    and as `{base_path}` in its launch command.
*   `.openseat/` directly under the prefix of an address is reserved for
    the Hub and is never forwarded to the application.
*   There is one content session for the host, in a cookie for the whole
    host. It says who the browser is. Whether that user may open a space is
    checked for each space on every request.
*   The routing cookie of a space has the path of the address in use.
*   `Set-Cookie` of an application: a `Path` outside the prefix gets the
    prefix put in front, and `Domain` is removed. `Service-Worker-Allowed`
    is removed. This keeps well-behaved applications apart. It does not
    stop a script in a page from setting any cookie for the host.
*   `Location` of an application: a redirect to a path of its own, such as
    `/login`, gets the prefix put in front. A redirect that already starts
    with the prefix, a relative one, and one to another site are not
    changed.

A content type that cannot run under a prefix says so in its definition,
and a deployment of it fails with `plan.mode_unsupported`. Every built-in
type runs under a prefix. See
[content-types.md](./content-types.md#routing).

Changing `content.mode` on a Hub in use changes the address of every space.
It needs a restart of the Hub. The instances are replaced, because their
`OPENSEAT_URL` changed, and every content session ends.

A client older than this release does not know the mode `host` and fails
when it reads the server's description. Use a client of this release.

## One instance per user

Some applications must know who their user is when they start: they open a
database connection as that user, or load that user's data into memory. For
them a space can run one instance for each user.

```toml
[capacity]
max_instances = 20
idle_timeout = "15m"

[session]
identity = "start"
```

With `identity = "start"`:

*   A user's first request starts an instance for that user. The instance
    gets `OPENSEAT_USER`, the user's name, and `OPENSEAT_GROUPS`, the names
    of their groups joined with commas, in its environment. The groups are
    those at the moment the instance starts. Nothing in the settings or in
    the content type can set these two variables.
*   The instance serves only that user. All their tabs and requests go to
    it. No other user's request ever reaches it. The binding is to the
    account, not to its name.
*   A browser sees the "starting" page while the instance starts. Other
    clients wait up to `wait_timeout`.
*   `slots_per_instance` is how many sessions that one user may have open,
    for a type that counts sessions, or how many of their requests may be in
    progress, for a type that counts requests.
*   `max_instances` is the number of users served at once. When it is
    reached, or the host budget is, and a new user arrives, the Hub stops
    the instance of a user who has nothing open, the one idle longest
    first, and starts one for the new user. When every instance is in use
    the new user gets the at-capacity page (`space.at_capacity`).
*   An instance whose user has had nothing open for `idle_timeout` is
    stopped. The next request of that user starts a new one.
*   When a user is disabled, or may no longer open the space, their
    instance is stopped and its connections are closed. This happens within
    `access.cache_ttl`.
*   After a restart of the Hub each user reaches the instance they had. No
    instance is replaced by the restart.
*   A request with no user cannot be served, because there is nobody to
    start an instance for.

The instances of one space run the same code as the same system user, as
they do without this setting. What keeps one user's data from another is
that the Hub sends each user only to their own instance. An application
that writes one user's data where another instance of the space can read it
is not stopped by the Hub.

Having something open means: for a type that counts sessions, an open
session; for a type that counts requests, a request in progress or an open
WebSocket.

### Changes while users are connected

A change of settings or secrets, a new version and a new primary address
are stored at once for such a space: nothing is started to try them first,
because an instance exists only for a user. A deployment to a space with no
user connected therefore succeeds without starting anything.

A user's instance is then replaced when that user next has nothing open.
Until then they keep the instance they have. `--force` on the command stops
all instances at once.

The change is first tried when the next user arrives. If the new instance
does not become ready, that user sees the error page, the event
`settings.new_spec_not_ready` is recorded for the space, and users with a
running instance keep it. The next request tries again. Instances that keep
failing count towards the crash back-off of the space, as with any other
space.

### Where it is refused

`identity = "start"` is refused with `settings.invalid`, or with
`plan.invalid_project_file` when it stands in `openseat.toml`:

*   on a space with `visibility = "public"`, and a space with
    `identity = "start"` cannot be made public;
*   on a script or a document;
*   with `min_instances` or `spare_slots` above 0, because there is no user
    to start an instance for ahead of time.

## What was tested

Tested with the real `openseat-hub` and `openseat` programs on the `process`
backend:

*   Aliases in `subdomain` mode: serving, the refusals, the limit, removal,
    the primary address and its return to the name, and that a content
    session of one address is refused at another
    (`crates/openseat-hub/tests/e2e_addresses.rs`).
*   `host` mode with FastAPI and Shiny for Python, the WebSocket of Shiny
    included, an alias, the cookie and `Location` rewriting, the refused
    paths, the reserved path, the warnings, and a rendered Quarto document
    whose files load under the prefix
    (`crates/openseat-hub/tests/e2e_host_mode.rs`).
*   `host` mode with Shiny for R and Plumber
    (`crates/openseat-hub/tests/e2e_r.rs`).
*   One instance per user with FastAPI: two users, a second tab, the limit
    and making room, idle stop, a disabled user, a restart of the Hub, and a
    change of settings while a WebSocket is open
    (`crates/openseat-hub/tests/e2e_per_user.rs`).

Tested on the `systemd` backend with the real helper (a host test in
`crates/openseat-hub/tests/e2e_systemd.rs`): two users are served from two
sandboxed units, each told its user, and after a restart of the Hub each
user reaches the unit they had.

Not tested:

*   `host` mode was not driven by a real browser. The tests send the
    requests a browser would send.
*   `host` mode over TLS with a real certificate. The tests use plain HTTP.
*   Streamlit in `host` mode. It works under a prefix in `same-origin`
    mode, and the proxy treats the two alike, but it was not tried.
*   One instance per user with a type that counts sessions, such as Shiny,
    against the real programs. The dispatcher's own tests cover it with a
    fake backend.
*   More than one Hub process. An alias made on one node would reach
    another only after `access.cache_ttl`; this release runs one node.
