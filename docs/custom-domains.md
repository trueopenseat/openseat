# Custom domains

A custom domain is a host name of its own for a space, such as
`sales.apps.example.com`. The space is served at the root of that name, in
`subdomain` mode and in `host` mode. It is an address of the kind `domain`,
beside the address made from the space's name and its aliases
([addresses.md](./addresses.md)).

What was tested and what was not is stated at the [end](#what-was-tested).

## Configuration

The keys, in `hub.toml`:

| Key | Default | Meaning |
| --- | --- | --- |
| `content.custom_domains` | `"off"` | `"off"`: no custom domains. `"admin"`: only who holds `server.domains.attach` (an administrator does) attaches them, any name. A list of suffixes, such as `["apps.example.com"]`: the owner of a space attaches names under them. |
| `content.certificates` | `[]` | Certificates for custom domains, as `[{ cert = "/path/cert.pem", key = "/path/key.pem" }]`. Read at start. |
| `content.tls_terminated_upstream` | `false` | `true` when a proxy in front of the Hub ends TLS for custom domains. |
| `content.reserved_labels` | `www`, `mail`, `login`, `auth`, `sso`, `api`, `admin`, `hub` | First labels an owner cannot attach under a suffix. |
| `limits.domains_per_space` | `3` | The most custom domains one space may have. |

The Hub refuses to start when:

*   custom domains are on in `same-origin` mode;
*   the suffix list is empty, or a suffix is not a domain with at least two
    labels in lower case;
*   a suffix is the Hub host or a name under it, or the content domain, the
    content host, or a name under them;
*   a reserved label is not a single label;
*   a certificate path is not absolute;
*   `content.certificates` is set and the Hub serves no TLS itself
    (`server.tls_cert`);
*   `content.tls_terminated_upstream` is `true` and
    `server.trusted_proxies` is empty.

### Keep a suffix for the Hub alone

A page at `sales.example.com` can set cookies for all of `example.com`, and
the Hub cannot prevent that. List a suffix that is used for nothing else,
such as `apps.example.com`, or better a separate registered domain.
`openseat-hub check` and the Hub at start warn when the Hub host, the
content domain or the content host is under a listed suffix.

## Attaching a domain

```bash
openseat addresses add sales-report sales.apps.example.com --domain
openseat addresses set-primary sales-report sales.apps.example.com
```

The API: `POST /api/v1/spaces/<name>/addresses` with
`{"value": "sales.apps.example.com", "kind": "domain"}`. Without `kind`, the
value is an alias, as before.

The rules:

*   The name is a host name in lower case, in its ASCII form, without
    wildcards, with at least two labels, at most 253 characters. A label
    has letters, digits and `-`, and does not begin or end with `-`; the
    last label is not all digits. Otherwise: `address.invalid_domain`
    (400).
*   It is not the Hub host or a name under it, not the content host, and
    not the content domain or a name under it: `address.invalid_domain`
    (400). For a name under the content domain, use an alias.
*   It is not a parent of the Hub host, of the content domain or of the
    content host, such as `example.com` when the Hub is `hub.example.com`:
    a page there could set cookies that browsers send to the Hub or to
    every space. `address.invalid_domain` (400), also for an
    administrator.
*   Under `"off"`: refused with `address.domain_not_allowed` (403).
*   Under `"admin"`: the caller needs `server.domains.attach` as well as
    `space.addresses.manage` in the space, or `address.domain_not_allowed`
    (403).
*   Under a suffix list: the caller needs the `owner` role on the space.
    The name must be under a listed suffix, at a label boundary; a suffix
    itself cannot be attached. Its first label must not be reserved. Both
    refusals are `address.domain_not_allowed` (403). The suffixes and the
    reserved labels apply to administrators too.
*   A name is an address of one space at a time:
    `conflict.address_taken` (409).
*   A space has at most `limits.domains_per_space` domains; one more is
    `conflict.address_limit` (409). Aliases are counted apart.
*   The token needs the `deploy` scope.

Attaching and removing are the events `space.address_added` and
`space.address_removed`, which name the caller, the address and its kind.

`openseat addresses list` shows a domain with its certificate state: `yes`,
or `no certificate`. In the API, a domain has `"certificate": true` or
`false`; the other addresses have no such field.

## When a domain is served

Whether a domain can be served is worked out from the certificates read at
start. It is not stored.

| Situation | Behaviour |
| --- | --- |
| A listed certificate covers the name | The space is served there, over TLS. |
| None does, and `tls_terminated_upstream` is `false` | A TLS client asking for the name gets no certificate: the handshake fails. The domain shows `no certificate`. |
| `tls_terminated_upstream` is `true` | Every attached domain is served, for requests from a peer in `server.trusted_proxies`. The space is found from `Host` (or `X-Forwarded-Host`). The operator answers for the certificates. A request for a domain from any other peer is answered `421`. |

A certificate is used for the DNS names in its subject alternative names.
For a server name, the listener takes a certificate with that exact name
first, then one with a wildcard that covers it. A wildcard covers one label:
`*.apps.example.com` covers `sales.apps.example.com`, not
`apps.example.com` and not `a.b.apps.example.com`.

A listed certificate that is missing, cannot be read, has a key that is not
its own, or names no host, is reported in the log at start and by
`openseat-hub check`. The Hub starts; the domains only that certificate
covered are not served. Adding a certificate takes a restart of the Hub, as
for the Hub's own certificate. Instances keep running through a restart.

With custom domains on and TLS on the listener, a server name that is not
the Hub host, not a content name and not covered by a listed certificate
gets no certificate. With custom domains off, the listener behaves as
before: such a name gets the Hub's certificate. The content names (the
names under the content domain, or the content host) get
`content.tls_cert`, or the Hub's certificate when there is none, as before:
one `server.tls_cert` that covers the Hub and `*.<content domain>` keeps
serving every space.

**`Host` and the server name.** On a TLS connection, a request whose `Host`
differs from the server name of the handshake is answered `421`, for every
host. A connection made for one space's name cannot be used to reach
another. Connections from a peer in `server.trusted_proxies` are not held
to this rule, because a proxy sends many names over one connection.

A request for a name that is no space's address, or no longer one, is
answered `421`. The Hub does not look at DNS: a name that still points at
the Hub after its address was removed reaches no space.

The URL of a domain (its `OPENSEAT_URL`, the `url` the API shows, and
where the content-session flow sends the browser back) has the scheme of
the other addresses. There is no setting of its own for the port; it
follows the public port of the Hub's other addresses, which comes from
`server.listen`:

| The Hub | The port of a domain's URL |
| --- | --- |
| Ends TLS itself (`server.tls_cert`) on port 443 | none: `https://sales.apps.example.com/` |
| Ends TLS itself on another port, such as 8443 | that port: `https://sales.apps.example.com:8443/`, as for the Hub and the content addresses |
| Serves plain HTTP behind a proxy | none: the proxy's port is taken to be the default, as for the Hub |
| `content.tls_terminated_upstream = true` | none, whatever `server.listen` says: the proxy in front serves the domain on the default port of `https` |

So a proxy in front that ends TLS for domains has to listen on port 443
for them. A Hub that ends TLS itself on another port serves its domains
on that port; to serve them on 443, listen on 443, or put a proxy in front
and set `content.tls_terminated_upstream`.

## Sessions and origins

A custom domain is a browser origin of its own.

*   A viewer arriving without a content session is sent to the Hub and
    comes back to the domain. The code comes back in a redirect to
    `/.openseat/callback` at the domain, also in `host` mode.
*   The content session made there belongs to the space and that address,
    in both content modes. It is not taken at another address of the space:
    there it counts as no session, and the visitor goes through the
    content-session flow for that address.
    In `host` mode, the content session of the content host is not taken at
    the domain.
*   The cookies there carry the `__Host-` prefix and the path `/`.
*   A domain that is removed from one space and attached to another keeps
    the browser's cookies: browsers know the host, not the space. The
    cookies the earlier application set there are sent to the new one,
    and nothing on the Hub can remove them. The Hub's own content session
    is not taken, because it is bound to the address the earlier space
    had, and the visitor signs in again. Before moving a domain, consider
    what the earlier application kept in cookies; the new application
    should not trust cookies it did not set.
*   A state-changing request or a WebSocket from a page of another address
    of the same space is accepted when that address can be served: the
    space's own origins are its addresses that can be served. A domain with
    no certificate is not one of them.

## In `host` mode

A space with a custom domain attached is not served under `/s/<space>/` or
at its alias paths on the content host. Requests there are answered `404`
with `request.not_found`. This holds whether or not the domain can be
served now, so a lost certificate makes the space unreachable, never shared.
WebSockets open at `/s/<space>/` or at its alias paths are closed when the
first domain is attached. Once the last domain is removed, the space is
served on the content host again.

Attaching the first domain makes it the primary address, since the address
made from the name no longer answers. The instances are replaced with the
new `OPENSEAT_URL`, and the answer comes when that is done. If the new
instance does not become ready, the domain stays attached and the old
primary address stays primary. Before it attaches the first domain, `openseat
addresses add --domain` says both things.

The primary address can still be set back to the space's name. The space is
then not reachable at its primary address until the domain is removed.

## Older clients and older Hubs

A client older than custom domains adds aliases as before. It cannot list
the addresses of a space that has a custom domain, because it does not know
the kind `domain`: `openseat addresses list` fails for that space. Use a
client of this release.

From this release on, a client reads an address of a kind it does not know
instead of failing: `openseat addresses list` shows the kind by the word
the server sent, and `--json` gives it back as it came. The next new kind
does not break this client.

A Hub of stage 2a does not know the kind `domain` either: it fails on a
space that has one. The way back to stage 2a is the backup taken before
the upgrade ([upgrade.md](./upgrade.md#if-the-upgrade-fails)), and a Hub of
stage 2a refuses the database of this release in any case. If the
database is to be kept in another way, remove every custom domain first
(`openseat addresses remove <space> <domain>`, after setting the primary
address back to the space's name).

## What was tested

With the real `openseat-hub` and `openseat` programs on the `process`
backend (`crates/openseat-hub/tests/e2e_domains.rs`):

*   The rules of a suffix list, `"admin"` and `"off"`, with the exact
    status and code of every refusal (among them a name under the suffix
    but not at a label boundary, a name under no suffix, a name under the
    Hub host, the content host, and a name under the content domain); the
    limit of three; the events with the caller; the address list from the
    CLI.
*   A Hub with TLS and certificates the test makes: the choice of the
    certificate by server name, exact before wildcard; no certificate for
    a name none covers; `421` when `Host` differs from the server name, for
    a name that is no address, and for a removed one; a missing listed
    certificate reported in the log and by `check`, with the Hub started.
*   A deployed FastAPI fixture at a domain over TLS: the connection
    presents the listed certificate, and the fixture answers at the root.
*   One `server.tls_cert` for the Hub and `*.<content domain>`, with
    custom domains on: a space's name under the content domain completes
    the handshake.
*   A Hub behind a proxy that ends TLS: a domain served to the trusted peer
    and refused (`421`) to another; the content-session flow at the domain,
    with `__Host-` cookies; the domain's session presented at the space's
    other address, over HTTPS, sent to sign in.
*   `host` mode: the `404` on the content host, also over TLS for a domain
    no certificate covers; the first domain made primary, the CLI's
    notice, and the flow at the domain; the content host refused as an own
    origin at the domain, for a request and for a WebSocket; WebSockets of
    a deployed fixture at `/s/<space>/` and at an alias path closed when
    the first domain is attached, and new ones kept once it is removed.
*   The warning of `check` when a suffix is the Hub host's.

Most spaces in these tests are never deployed: a request that reaches the
space is answered `space.not_deployed`. The tests that deploy a fixture
need a network that reaches `pypi.org`. The proxy's own tests
(`crates/openseat-proxy/tests/domains.rs`) cover serving at the root of a
domain and the origin rule with a stub upstream. Not tested: a real browser
at a custom domain, and a real proxy in front of the Hub.
