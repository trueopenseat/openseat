# Integrations

An integration is an OAuth 2.0 client of one external service, registered
on the Hub by an administrator. Users connect their own account at the
service to it on the Hub's account page. A connection is used for two
things: deploying a space from a Git repository on GitHub or GitLab
([deploy-from-git.md](deploy-from-git.md)), and handing a token to a
space's code over the Hub socket ([hub-socket.md](hub-socket.md)).

## Templates

| Template | Service | What the administrator gives |
| --- | --- | --- |
| `github` | A GitHub OAuth App (not a GitHub App) | `client_id`, the client secret, scopes such as `repo` |
| `gitlab` | GitLab.com or a GitLab server | `base_url`, such as `https://gitlab.example.com`; `client_id`, the client secret, scopes such as `read_api` |
| `oauth2` | Any OAuth 2.0 service | `authorize_url`, `token_url`, `userinfo_url` (for kind `user`), optionally `revoke_url`, `account_id_field` (default `sub`) and `account_name_field` (default `preferred_username`) |

Kind `user` (the default) is connected to by users. Kind `service` is only
for the `oauth2` template: the Hub gets a token with the client-credentials
grant when one is needed, keeps it in memory until shortly before it ends,
and never stores it.

## Registering one

At the service, register an OAuth client whose redirect address is
`https://<hub host>/auth/integrations/<name>/callback`. Then, with the client
secret in a file (it is never typed on a command line):

```bash
openseat admin integrations create github --template github \
    --display-name GitHub --client-id Iv1.0123 \
    --client-secret-file ./github-secret --scope repo
```

The command prints the redirect address. Other commands:

| Command | Meaning |
| --- | --- |
| `admin integrations list` | The integrations, with how many users are connected. |
| `admin integrations show <NAME>` | One integration and its redirect address. |
| `admin integrations update <NAME> [--display-name <TEXT>] [--client-secret-file <FILE>] [--scope <SCOPE>]... [--no-scopes]` | Change the display name, the client secret or the scopes. New scopes set every connection to `reconnect_needed`: each user connects again. The client id, template and addresses cannot be changed: remove the integration and create a new one. |
| `admin integrations delete <NAME> [--yes]` | Remove it, with every connection to it and every space source that uses it. The service is asked to revoke each connection's tokens. |
| `admin integrations disconnect <USER> <INTEGRATION>` | Remove a user's connection. |

The secret is stored encrypted with the Hub's secret keys and is never
returned by the API or shown by the CLI.

## Connecting

A user opens the account page, `https://<hub host>/auth/account`, signed
in, and chooses **Connect**. `openseat integrations connect <NAME>` prints
that address. The browser goes to the service, the user agrees there, and
comes back to a page that names both accounts, the Hub account and the
account at the service, and the scopes the service granted. Nothing is
stored until the user chooses **Confirm**: a link someone else made cannot
tie a Hub account to their account at the service.

*   The connection flow lasts ten minutes and belongs to the sign-in session
    that started it.
*   A user may have three connections waiting for confirmation, counting
    those whose code is being exchanged. Declining, or letting ten minutes
    pass, discards the tokens and asks the service to revoke them. So does a
    flow that fails after the tokens were obtained, for example when two
    confirmations of one user meet. A restart of the Hub discards them too.
*   Connecting again replaces the connection, also with another account at
    the service.
*   `openseat integrations list` shows the integrations and your
    connections; `openseat integrations disconnect <NAME>` removes yours and
    asks the service to revoke its tokens. The account page has the same
    button.

A connection's state is `ok`, `reconnect_needed` (the administrator changed
the scopes) or `broken` (the service refused to renew the token). In the
last two the user connects again. A renewal that was under way when the
scopes changed stores nothing.

Deleting a user removes the user's connections and asks the services to
revoke their tokens.

## Tokens

The access and refresh tokens are encrypted, each bound to its row and
column: a value copied to another row does not decrypt. When a token that
ends within a minute is needed, the Hub renews it first, one renewal at a
time per connection, and stores the result only if the connection was not
replaced meanwhile. A token is renewed only when the service gave both a
refresh token and an end time. A renewal answered without a new refresh
token keeps the one stored. An end time the service gives out of range (less
than 0, or more than ten years) is kept in range. If the service refuses the
renewal, the connection becomes `broken`.

No token or client secret appears in the Hub's log, its events, its
telemetry, the API's answers or its error messages. The one place the Hub
hands a token out is a space's Hub socket, to a space the integration is
attached to: a viewer's token after the viewer agreed on the consent page,
the integration's own token, or a job owner's token. See
[hub-socket.md](./hub-socket.md), which also describes consent and how to
withdraw it.

A space that a [galaxy](./galaxies.md) owns uses integrations for its viewers
and those of the service itself. It never gets the token of an owner, because
a galaxy has no account at a service. Its scheduled jobs use a `service`
integration or a [secret](./project-file.md) of the space. Who attaches what is
in [hub-socket.md](./hub-socket.md#attaching-an-integration), and when a viewer
is asked again in
[In a galaxy's space](./hub-socket.md#in-a-galaxys-space).

## On a test installation

A Hub with an *unprotected* backend holds no integration, connection or
secret, and hands out no token. (A [value the Hub
made](troubleshooting.md#safeguardsbackend_unprotected) for a space is not
counted as a secret here.) A backend is unprotected when content on
it could read what the Hub's user reads: the testing-only `process`
backend always, and a `systemd` backend whose probe found
`distinct_identity` missing or partial, or `fs_isolation` missing. The
container image runs on `process`, so it cannot try integrations.

While a backend is unprotected, creating an integration, replacing its
client secret, connecting an account (at each of its steps, before
anything is stored) and every token request at a Hub socket (a viewer's,
a service's, an owner's, and an owner's in a variant's run) are refused
with `409`
[`safeguards.backend_unprotected`](troubleshooting.md#safeguardsbackend_unprotected).
Deleting an integration or a connection stays allowed. The rule is the
Hub's, not the space's: content on the unprotected backend can reach any
unit's Hub socket and the database, so spaces on other backends are
refused too. `openseat integrations status` and `openseat admin status`
show which backend is unprotected.

The reason is simple: content there runs as the Hub's user, or can act
as it, so it could read the sealed tokens and the key that unseals them.
A refusal at the moment of asking keeps a person from storing what would
make the Hub refuse to start later (C67).

An operator trying integrations on their own machine sets
`[safeguards] allow_unprotected = true`, which is accepted only with a
loopback `server.listen` and `server.hub_host = "localhost"`. With it,
every publisher gets every external token. Every start logs a warning.

`openseat-hub rotate-keys`, run while the Hub is stopped, adds a secret key
and encrypts every stored secret and every value the Hub made for a space again
under it. The secrets are space secrets, client secrets, connection tokens, and
those of push hooks and notifications. What does not decrypt is left as it is
and named, and the command then ends with an error; the users of such tokens
connect again.

## The Hub's calls to services

| Rule | Detail |
| --- | --- |
| HTTPS only | An address with another scheme is refused when the integration is created. |
| Where | Only the hosts the template or the integration names, and the download hosts of [deploy-from-git.md](deploy-from-git.md). |
| Private addresses | A host that is, or resolves to, a loopback, link-local, private, shared (`100.64.0.0/10`), benchmarking (`198.18.0.0/15`), protocol (`192.0.0.0/24`), reserved (`240.0.0.0/4`), documentation, multicast or unspecified address is refused, at creation and at every call, unless it is listed in `integrations.allow_private_hosts`. An IPv6 address that carries an IPv4 address (IPv4-mapped, NAT64 `64:ff9b::/96`, 6to4 `2002::/16`, IPv4-compatible `::a.b.c.d`) is judged by that IPv4 address; local-use NAT64 `64:ff9b:1::/48` is refused whole. Without a proxy, the rule applies to the address actually connected to, and to every redirect. |
| Limits | 10 seconds per call, answers of at most 1 MiB, except downloads, which have `limits.source_download` and `limits.source_download_time`. |
| Polling | A space that follows its source asks where its ref points once every `sources.poll_interval`, with the source owner's token and under every rule of this table. After an answer `403` or `429` nothing is asked with that connection for as long as `Retry-After` says, at most a day, or for an hour. See [deploy-from-git.md](deploy-from-git.md#following-a-branch). |
| Proxy | `server.outbound_proxy`, if set; the proxy's own host is allowed. See below. |
| Redirects | Not followed, except by a download. |
| Notifications | The calls of [notifications.md](./notifications.md) are made with this client and these rules, but with their own `notifications.allow_private_hosts`, and their refusal names that key. |
| Certificates | The system's authorities, and those in `integrations.ca_file`. The authorities of `ca_file` are trusted for every call to every service, not only the hosts in `allow_private_hosts`: list only an authority you trust for that. |

**Behind a proxy** the Hub cannot see the address the proxy connects to. It
resolves the target's name itself and refuses it if any address is private,
but the proxy resolves the name again, and a name whose answer changes
between the two (DNS rebinding) reaches what the proxy's answer says. With
`server.outbound_proxy` set, the proxy must refuse loopback, link-local and
private addresses itself, for example with an access list on the
destination address. `openseat-hub check` and the Hub's start warn about
this whenever `server.outbound_proxy` is set.

For a GitLab server on an internal network:

```toml
[integrations]
allow_private_hosts = ["gitlab.internal.example.com"]
ca_file = "/etc/openseat/tls/internal-ca.pem"
```

## The API

| Route | Who | Answer |
| --- | --- | --- |
| `GET /api/v1/integrations` | any user | The integrations; `connections` for administrators. |
| `POST /api/v1/integrations` | admin | `201`, or `400` `integration.invalid`, `409` `conflict.name_taken`. |
| `GET /api/v1/integration-discovery?url=` | admin | The issuer or the address of the metadata document. `200` with the addresses, scopes and fields found, or `400` `integration.invalid`, `502` `integration.discovery_failed`. Stores nothing. |
| `GET /api/v1/integrations/{name}` | any user | `200`, or `404` `integration.not_found`. |
| `PATCH /api/v1/integrations/{name}` | admin | `display_name`, `client_secret`, `scopes`; another field is `400` `request.invalid`. |
| `DELETE /api/v1/integrations/{name}` | admin | `204`. |
| `GET /api/v1/users/me/connections` | any user | Your connections. |
| `DELETE /api/v1/users/me/connections/{integration}` | any user | `204`. |
| `DELETE /api/v1/users/{name}/connections/{integration}` | admin | `204`. |

Each change is recorded as an event: `integration.created`,
`integration.updated`, `integration.removed`, `connection.started`,
`connection.created`, `connection.declined`, `connection.removed`. A
revocation the service refused, or that could not be asked, is recorded as
`connection.revoke_failed`, with the integration, the user's id, the reason
the Hub asked (`declined`, `expired`, `flow_failed`, `replaced`,
`disconnected`, `integration_removed`, `user_deleted`,
`refresh_discarded`) and the answer; a service without a revocation
address records nothing.
