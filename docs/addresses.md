# Addresses, the `host` mode, and one instance per user

This page covers three things that belong together: the addresses a space is
served at, the content mode that puts every space on one host, and running
one instance of an application for each user.

What was tested and what was not is stated at the [end](#what-was-tested).

## The addresses of a space

Every space has one address made from its name. An owner can give it up to
five more, called aliases. Where the operator allows it, a space can also
have custom domains, host names of its own such as `sales.apps.example.com`,
served at their root in `subdomain` and `host` mode; they are described in
[custom-domains.md](./custom-domains.md). Where an address is served depends
on `content.mode` in `hub.toml`:

| Mode | The address made from the name | An alias |
| --- | --- | --- |
| `subdomain` | `https://<space>.<content.domain>/` | `https://<alias>.<content.domain>/` |
| `host` | `https://<content.host>/s/<space>/` | `https://<content.host>/<alias>/` |
| `same-origin` | `https://<hub host>/s/<space>/` | `https://<hub host>/s/<alias>/` |

In `host` mode, a space with a custom domain is no longer served on the
content host: its paths there answer `404`.

The rules:

*   An alias follows the rule for space names: lower-case letters, digits and
    hyphens, at most 63 characters, starting with a letter.
*   An alias, and the name of a new space, cannot have `--` as its third
    and fourth characters, as in `xn--80ak6aa92e`. That is the form of an
    encoded international host name, which a browser may show in another
    script, so such an address could be made to look like another one. The
    request is refused with `request.invalid`. A space that already has
    such a name keeps it.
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
*   Adding, removing and choosing the primary address need
    `space.addresses.manage` in the space; a token's scope `deploy` covers
    it. Listing them needs `space.access.read`, which the scope `read`
    covers. The space's owner holds both (DB-35).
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
| `openseat addresses remove <SPACE> <ALIAS>` | Removes an alias. It stops serving at once: the address answers `404`, also for a browser that still has a session for it, and the WebSockets opened through it are closed. The name is then free for any space. |
| `openseat addresses set-primary <SPACE> <ADDRESS> [--no-wait]` | Makes an alias the primary address. Give the space's own name as `<ADDRESS>` to return to the address made from the name. |

The address made from the name cannot be removed. The primary address cannot
be removed either: choose another primary address first. Deleting a space
removes all its addresses.

There is no waiting time before a removed alias can be given to another
space. A browser that visited the alias keeps what it stored for it:
bookmarks, the cookies the earlier application set, and in `subdomain` mode
everything else the browser keeps for a host, such as local storage and a
registered service worker. The next holder of the alias receives those
cookies and can read that storage, and a service worker of the earlier
holder runs until the browser replaces it. The Hub's own content session
for the address is not handed over: a session made for the removed alias
is not accepted at the new one.
Do not reuse an alias of a space whose application kept secrets in the
browser for a space of another publisher.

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
address of the same space: there it counts as no session, and the browser
goes through the same flow for that address (an API client is answered
`401`).

A new alias works at once on the Hub that made it. So does a removal.

In every mode a path whose first segment inside the space is empty, such as
`//example.org/x` on a space's host or `/s/sales//example.org/x` under a
prefix, answers `404` and is not forwarded. An application that adds a
closing `/` by redirect would otherwise send the browser to the other host.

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
*   `.openseat/` directly under the prefix of an address, and `/.openseat/`
    at the root of the content host, are reserved for the Hub and are never
    forwarded to an application.
*   There is one content session for the host, in a cookie for the whole
    host. It says who the browser is. Whether that user may open a space is
    checked for each space on every request.
*   A browser without a content session is sent to the Hub. Once the user
    is signed in there, the Hub shows a page with one button, "Continue".
    The button sends a form to `/.openseat/callback` on the content host,
    which sets the session cookie and redirects to the page asked for. The
    button is needed once for each content session, not for each space. The
    reason for this step is in
    [How the content session is made](#how-the-content-session-is-made).
*   The routing cookie of a space has the path of the address in use.
*   `Set-Cookie` of an application: a `Path` outside the prefix gets the
    prefix put in front, and `Domain` is removed. A cookie whose name
    begins with `__Host-` is left out, because a browser accepts such a
    cookie only for the whole host; the Hub's log says so once for each
    space. Name the cookie differently, for example with `__Secure-`.
*   `Service-Worker-Allowed` and `Clear-Site-Data` of an application are
    removed. The first would let a space put a worker over other spaces,
    the second would delete the cookies and the storage of every space.
*   A header of an application that names a path of its own, such as
    `/login`, gets the prefix put in front. The headers are `Location`,
    `Content-Location`, the address in `Refresh`, and the targets in
    `Link`. A value that already starts with the prefix in use, a relative
    one, and one to another site are not changed. Through an alias, a path
    that starts with the space's own address `/s/<space>` is written with
    the alias instead, so that it does not come out as
    `/<alias>/s/<space>/...`; a path that starts with another alias of the
    space is not known to be the space's and gets the prefix like any
    other path. Nothing in a body is changed.

These rules keep well-behaved applications apart. They do not stop a script
in a page: see the next section.

### What a publisher can do to a viewer

All spaces share one origin, and no header of the Hub changes that. A
script in a page of one space, run in the browser of a viewer, can:

*   send requests to every space that viewer may open and read the answers,
    and so act as the viewer there for as long as the page is open, and
    longer with a service worker under the space's own prefix;
*   read and change what other spaces keep in local storage and in cookies
    that are not `HttpOnly`;
*   set a cookie for the whole host or for another space's path from
    script. The rewriting of `Set-Cookie` covers headers only. An
    application must not take a cookie's presence as proof of where it came
    from;
*   delete cookies and storage of the host from script.

What it cannot do: read the content session cookie, which is `HttpOnly`;
get a content session it could use outside the viewer's browser, as the
next section explains; reach the Hub's pages or API as the viewer; or reach
an instance of another user of a space with one instance per user from
anywhere but that user's browser.

### How the content session is made

In `subdomain` mode the Hub hands the browser a one-time code in the address
of a redirect to the space's host, and the space's host exchanges it for a
session. The session is good for that one address, so a publisher gains
nothing by getting hold of a code for an address of their own space.

In `host` mode the session is good at every space of the host, and the
content host is an origin that publishers' pages run on. A code in an
address there could be read by such a page: by a service worker over the
address, or from the error page a browser shows at that address when the
request is made to fail before it reaches the Hub, which cookies of a
sufficient size do. A publisher could start a flow on a machine of their
own, send a viewer's browser to the Hub with that flow's state, read the
code the Hub issues for the viewer, and exchange it on their own machine
for the viewer's session. The Hub cannot tell that flow from one the
viewer's browser started, because nothing the content host could mark the
browser with is out of a publisher's reach.

So in `host` mode the code is never in an address:

*   The Hub's page holds the code in a form and the viewer sends it with
    the button. The page is on the Hub's origin, which pages of the content
    host cannot read. It cannot be framed (`X-Frame-Options: DENY`, and
    `frame-ancestors 'none'`), and
    `Cross-Origin-Opener-Policy: same-origin` cuts it off from a window
    that opened it. It runs no script, which is why there is a button.
*   The form goes to `/.openseat/callback` at the root of the content host.
    No space's prefix covers the root, and `Service-Worker-Allowed` is
    removed from every application's answer, so no worker of a space sees
    the request. A page cannot read the body of a navigation.
*   The content host takes the form only when the browser says it comes
    from the Hub's origin (the `Origin` header). No page of a space can make
    a browser deliver a code, so a publisher cannot sign a viewer in as
    somebody else either.
*   The code works once, for one minute. It is used up by the first
    request that presents it, whatever else is wrong with that request.
*   Every outcome of the callback is a redirect: to the page asked for, or
    to `/.openseat/refused`, a page that says the sign-in did not complete.
    No page is shown at an address or after a request that carried a code.
*   The space and the address come from the state, which the Hub signed
    when the flow began. The page the browser returns to is a path under
    that address.
*   The session reaches the browser in an `HttpOnly` cookie and is removed
    from every request before it goes to an application.

In this mode the content host sets no state cookie when a flow begins: a
browser does not send such a cookie with a form from another site, and on
this host a publisher's script could set it anyway. In `subdomain` and
`same-origin` mode the callback also always answers with a redirect, a
state that does not match the browser's cookie uses the code up, and the
refusal is shown at `<address>/.openseat/refused`.

Someone who holds a code and its state could exchange them without a
browser; the `Origin` header is no secret. The protection is that a code
never leaves the Hub's page and the request to the content host.

A content type that cannot run under a prefix says so in its definition,
and a deployment of it fails with `plan.mode_unsupported`. Every built-in
type runs under a prefix. See
[the prefix in a header](./content-type-authoring.md#routingbase_path_header---the-prefix-in-a-header).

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
*   Each request carries the identity token `X-OpenSeat-Identity`, as with
    `identity = "header"`, but not `X-OpenSeat-User` or
    `X-OpenSeat-Groups`. An application presents the token on its Hub
    socket to ask for the viewer's token from an integration; the bound
    user is no substitute for it, because the instance outlives the
    user's sessions ([hub-socket.md](./hub-socket.md)).
*   A browser sees the "starting" page while the instance starts. Other
    clients wait up to `wait_timeout`.
*   `slots_per_instance` is how many sessions that one user may have open,
    for a type that counts sessions, or how many of their requests may be in
    progress, for a type that counts requests.
*   `max_instances` is the number of users served at once. When it is
    reached, or the host budget is, and a new user arrives, the Hub stops
    the instance of a user who has nothing open and was last served at
    least 30 seconds ago, the one idle longest first, and starts one for
    the new user. The 30 seconds are fixed. They keep a user who is between
    two requests, or whose instance has just started, from losing it to
    the next arrival. When no instance can be stopped the new user gets the
    at-capacity page (`space.at_capacity`).
*   `wait_limit` is counted for each user: the requests one user has
    waiting do not use up the places of another.
*   An instance whose user has had nothing open for `idle_timeout` is
    stopped. The next request of that user starts a new one.
*   When a user is disabled, or may no longer open the space, their
    instance is stopped and its connections are closed. The Hub looks at
    the database for this twice within `access.cache_ttl` and at least
    every 15 seconds, so it happens within half of `access.cache_ttl`,
    whoever made the change. The user's next request is refused and does
    not start another instance.
*   Once an instance of the current version and settings has become ready
    for somebody, crashes are counted for each user: a user whose own
    instance crashes `dispatch.crash_threshold` times within
    `dispatch.crash_window` gets `space.crash_loop`, and one start is tried
    for them after a growing pause. Other users are started for as before.
    Until an instance has become ready, crashes count for the space.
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
failing before any has become ready count towards the crash back-off of the
space, as with any other space.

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
    paths, the reserved path, the warnings, a rendered Quarto document
    whose files load under the prefix, and the attempt of a publisher to
    get a viewer's code or to use one outside the viewer's browser
    (`crates/openseat-hub/tests/e2e_host_mode.rs`).
*   `host` mode with Shiny for R and Plumber
    (`crates/openseat-hub/tests/e2e_r.rs`).
*   `host` mode in a headless Chromium, against a Hub that serves TLS with
    a certificate the test makes (the browser is told to accept it)
    (`crates/openseat-hub/tests/e2e_browser_host_mode.rs`):
    *   A viewer without a session opens a private space, is sent to the
        Hub, signs in, presses "Continue", and lands on the page asked
        for. The browser sent the form with the Hub's origin in `Origin`,
        and the code was in no address it visited. An alias works the same
        way from a browser without a session.
    *   Under the prefix: every file the Shiny for Python page loads, its
        WebSocket, a Streamlit page and its WebSocket, and a redirect by a
        path of the application's own.
    *   The cookies as the browser keeps them: the content session is
        `__Host-openseat_content`, `HttpOnly`, `Secure`, `SameSite=Lax`,
        for the whole content host, and no script sees it; the sign-in
        cookie on the Hub's host is `__Host-openseat_session`, `HttpOnly`
        and `Secure`; a space's routing cookie has the
        `__Secure-` prefix and the path of the address; an application's
        cookies get the path of the address they were set through, and no
        `Domain`.
    *   The attack of [How the content session is made](#how-the-content-session-is-made):
        a page of another space, open in the viewer's browser, opens the
        Hub's hand-over page for a flow the publisher started. The browser
        lets the page read neither the window's address nor its document,
        and the opener sees the window as closed
        (`Cross-Origin-Opener-Policy`); a `fetch` of the page fails, with
        and without CORS; a frame of it is refused (`frame-ancestors
        'none'`). The viewer's code, posted to `/.openseat/callback` by a
        form of that page, carries the content host's origin and is
        refused; it is used up by that, so the Hub's own button then fails
        too, and the browser's content session stays the one it had.
*   One instance per user with FastAPI: two users, a second tab, the limit
    and making room, idle stop, a disabled user, a restart of the Hub, and a
    change of settings while a WebSocket is open
    (`crates/openseat-hub/tests/e2e_per_user.rs`).

Tested on the `systemd` backend with the real helper (a host test in
`crates/openseat-hub/tests/e2e_systemd.rs`): two users are served from two
sandboxed units, each told its user, and after a restart of the Hub each
user reaches the unit they had.

Tested inside the Hub's parts, without the real programs: the rewriting of
`Content-Location`, `Refresh` and `Link`, the `__Host-` cookie and
`Clear-Site-Data`, the closing of WebSockets when an alias is removed
(`crates/openseat-proxy/tests/host_mode.rs`), and the three per-user rules
on waiting, crashes and making room
(`crates/openseat-dispatch/tests/per_user.rs`).

Not tested:

*   `host` mode in a browser other than Chromium. Firefox and Safari were
    not tried; what is above rests on their documented behaviour for them.
*   `host` mode over TLS with a certificate of a real authority. The
    browser test uses one the test makes, and tells the browser to accept
    it.
*   A service worker of a space trying to see the callback, and the
    error page a browser shows for a request made to fail with large
    cookies (both in [How the content session is made](#how-the-content-session-is-made)).
    The code is not in an address any more, so neither is a way to it,
    but neither was tried in a browser.
*   One instance per user with a type that counts sessions, such as Shiny,
    against the real programs. The dispatcher's own tests cover it with a
    fake backend.
*   More than one Hub process. An alias made on one node would reach
    another only after `access.cache_ttl`; the cluster tests did not try
    it.

## Changes on the Hub's own pages

This holds whether or not the dashboard is on. A request that changes
something on the Hub's host (any method but `GET`, `HEAD` and `OPTIONS`) is
refused with `auth.origin_refused` when its `Origin` header is not the Hub's
own, and also when it carries `Sec-Fetch-Site` with any value but
`same-origin`; a browser sets that header and a script cannot change it. A
request without `Sec-Fetch-Site`, such as the CLI's, is judged by `Origin`
alone. Two kinds of request are exempt: a call with a token and no cookie,
and the post of a SAML provider to its response address, which is bound by
the response's signature and the sign-in's own cookie. No `GET` of the
Hub's pages changes a setting, password, token, access rule or grant.

