# Troubleshooting

Every error of the Hub has a stable code of the form `<area>.<reason>`. The
client prints it, the API returns it, and events and deployments carry it.
This page has one entry for each code. A test in the source tree fails if a
code has no entry here.

## Finding out what happened

Start with these three commands. Each takes `--space <NAME>`.

```bash
openseat status
```

```bash
openseat events
```

```bash
openseat logs
```

`status` shows the state of the space and of each instance. `events` lists
each deployment, start and crash with its reason code. `logs` shows what the
instances wrote. A failed `openseat deploy` prints the phase, the code, who
must act, and the end of the log.

Every response of the Hub has an `X-Openseat-Request-Id` header. An operator
can find the request by that id in the Hub's log.

For the operator, as the Hub's user (as root `check` refuses to run when the
backend is `systemd`, because the helper answers only the Hub's user):

```bash
sudo -u openseat openseat-hub check --config /etc/openseat/hub.toml
```

```bash
openseat admin status
```

## Who must act

Each code has a fault. It says who can make the error go away.

| Fault | Who acts |
| --- | --- |
| caller | The person or script that sent the request: correct the request. |
| bundle | The publisher: change the project and deploy again. |
| operator | The operator: change the server's configuration or its host. |
| hub | Nobody did anything wrong. Try again; if it repeats, tell the operator, and the operator reports a defect. |

"HTTP" below is the status of the response. "none" means the code is not a
response by itself: it appears as the error of a deployment or change, or as
the reason of an event.

## Signing in and permissions

### `auth.invalid_credentials`

HTTP 401. Fault: caller.

The user name or password is wrong, the account is disabled, or the token is
not valid or was revoked. A request to a space that is not public, sent
without a token by a client that is not a browser, gets this code too. Sign
in again with `openseat login`. If the
password is lost, an administrator runs `openseat admin users update <name>
--reset-password`.

### `auth.token_expired`

HTTP 401. Fault: caller.

The token or the one-time password has passed its expiry. Sign in again with
`openseat login`. In CI, create a new token with `openseat tokens create`
and replace `OPENSEAT_TOKEN`. For an expired one-time password, an
administrator resets the password.

### `auth.throttled`

HTTP 429. Fault: caller.

Too many failed sign-in attempts. Wait, then try again with the right
password. The response says when. Failed passwords are counted per user
name and client address, an IPv6 address with its /64 network: machines
that share one /64 network or one gateway address share the delay for that
user name.

The same code answers too many wrong codes on the page of `openseat login`,
too many sign-ins started from one address (through a provider: 300 a
minute; from the CLI: 10 in 10 minutes, and 10 waiting for approval, 100
for a /24 or /48 network), and a server whose places for waiting CLI
sign-ins are full (see the event `device.pending_full` and
[sign-in.md](./sign-in.md)). Wait and try again. Everyone
behind one gateway has the same address for the Hub: if several hundred
people behind one start provider sign-ins within the same minute, some of
them see this for the rest of that minute.

It also answers a detection (`openseat init`, `POST
/api/v1/content-types/detect`) when two of the same user's are running or
waiting already, or when the server examines two projects and four more
wait. The response has `Retry-After`; try again in a few seconds.

And it answers an upload of a bundle when the same user sends
`limits.uploads_per_user` (2) of that kind already, or the Hub takes
`limits.concurrent_uploads` (32) of that kind from everyone. Bundles of
this Hub and archives of other programs (the Connect extension) are
counted apart. Wait for an upload to end, then send it again.

### `auth.busy`

HTTP 503. Fault: caller.

A sign-in with a host account (a provider of type `pam`) was not checked,
because the Hub is checking another one like it at the moment: a second
password for the same host user name while the first is being checked (a
double click, say), more than four at once from one address, or more than
the program's places allow while the Hub's queue is full. Nothing was
counted. The response has `Retry-After`; try again in a few seconds.

### `auth.password_change_required`

HTTP 403. Fault: caller.

The account still has its one-time password. Run `openseat login`; it asks
for a new password of at least 12 characters. A token cannot be used until
the password is changed.

### `auth.forbidden`

HTTP 403. Fault: caller.

You are signed in, and your role or the token's scopes do not allow this.
The message names the permission that is missing where one is. Examples: a viewer deploys; a token with the scope `read` changes a space; an
`openseat admin` command runs without a token from `openseat login --admin`.
Ask an owner of
the space for a role with `openseat access grant`, or an administrator for
another account role, or sign in with the scope you need.

### `auth.origin_refused`

HTTP 403. Fault: caller.

A browser request that changes something came from another origin than the
Hub's own. This protects against cross-site requests. Use the Hub's pages or
the `openseat` client. Behind a reverse proxy, the operator checks that the
proxy passes the `Host`, and that its address is in
`server.trusted_proxies`.

### `auth.review_required`

HTTP 403. Fault: caller.

The request came with the dashboard's token, and that token may not do this.
The dashboard's token answers what your role may read, and starts and cancels
runs, pauses and resumes schedules and cancels deployments; it changes no
setting, secret, access, integration, user or password and makes no token.
Do the change with the `openseat` client, or on the Hub's own pages, where
you confirm it yourself. See [dashboard-token.md](dashboard-token.md).

### `auth.fresh_signin_required`

HTTP 403. Fault: caller.

An administrator's read (users, groups, server status) came with the
dashboard's token, and the session behind it has not signed in by proof in the
last 15 minutes: with the password, or at a provider that was asked to sign
the person in again. The dashboard sends the browser to sign in again and
back, and the session and its other tabs stay. An account whose provider
cannot prove a fresh sign-in cannot use the administrators' pages of the
dashboard. See [dashboard-token.md](dashboard-token.md).

### `access.unchecked`

HTTP 500. Fault: hub.

A route of the API answered without the check of its row in the route table, or has no row. The answer was replaced by this error, so nothing was shown or changed. This is a fault of the Hub: report it with the route named in the Hub's log.

### `review.expired`

HTTP 410. Fault: caller.

A review waits five minutes for the person to read it and press the button,
and those minutes have passed. Nothing was changed. Ask the dashboard to
prepare the change again. See [reviews.md](reviews.md).

### `review.used`

HTTP 409. Fault: caller.

The review was already agreed to once, and a review is used once. If the
change did not take effect, read the review's outcome, and prepare a new one.
See [reviews.md](reviews.md).

### `review.object_changed`

HTTP 409. Fault: caller.

The space changed after the review was prepared (someone else changed it, or
a deployment did), so the Hub made none of the review's changes. Look at the
space as it is now, and prepare the change again. See [reviews.md](reviews.md).

### `review.too_many`

HTTP 429. Fault: caller.

The session already has five reviews waiting. Agree to one, or wait for one
to run out after five minutes. See [reviews.md](reviews.md).

### `auth.no_account`

HTTP 403. Fault: caller.

You signed in at a provider, and no Hub account is linked to that identity.
The Hub does not match accounts by email address or by name. An administrator
links your identity to an account with `openseat admin users link`, or
allows the provider to create accounts (`create_accounts`). See
[sign-in.md](sign-in.md).

### `auth.username_taken`

HTTP 403. Fault: caller.

The provider may create accounts, but the user name it reports for you is
already the name of another account, or is empty after the Hub's rule for
names is applied. Nothing was created. An administrator creates an account
under another name, or links your identity to the existing account, with
`openseat admin users link`.

### `auth.account_disabled`

HTTP 403. Fault: caller.

The account linked to your identity at the provider is disabled. An
administrator enables it with `openseat admin users update <NAME> --enable`.

### `auth.provider_unavailable`

HTTP 503. Fault: operator.

The Hub could not reach the sign-in provider, or the provider did not answer
as a provider does. Existing sessions and tokens keep working, and a local
administrator can sign in with a password. The operator checks that the
provider runs and that the Hub's host can reach its address; `openseat-hub
check` tries it.

### `auth.provider_misconfigured`

HTTP 503. Fault: operator.

The Hub refuses to use this provider as it is configured: the same `id` now
names a different issuer than the one recorded at first use, its
`client_secret_file` cannot be read, or its `group_map` names a Hub group
that is local or belongs to another provider. `openseat-hub check` says
which. Other providers and local passwords are not affected.

The code also comes when the provider refuses the Hub's client id or
secret. `openseat-hub check` cannot find that, because only a sign-in
shows it: it reports the provider as usable. The page of the failed
sign-in says so, and so do the Hub's log (a warning at every failed
sign-in through a provider, with the reason) and the event
`sign_in.provider_refused`. Compare `client_id` and the secret in
`client_secret_file` with the provider's registration of the Hub.

For a SAML provider, the provider is out of use when (`openseat-hub check`
prints which, after `NOT USED (auth.provider_misconfigured)`):

*   its `idp_metadata_file` is missing, larger than 1 MiB, a symbolic
    link, or it or its directory can be changed by another user than root
    or the Hub's;
*   the file is not SAML metadata, or describes more or fewer than one
    identity provider (one `IDPSSODescriptor`), has no signing
    certificate, no single sign-on address with the HTTP-Redirect binding,
    or an RSA key shorter than 2048 bits;
*   its `validUntil` has passed. This is checked at start and again at
    every sign-in, so a running Hub stops using the provider at that time.
    Fetch the provider's current metadata and restart;
*   it names another entity id than the one recorded for this `id` at the
    first sign-in. Restore the file, or give the new provider a new `id`.
    With Keycloak, start Keycloak with a fixed `--hostname`: its entity id
    is made from it.

A SAML provider on a Hub that is not served over HTTPS is a configuration
error: the Hub does not start. Set `tls_cert`, or put a proxy that ends
TLS in front and remove `allow_insecure_cookies`. The note "its metadata
asks for signed requests, which the Hub does not send" is no error: turn
off the requirement for signed requests in the provider's settings of the
Hub (with Keycloak, "Client signature required" on the client's Keys tab).

### `auth.provider_error`

HTTP 400. Fault: caller.

The sign-in at the provider did not complete: it was cancelled there, the
link was used twice or is older than ten minutes, it came back on another
provider's address, or what the provider sent failed a check (signature,
issuer, audience, expiry or `nonce`). Start again from the Hub's sign-in
page. If it happens every time, the operator reads the Hub's log: each
refused sign-in through a provider is a line there that names the check
that failed. The event `sign_in.provider_refused` holds the same reason.

For a SAML provider the page says only that the sign-in was not accepted;
see [Sign-in through a SAML provider](#sign-in-through-a-saml-provider)
for the reasons.

### `auth.account_mismatch`

HTTP 403. Fault: operator.

A sign-in with a host account (a provider of type `pam`) was refused: the
host account's numeric id is linked to a Hub account under another name, or
its name is linked under another numeric id. The host account was renamed,
or a name or id was given to someone else. The Hub cannot tell which, so it
signs no one in, and records the event `sign_in.account_mismatch` with both
identities. An administrator decides: unlink the old identity with
`openseat admin users unlink` if it is the same person, or disable the Hub
account if it is not. Removing a host account means disabling its Hub
account too.

### Sign-in with a host account

Every refusal of a host password reads the same: "The user name or password
is wrong." The program `openseat-pam` never says why; its journal does
(`journalctl -u 'openseat-pam@*'`), with the result PAM gave and never the
password. What it refuses besides a wrong password:

*   **An administrator's host account is refused by default.** An account in
    one of the groups `sudo`, `wheel`, `adm`, `admin` or `root` does not
    sign in to the Hub unless `allow_admin_accounts = true` is set in
    `/etc/openseat/pam.toml`. Give the Hub to such a person through an
    ordinary host account, or through another provider.
*   An account outside `allowed_groups`, a locked or expired account, an
    account whose password must be changed, a system account, and `root`.
*   **One check at a time per account.** While one password of an account
    is being checked, the program refuses a second check of the same
    account. Wait for the first answer and try again.
*   Every refusal takes a fixed few seconds, so that a guesser learns
    nothing from the time.

`auth.provider_unavailable` (503) from a host-account provider means the
Hub got no answer from the program. The page and the API say only that;
the Hub's log has a warning with the reason: its socket is not enabled
(`systemctl enable --now openseat-pam.socket`), the Hub's user cannot reach
`/run/openseat-pam`, the program closed the connection (its journal says
why), or it did not answer within 25 seconds. When the log says the two
programs' versions differ, install the same release of the Hub and of
`openseat-pam`. `openseat-hub check` asks the program for its version.

`auth.throttled` (429) comes after too many failures: for one name from
one address, for one name from any address, for one address with any name,
or for the whole provider within the hour. The message says how long to
wait. A browser that signed in to the account before is not held back by
the name's counter or the provider's budget: sign in from it. From the
CLI, `openseat login` without `--password` signs in through such a
browser.

`auth.busy` (503) means another sign-in of the same name, or four from
the same address, are being checked. Try again in a few seconds.

### Sign-in through a SAML provider

A refused response gives one page, `400` `auth.provider_error`, whatever
the reason. The reason is in the Hub's log, as a line "a SAML response
was refused" with `provider`, `client` and `reason`; in the event
`sign_in.provider_refused` (detail `reason`); and in the metric
`openseat.saml.refusals`. The response and its attribute values are never
logged. Find the line by the request id the page shows.

| Reason | What it means | What to do |
| --- | --- | --- |
| `relay_state` | The post's `RelayState` is not a key of the Hub's. | The post did not answer a sign-in the Hub started. A sign-in started at the provider (a tile in its portal) is not supported: start from the Hub's sign-in page. |
| `no_request` | No sign-in of this provider waits under that key: it is older than ten minutes, finished, of another provider, or was ended after three refused responses. | Start again. A response posted a second time also ends here. |
| `cookie` | The browser did not send the cookie `__Host-openseat_saml_<key>` of that sign-in, or sent another value. | The sign-in was started in another browser or profile; or the browser dropped the `SameSite=None` cookie on the provider's post: the Hub must be reached over HTTPS at exactly `hub_host`. Chromium sends it; other browsers were not tried. |
| `too_large` | The response is larger than 256 KiB (`413`). | Send fewer attributes or groups. |
| `not_base64` | The posted `SAMLResponse` is not base64. | The provider posted something else; check its binding is HTTP-POST. |
| `malformed` | Not well-formed XML, a document type declaration, too deep, or not UTF-8. | Report it, with the provider's name and version. |
| `structure` | Outside the SAML schema, not exactly one assertion, an encrypted assertion, or no authentication statement. | Turn assertion encryption off; include the authentication statement (Keycloak: "Include AuthnStatement"). |
| `signature` | Not signed, or the signature does not verify with a certificate of the metadata, or is in a form that is not allowed. | The provider's key changed: put its current metadata in the file and restart. Or the provider signs neither the assertion nor the response: turn on signing of the assertion. Or the response was changed on its way. |
| `algorithm` | SHA-1 or another algorithm that is not allowed. | Choose RSA-SHA256 (or stronger) or ECDSA-SHA256 at the provider. |
| `issuer` | The assertion's issuer is not the entity id of the metadata. | The metadata is of another realm or tenant, or the provider's address changed. |
| `destination` | The response's `Destination` or the recipient is not the Hub's assertion consumer address. | Register `https://<hub_host>/auth/saml/<id>/acs` at the provider exactly: scheme, host and port. |
| `in_response_to` | The response does not answer this sign-in's request. | Start again. It is also the answer to an old response posted into a new sign-in. |
| `audience` | The audience does not name the Hub's entity id. | Register the Hub's entity id `https://<hub_host>/auth/saml/<id>/metadata` at the provider exactly. |
| `time` | Not yet valid, or expired, beyond the 60 seconds allowed between the clocks. | Keep both clocks right (NTP). |
| `confirmation` | No bearer subject confirmation. | The provider sent holder-of-key; configure bearer. |
| `status` | The provider says the sign-in failed: cancelled, the person not allowed to use the application, or the name id format not available. | The provider's own log says why. |
| `name_id_format` | `subject = "name_id"`, and the name id is not persistent. | Set the persistent name id format at the provider, or name an attribute in `subject`. |
| `one_time_use` | The assertion has the `OneTimeUse` condition. | Turn it off at the provider; the Hub uses each assertion once anyway. |
| `subject` | The subject is missing, has more than one value, or is longer than 255 bytes. | Fix the provider's mapping of the subject attribute. |
| `username` | The user-name attribute has more than one value or is too long. | Map a single value. |
| `groups` | More than 1,000 groups, or a group name longer than 256 bytes. | Send fewer groups: filter them at the provider. |
| `session_ended` | The assertion's `SessionNotOnOrAfter` has passed. | Check the clocks and the provider's session lifetime. |
| `not_fresh` | A recent sign-in was asked for (`ForceAuthn`) and the provider's `AuthnInstant` is older than five minutes. | The provider ignored `ForceAuthn`, or the clocks differ. Such a provider cannot grant the `admin` scope; use `openseat admin tokens create`. |
| `replayed` | The assertion was used before. | Start again. |
| `tracker` | The stored request of the sign-in cannot be read. | Start again; if it repeats, report it. |
| `library_panic` | The SAML library failed on this response. Logged as an error. | Report it with the request id. |
| `internal`, `other` | Any other refusal. | Report it with the request id and the line of the log. |

A post to the assertion consumer address can also end with other codes:
`auth.throttled` (`429`) after 120 refused posts in a minute from one
address that did not carry their sign-in's cookie; `auth.provider_unavailable`
(`503`, `Retry-After: 5`) when eight responses are being checked and the
post waited two seconds; `auth.forbidden` when the sign-in was for an
action that needs a recent one and the provider did not ask for the
password again; `auth.no_account`, `auth.username_taken` and
`auth.account_disabled` as for any provider. The event then carries the
code as its reason.

"Sign in with ..." gives `auth.provider_misconfigured` (`503`): see
[`auth.provider_misconfigured`](#authprovider_misconfigured).

### `role.not_found`

HTTP 400. Fault: caller.

The request names a role that this Hub does not have. `openseat admin roles list` lists the roles by name and kind: the ten that come with the Hub and those an administrator made. Check the spelling, and that the role is of the right kind: an account and a group hold a server role, a rule of a space names a space role, and a member of a galaxy has a galaxy role. A role may have been renamed or deleted. The name `unknown` stands for a stored role that this Hub does not have, made by a newer release; it cannot be written back. Give a role of the list in its place.

### `role.locked`

HTTP 409. Fault: caller.

The server role `admin`, the space role `owner` or the galaxy role `owner` holds every permission of its kind and cannot be changed or deleted. To give less, make another role with a smaller set and give that one.

### `role.seeded`

HTTP 409. Fault: caller.

The ten roles that come with the Hub (`viewer`, `publisher` and `admin` for the server; `viewer`, `collaborator` and `owner` for a space; `member`, `publisher`, `admin` and `owner` for a galaxy) keep their names and cannot be deleted. You may change the permissions of all but the server role `admin` and the two roles `owner`. To have a role of another name, make a new one.

### `role.in_use`

HTTP 409. Fault: caller.

The role is held by an account, a group, a rule or a member of a galaxy, is named as the reach, the every-space role or the space role of another role, or is the `default_role` of a sign-in provider. The message says which. Move the holders first, or delete the role with `--replace-with <role>` to move them in one step. A role that another role names is refused with `--replace-with` too: change or delete the roles that name it first.

### `role.too_many`

HTTP 409. Fault: caller.

The Hub holds at most 64 roles of each kind (server, space and galaxy), those that come with it included: three for the server, three for a space and four for a galaxy. Delete a role that nobody holds, then try again.

### `role.cluster_mixed`

HTTP 409. Fault: operator.

A node of the cluster runs a release that cannot read roles made here, or an entry of a token's scope that is a permission or a role, or a role or an entry that names the permission `space.deploy_binary`, or a galaxy role. A token with the words alone (`read`, `deploy`, `run`, `admin`) can be made meanwhile. Finish the rolling upgrade, so that every node runs the new release, and try again. The message names the nodes to a caller who holds `server.status.read`.

### `role.invalid`

HTTP 400. Fault: caller.

The role, or the name or text given for it, breaks a rule. The message says which: a name has 1 to 32 lower-case letters, digits and `-`, starts with a letter and does not end with `-`; a description has at most 200 characters; a space role must hold `space.open` and a galaxy role `galaxy.open`; only a server role has a reach and an every-space role, and only a galaxy role has a space role; the permissions must be of the kind of the role; an every-space role of a role other than `admin` may hold read permissions only; a group may hold `admin` only while `auth.groups_may_hold_admin` is on. Change what the message names.

### `role.permission_unknown`

HTTP 400. Fault: caller.

The role names a permission that this release does not have. `openseat admin roles permissions` lists them. Check the spelling.

### `role.permission_reserved`

HTTP 400. Fault: caller.

The permission is held by the role `admin` only and cannot be given to another role. Remove it from the list.

### `role.reach_too_narrow`

HTTP 400. Fault: caller.

A role that holds `server.spaces.create` must reach `owner` or `*`, because whoever creates a space becomes its owner and must be able to manage it. Set the reach of the role to `owner`, or take `server.spaces.create` from it.

### `role.not_held`

HTTP 403. Fault: caller.

You cannot give a role that holds a permission you do not hold yourself, where it applies: for a galaxy role, in that galaxy, where the permissions of its space role count too. The message names the permissions that you lack, and the role `admin` where it is that role. Ask an administrator, or someone who holds them. The role `admin` is given only by an administrator who is signed in, or by a token of an administrator with the scope `admin`: no other scopes add up to it. The same credential is needed to make a galaxy role that gives more than `galaxy.open`, or to change one so that somebody who has it may hold more.

Some acts give a role without naming one, and are refused with the same code:

- Adding an account to a group gives what the group holds: its server role, its rules in spaces and its galaxy roles.
- Adding a member to a galaxy also wakes the rules that name the account in the galaxy's spaces from an earlier membership.
- Linking an identity of a sign-in provider needs what every group in the provider's `group_map` gives, because the provider decides later which of them the person is in. On many Hubs only an administrator can do it. See [sign-in.md](./sign-in.md#linking-needs-what-the-groups-give).

### `role.target_exceeds`

HTTP 403. Fault: caller.

The account, or a member of the group, holds permissions that you do not hold, or not in every space or galaxy where the account does, or that your token does not cover. The message names them, and not the space or the galaxy. It names the role `admin` where the account holds that and you do not. Only someone who holds as much can do this, and an administrator does. Taking over a person's sign-in (a password reset, a linked identity, a token) counts everything the person holds, spaces and galaxies included, and also what the reach of the person's server role holds back now, as far as your own reach goes: whoever signs in as the person could raise that role. Linking an identity counts all that the reach holds back, because the groups of the sign-in provider may bring a wider one. Other acts count the server permissions, the reach and the every-space role. For the role `admin`, sign in as an administrator or use an administrator's token with the scope `admin`. A message that says the account has a role that is not known here yet means that the role was made a moment ago on another node: try again in a few seconds, or ask an administrator.

## Token scopes

### `token.scope_invalid`

HTTP 400. Fault: caller.

An entry of a token's scope has none of the forms, is longer than 128 bytes, or gives no permission. The forms are `read`, `deploy[:<space>]`, `run[:<space>]`, `admin`, a permission such as `space.logs.read[:<space>]`, `space-role:<role>[:<space>]` and `server-role:<role>`. A permission of galaxies, such as `galaxy.open`, cannot be an entry: use the words `read` and `deploy`. Correct the entry the message names, or leave it out.

### `token.scope_too_many`

HTTP 400. Fault: caller.

The scope of a token holds at most 32 entries. An entry that is given twice counts once. Use fewer entries, for example a role in place of its permissions, or make two tokens.

### `token.scope_not_held`

HTTP 403. Fault: caller.

A new entry of a token's scope gives a permission that the account, or the token or session that makes it, does not hold. The message names the entry and the permission. Ask an owner of the space or an administrator, sign in with `openseat login`, or leave the entry out.

## Requests

### `request.invalid`

HTTP 400. Fault: caller.

The request cannot be read: a field is missing or has the wrong form, or the
request breaks HTTP's rules. With status 421 it means the `Host` of the
request is neither the Hub's host name nor a space's: use the Hub's own host
name in `--server`. The message names what is wrong.

The same code refuses an operation that a backend cannot do. A message
that says "openseat-helper is of an earlier release that does not move
spaces" and "Upgrade openseat-helper" comes from a `systemd` backend whose
helper speaks protocol 3 or older: it answers every operation it had, but
not the three operations of a move. Fault: operator. Install the
`openseat-helper` of the Hub's release (the same package; see
[upgrade.md](./upgrade.md)) and restart `openseat-helper.service`. Until
then a space is not moved to or from that backend, and nothing else
changes.

### `request.not_found`

HTTP 404. Fault: caller.

The space, version, deployment, user, group or token does not exist, or you
may not see it. Check the name. `openseat status --all` lists the spaces you
may see.

### `request.not_built`

HTTP 501. Fault: hub.

The route exists in this API but its handler belongs to a later part of
the stage and is not built in this release (`GET /api/v1/admin/images`
until the image list is built). Only who holds the permission of the route
gets this answer; anyone else gets `auth.forbidden` first. Nothing is wrong with the
request or the Hub: upgrade when the route is needed.

### `conflict.revision`

HTTP 409. Fault: caller.

Someone else changed the same thing since you read it. Read it again and
repeat the change. `POST /api/v1/spaces/{name}/owner-approval`, and
attaching an integration as the owner's, answer this when the space's
state is no longer the one whose `state` the request carried: `openseat
integrations approve` and `openseat integrations attach --as owner` show
what changed and ask again.

### `user.self_lockout`

HTTP 409. Fault: caller.

An administrator tried to disable, demote or delete their own account, or to
give up the role `admin` that they hold through a group, for example by
unlinking their own last identity of the provider the group belongs to. This
is refused whoever else is an administrator, by the API, the command line
(`openseat admin users update` and `delete`) and the dashboard's reviews, and
a review that would do it is refused when it is prepared and again when it is
agreed to. Ask another administrator to make the change. Resetting your own
password, signing out your other sessions and revoking your own tokens are
still allowed.

### `conflict.name_taken`

HTTP 409. Fault: caller.

The name of the space, user, group, role or galaxy is in use, or a space name
is reserved.
Choose another name. For a space, change `[space] name` in `openseat.toml`.
A group name that the `group_map` of a sign-in provider yields belongs to
that provider, whether the group exists yet or not.

### `conflict.address_taken`

HTTP 409. Fault: caller.

The alias is the name or an alias of another space, or it is a reserved
name. An address belongs to one space at a time. Choose another alias.
`openseat addresses list <space>` lists the addresses of a space.

The names that begin with the name of a galaxy and `--` are the addresses of
that galaxy's spaces, so no other space takes one as its name or alias. The
answer tells that a galaxy of this name exists, also to who may not open it.
The other way round, a galaxy cannot be made under a name while a space or an
alias begins with that name and `--`: choose another name for the galaxy, or
rename the space or remove the alias first.

### `conflict.address_limit`

HTTP 409. Fault: caller.

The space already has as many aliases as the server allows, five unless the
operator set `limits.aliases_per_space`. Remove one with
`openseat addresses remove <space> <alias>` and add the new one. See
[Addresses](addresses.md).

The same code refuses a custom domain when the space already has as many
domains as `limits.domains_per_space` allows, three unless the operator set
another number. See [Custom domains](custom-domains.md).

### `address.domain_not_allowed`

HTTP 403. Fault: caller.

This server does not let you attach this custom domain. Either custom
domains are off (`content.custom_domains = "off"`, the default); or only
someone who holds the permission `server.domains.attach` may attach them
(`"admin"`), as an administrator does; or the server has a list of
suffixes and the name is not under one of them, or its first label is a
reserved one such as `www`. Ask the operator, or choose a name under a
listed suffix. See [Custom domains](custom-domains.md).

### `address.invalid_domain`

HTTP 400. Fault: caller.

The name cannot be a custom domain. A domain is written in lower case, in
its ASCII form (`xn--...` for an international name), without a wildcard,
with at least two labels and at most 253 characters. It cannot be the Hub's
host or a name under it, the content host, or a name under the content
domain: for a name there, add an alias. See
[Custom domains](custom-domains.md).

## Settings

### `settings.invalid`

HTTP 400. Fault: caller.

A setting has a value that breaks a rule. Examples: `min_instances` is
greater than `max_instances`; a timeout is zero; `identity = "start"` on a
public space, on a script or document, or with `min_instances` or
`spare_slots` above 0; a variable name has a character that is not allowed. The message names the setting. Correct it in `openseat.toml` or
in the `openseat settings set` command. A deployment that keeps the space's
settings fails with this code when those settings do not go with the new
version: change them with `openseat settings set`, or deploy without
`--keep-settings`. A Connect-compatible client always keeps them. See
[project-file.md](./project-file.md).

### `settings.reserved_name`

HTTP 400. Fault: caller.

A variable or secret has a name that only the Hub may set: a name that
begins with `OPENSEAT_` or `CONNECT_`, or one of `PATH`, `HOME`, `TMPDIR`,
`VIRTUAL_ENV`, `R_LIBS`, `R_LIBS_USER`, `R_LIBS_SITE`. Choose another name.

### `settings.new_spec_not_ready`

HTTP none. Fault: bundle.

A change of settings or secrets, a restart or a rollback started an instance
with the new values, and it did not become ready. The change was not
applied. The instances that served before keep serving. Look at `openseat
logs` for what the new instance wrote, correct the value, and repeat the
change. For a space that cannot start at all without the new secret, use
`openseat secrets set <NAME> --force`.

## Deployments

### `deploy.in_progress`

HTTP 409. Fault: caller.

The space has a deployment or change in progress. Wait for it to end, or run
`openseat deploy --wait` to queue behind it.

A deployment ends with this code when its migration waited for too long to
start. The message says for what: a free place for a run
(`limits.concurrent_runs`), or an earlier migration of the space that may
still be running, because two never run at the same time. Nothing was run and
the database was not changed by it. Deploy again later. When the message
names an earlier migration, that one ends at the latest a few minutes after
`elixir.migrate_timeout`. The commit of a followed source is tried again
without a request, up to three tries in all.

An upload of a foreign bundle gets this code when the space already holds
8 uploaded archives: one per person who uploaded, and those that
deployments still wait for. Wait for those deployments to end, or for the
archives to expire an hour after their upload, and upload again.

### `deploy.type_mismatch`

HTTP 409. Fault: caller.

The project file states another content type than the space has. A space
keeps its type. Deploy to a space with another name, or delete the space
with `openseat delete` and deploy again.

### `deploy.bundle_rejected`

HTTP 400. Fault: bundle.

The Hub refused the archive. The detail says why:

| Detail | Meaning | What to do |
| --- | --- | --- |
| `path_traversal` | A path in the archive leads outside the bundle. | Build the bundle with `openseat deploy`, not by hand. |
| `outside_link` | A symbolic link points outside the bundle. | Remove the link, or replace it with the file. |
| `device_file` | The archive holds a device file, socket or similar. | Remove it, or name it in `.openseatignore`. |
| `too_large` | The bundle is larger than `limits.bundle_size`. | Leave data and build output out with `.openseatignore`. Otherwise the operator raises the limit. |
| `too_many_files` | More files than `limits.bundle_files`. | The same. |

### `deploy.interrupted`

HTTP none. Fault: hub.

The Hub stopped while the deployment or change was in progress. Nothing was
activated; the version that was active is still active. A space that had no
active version has none yet. Deploy again.

If the deployment had reached its migration (the phase `migrate` in its log),
a part of the changes may already be in the database, and the Hub does not
undo them. The Hub that takes over stops a migration that is still running.
The next deployment runs the migration again. A commit of a followed source
is deployed again without a request, and migrates again.

### `deploy.cancelled`

HTTP none. Fault: caller.

The deployment was cancelled before it ended, for example because the space
was deleted while it ran. Nothing was activated: the previous version is
still active, and a space that had no active version has none yet. Deploy
again if you still want it.

Who cancels the run of a deployment's migration (`openseat runs cancel`)
cancels the deployment too. Once the deployment had reached its migration, the
message says how far that had come:

*   **"cancelled before its migration started"**: the database was not
    changed by it.
*   **"cancelled during its migration"**: a part of the changes may already
    be in the database, and the Hub does not undo them. The next deployment
    runs the migration again.
*   **"The migration of this deployment succeeded"**: its changes stay in the
    database.

It is also refused when its environment was built for another platform and
must be built again in its place, but instances or runs on this node still
use it. Such an environment's record was changed while the Hub ran: a Hub
that starts does not start spaces whose environment was built for another
platform. The message names the spaces. Restart the Hub, or cancel their
runs under way (`openseat runs cancel`), then deploy again. It is checked
again right before the build: an instance that a request starts meanwhile
waits for the build, and has the deployment refused the same way.

### `deploy.migration_failed`

HTTP 409. Fault: bundle.

The version has a function that changes the project's database, its
migration, and that function did not succeed. The Hub runs it once in each
deployment, after the environment is ready and before the first instance of
the new version starts. The message gives the exit code. The function's
output is in the log of the deployment.

The previous version is still active, or the space has no active version yet
if this was its first deployment. A part of the changes may already be in the
database, and the Hub does not undo them. Correct the migration and deploy
again: the next deployment runs the function again, so it must be able
to go on from there.

A rollback is refused with this code (409) when the migration of the version
it names has not succeeded. This happens when the Hub runs on several nodes: a
version may be stored while its migration still runs, and stay stored for a
time when the node that deployed it stops. `openseat versions` does not list
such a version, and the Hub removes it. Deploy its files again: that runs the
migration again.

### `deploy.migration_timeout`

HTTP none. Fault: bundle.

The migration of the new version took longer than the operator lets it run
(`elixir.migrate_timeout`, 10 minutes by default, and never longer than
`limits.run_timeout`). The Hub asked it to end, and ended it by force where
it did not do so within 10 seconds. The message names the one of the two keys
that applied.

The previous version is still active, or the space has no active version yet
if this was its first deployment. A part of the changes may already be
in the database, and the Hub does not undo them. Make the migration shorter,
for example by splitting it over two deployments, or ask the operator for
more time. Then deploy again.

### `deploy.unchecked_replace`

HTTP none. Fault: hub.

An environment built for another platform was to be built again in its
place, but the Hub had not first checked that nothing uses it. Nothing was
moved and nothing was activated; the version that was active is still
active. This is a fault in the Hub, not in the bundle. Deploy again; if it
happens again, report it with the Hub's log.

## The plan phase

### `plan.unknown_type`

HTTP none. Fault: bundle.

`[space] type` names a content type this server does not have. `openseat
content-types list` shows the installed types.

For a space that was deployed before: the operator removed the type's
definition, or its file no longer loads. The space goes on serving the
version it has. An administrator runs `openseat content-types reload`,
which names each file that was skipped and why, puts the definition back
and reloads; then deploy again. See
[content-type-authoring.md](./content-type-authoring.md).

### `plan.invalid_project_file`

HTTP none. Fault: bundle.

`openseat.toml` is missing, is not valid TOML, has another `schema_version`
than 1, has an unknown key, or has a value of the wrong form. The
`streamlit` type also gives this code when its entrypoint file is not in the
bundle. The message names the key. See
[project-file.md](./project-file.md).

For an Elixir project it is also given when `.tool-versions` gives something
for `elixir` that is not a version, and when the name of a release or of the
task for the assets is not one Mix can have.

A Rust or an Elixir build copies files and directories only, so a link in the
bundle is refused with this code too. Replace it with the file itself, or name
it in `.openseatignore`. A deployment from Git does not read
`.openseatignore`: remove the link from the repository there.

### `plan.lockfile_missing`

HTTP none. Fault: bundle.

The bundle has no lockfile. A Python type needs `uv.lock` or `pylock.toml`
at the root. Run `uv lock` in a project with a `pyproject.toml`. For a
project with only a `requirements.txt`, `openseat init` offers to write
`pylock.toml`. An Elixir project needs `mix.lock` at the root: run
`mix deps.get`. A Rust project needs `Cargo.lock` at the root: run
`cargo generate-lockfile`. Check that `.gitignore` or `.openseatignore` does not leave
the lockfile out.

### `plan.missing_package`

HTTP none. Fault: bundle.

The lockfile does not list a package the content type needs to start the
application. For `fastapi` and `shiny-python` that is `uvicorn`. Add it to
the project's dependencies, write the lockfile again, and deploy.

### `plan.limit_exceeded`

HTTP none. Fault: operator.

The space asks for more than the server allows: `max_instances`,
`slots_per_instance`, `cpu`, `memory` or `pids` above the key of the same
name in `[limits]`, or a `[launch] command` where
`limits.allow_launch_override` is `false`. The message names the setting and
the limit. The publisher lowers the value, or the operator raises the limit
in `hub.toml`.

### `plan.script_limit`

HTTP none. Fault: hub.

The content type's definition took too long or used too much memory while
it read the bundle. The limits are `content_types.eval_timeout`,
`content_types.eval_memory` and `content_types.max_file`. A very large
lockfile can cause it; the operator can raise the limits. For a built-in
type with an ordinary project this is a defect: report it.

For a content type of the operator, `detect` and `plan` run in a child
process of the Hub. The code is also given when that process used up its
stack or its memory, was stopped at its time limit, or when four other
plans of other deployments kept it waiting for more than 30 s. The message says which, and
names the type and its file; the operator finds the cause with `openseat
content-types check <file> --project <dir>`.

### `plan.script_error`

HTTP none. Fault: hub.

The content type's definition failed or returned something that is not a
valid plan. The publisher cannot correct this. Report it to the server's
operator, with the message.

### `plan.tool_unavailable`

HTTP none. Fault: operator.

The content type needs a tool, such as `quarto` or `pandoc`, that the server
does not list. The operator installs the tool and names it in a
`[[tools.installed]]` table of `hub.toml`, then restarts the Hub.
`openseat-hub check` lists the tools it found. See [Jobs](jobs.md).

On a `podman` backend this code also refuses, when the deployment is
planned, a content type that runs build steps of its own: the backend does
not run them in this release. Deploy that content on a backend of another
kind. See [Podman](podman.md).

Rust content is refused with this code on a `podman` or `kubernetes` backend
when the deployment is planned: those backends do not build Rust in this
release. Deploy it on a `systemd` or `process` backend. On a backend that
does build Rust, the same code says that this release does not build Rust
environments yet, or that a Rust environment is not built in an image.

Elixir content is refused with this code on a `podman` or `kubernetes`
backend too, when the deployment is planned. On a `systemd` backend the message can
say that the server's `openseat-helper` is of an earlier release and cannot
build Elixir: the operator upgrades the helper to the release of the Hub and
restarts `openseat-helper.service` (see [Upgrade](upgrade.md)), then the
publisher deploys again. If the message says that the installation of the Hub
is not complete, the program `openseat-mix` of the Hub's own package is
missing: the operator installs the release again.

"This release does not run an uploaded program here" means that the version
brings a finished program instead of source, and one of these:

*   The space is on a `podman` or `kubernetes` backend. Those run no uploaded
    program. Deploy the source, or move the space to a `systemd` or `process`
    backend.
*   A stored version does not say what the Hub found in its program, or its
    parts do not agree. It came from a restored or a changed database. A
    rollback, a restart, a run and a rebuild of such a version are refused;
    what the space already runs goes on. Deploy the bundle again, or activate
    another version.

### `plan.cluster_mixed`

HTTP 409. Fault: operator.

A node of the cluster runs a release that cannot build or start this
content: Rust, Elixir, or a program you bring. Finish the rolling upgrade, so that
every node runs the new release, and deploy again.

### `plan.mode_unsupported`

HTTP none. Fault: operator.

The content type cannot run under a path prefix, and this server serves
spaces under one: `content.mode` is `"host"` or `"same-origin"`, where a space
is at `/s/<space>/`. The publisher cannot correct this. The operator serves
spaces under `content.mode = "subdomain"`, where each space has a host name of
its own, or uses a content type that supports a prefix. Every built-in type
does. See [Addresses](addresses.md).

## A program you bring

These codes are about a version that brings a finished program instead of
source: the setting `[runtime] binary` of `openseat.toml`. The Hub reads the
headers of the file when the deployment is planned. It does not run the file
to check it.

Such a program runs on a `systemd` or `process` backend. On another one the
deployment ends with [`plan.tool_unavailable`](#plantool_unavailable).

### `binary.not_allowed`

HTTP 403. Fault: caller.

You may not put an uploaded program into service here. The message says which
of these is the reason:

*   The operator has not turned uploaded programs on: `rust.allow_binary` is
    `false` in `hub.toml`, which is the default. Then nobody may, whatever
    their role. Ask the operator, or deploy the source.
*   Your account lacks `space.deploy` or `space.deploy_binary` in this space.
    The owner of the space and administrators have both. An administrator may
    add `space.deploy_binary` to a role of yours.
*   The token you use does not cover `space.deploy_binary` in this space. Make
    a token that does.

The same check is made for a rollback, for a rebuild and for a push to a
followed branch. For a rebuild it asks about the person who started it, and
for a followed branch about the person who set the source.

A space that already serves an uploaded program goes on when one of these is
taken away: it may be restarted, and its settings and secrets may be changed.

### `binary.too_large`

HTTP none. Fault: bundle.

The program is larger than `rust.binary_max_size`. Build it for release and
strip it (`strip = true` in `[profile.release]`), or ask the operator to raise
the limit.

### `binary.not_elf`

HTTP none. Fault: bundle.

The file is not a program that Linux can start: a 64-bit, little-endian ELF
program. The message says what the file is. For a script, use a content type
for scripts. For an object file or a library, name the program itself. For a
Git LFS pointer, commit the file itself, or upload the bundle from a working
copy that has it. A dynamically linked program whose list of libraries cannot
be read is refused with this code too: build it again without a tool that
changes the finished file.

### `binary.wrong_architecture`

HTTP none. Fault: bundle.

The program was built for another processor than the one of the server. The
message names both. Build it for the server's architecture, for example with
`cargo build --release --target x86_64-unknown-linux-gnu`.

### `binary.libc_unsupported`

HTTP none. Fault: bundle.

The program needs a loader that the server does not have, such as the one of
musl. Only programs that use glibc, and static programs, can run. Build it for
glibc, or as a static program: `x86_64-unknown-linux-musl` makes one unless
you turned that off.

### `binary.glibc_too_new`

HTTP none. Fault: bundle.

The program needs a newer glibc than the server has. The message names both
versions. Build it on a system that is not newer than the server, or build a
static program for `x86_64-unknown-linux-musl`.

### `binary.library_missing`

HTTP none. Fault: bundle.

The program needs libraries that the server does not have. The message names
them. A library in the bundle beside the program is not found. Link the
libraries into the program, or ask the operator to install them.

## The restore phase

The log that `openseat deploy` prints during `restore` is the output of the
package installer. Read it first.

### `restore.package_build_failed`

HTTP none. Fault: bundle.

A package could not be installed or built. Usual causes: the package has no
pre-built file for this platform and Python version and needs a compiler or
a system library; or the lockfile was written for another platform. The log
names the package. Pin a version that has a pre-built file, or ask the
operator to install the system library.

A content type of the operator may run build steps of its own after the
restore. When one of them fails, the message says `build step N of the
content type` with the name of its program, and the build log has its
status and what the step wrote. The step's whole command is in the Hub's
log, where the deployment began. That is for the operator who wrote the definition, unless
the step reads a file of the project that is missing or wrong.

A Rust build that was killed because it ran out of memory is this code too,
and its message names `builds.rust.memory`. The detail `cause` is
`out_of_memory`. Use fewer codegen units or no `lto` in the release profile,
or ask the operator to raise the key.

On a Hub that keeps what Rust builds compile, a build that began with what an
earlier one compiled and failed says so. If nothing in the project explains the
failure, `openseat deploy --clean-build` builds without it, and
`openseat cache clear --space <name>` removes it.

The message of an Elixir build names the command that failed and has the last
lines it wrote. Before them it says what to change, where that is known:
*   **`tailwind` or `esbuild`**: the project wants a version that the server
    does not have. The operator lists it in `[[elixir.tools]]`. If the
    server has several versions of `tailwind`, a project with the package
    `tailwind` before 0.5 names one in `config/config.exs`.
*   **`rustler_precompiled`**: a package that downloads compiled code during
    the compile is not supported. Use another package.
*   **C code**: the server has no C compiler or no `make`, or not another
    program that the message names. The operator installs it.
*   **Several releases**: name one with `[runtime] release` in
    `openseat.toml`. An umbrella project lists its release in the `mix.exs`
    at its root.
*   **An application that is not there**: `mix.lock` does not have a
    dependency of `mix.exs`. Run `mix deps.get` and commit `mix.lock`. The
    build does not compare the two files: a version in `mix.lock` that
    `mix.exs` no longer allows is used without a message.

### `restore.unsupported_source`

HTTP none. Fault: bundle.

The lockfile takes a package from a kind of source the Hub does not install
from, such as a local path, a Git repository or an editable install. Publish
the package to a package index, or use a released version.

For Rust, this code is given when `Cargo.lock` holds a crate with no
checksum, a crate from a registry that `hub.toml` does not list, a source
that is not `git+https://` (such as `git+ssh://`), a Git source that does not
name a locked commit of 40 hexadecimal characters, or a source whose address
holds a user name, a space, a quote or a control character. Use crates.io, a
registry the operator lists, or `git+https://` with a commit in
`Cargo.lock`.

For Elixir, this code is given when `mix.lock` is not the plain data Mix
writes, which the Hub reads without running it: it holds code or the marks of
a merge conflict, or it is too large. It is also given for a package of a
private Hex repository, a package without its outer checksum (run
`mix deps.get` with Hex 2, which adds it), a Git dependency whose address is
not a plain `https://` one, that names no full commit, or that asks for
submodules. The message names each entry and what to do. Take the package
from the public Hex repository or from Git over `https://`, or keep its source
in the bundle as a `path:` dependency.

### `restore.lockfile_outdated`

HTTP none. Fault: bundle.

Cargo would change `Cargo.lock`, so it does not match `Cargo.toml`. A Rust
build never changes the lockfile. Run `cargo update -w` or `cargo build`
locally, commit the new `Cargo.lock`, and deploy again.

### `restore.lockfile_version`

HTTP none. Fault: bundle.

The lockfile's version is one the chosen toolchain or the Hub does not read.
Version 4 needs Rust 1.78 or later: name a newer toolchain in
`[runtime] rust`, or write the file again with `cargo +1.77
generate-lockfile`. A lockfile version newer than 4 is newer than this Hub
reads: write it again with a Cargo of 1.97 or older.

For Elixir, an entry of `mix.lock` has more parts than the Hub reads, so a
newer Hex wrote it. Remove the entries the message names and run
`mix deps.get` with Hex 2.8 or older.

### `restore.cargo_config_above`

HTTP none. Fault: operator.

A Rust build refused to start because a Cargo configuration file
(`.cargo/config.toml` or `.cargo/config`) lies in a directory above the
build's scratch directory. Cargo reads such files from every directory above
its working directory, so that file would change the build, also while it
fetches. The message names the file. The operator removes it, or moves the
Hub's data directory to a place where no directory above it holds one.

### `restore.disk_limit`

HTTP none. Fault: bundle.

A Rust or an Elixir build wrote more than its limit, `builds.rust.disk` or
`builds.elixir.disk`, into its scratch directory and its environment together,
and it was stopped. The limit is measured every
15 seconds, so a build may pass it by a little before it is stopped. A
directory of the build that could not be read is counted as over the limit.
Remove large build dependencies, or ask the operator to raise the limit.

### `restore.disk_low`

HTTP none. Fault: operator.

The disk a Rust or an Elixir build works on, or the one its environment is made on, had
less free space than the reserve (1 GiB or 5 % of the disk, whichever is
smaller). The build was not begun, or it was stopped. The detail `cause` is
`low_free_space`. The operator frees space on the disk of the data directory
and the deploy is tried again. A helper older than this release stops a build
for a low disk with the same status as for its size limit, so that case is
told as `restore.disk_limit`; the build log says which it was. The helper
and the Hub ship together, so run the same release of both. A newer helper
with an older Hub does not give a low disk its own result: the older Hub
does not know the status 88, and the build fails with the code 88 in its
message. Update the Hub.

### `restore.private_registry_unsupported`

HTTP none. Fault: operator.

The project's dependencies come from a registry that needs a token, and this
backend cannot keep the token from the build. Use a `systemd` backend, or
vendor the dependencies with `cargo vendor` and set `[runtime] vendor`. The
message names the registry.

The registry's name in the project's `Cargo.toml` (`registry = "<name>"`)
must be the `name` the operator gave it in `[[repositories.cargo_registries]]`.
The Hub writes the registry under the operator's name, and the project cannot
use the token under another one. With another name Cargo fails with
"registry index was not found in any configuration".

### `restore.interpreter_unavailable`

HTTP none. Fault: operator.

No interpreter in `hub.toml` fits the version the project asks for, through
the type setting `python` or the lockfile's `requires-python`. The operator
adds an `[[interpreters.python]]` entry; `openseat-hub detect-interpreters`
lists what is installed. For Elixir the version comes from the type setting
`elixir` or from `.tool-versions`, and the entry is an
`[[interpreters.elixir]]` one. Or the publisher widens the version the project
accepts.

For Elixir the code is also given when a listed toolchain or a listed asset
tool cannot be used, because a file of it is missing or it does not start. The
message names it and says why. The operator corrects `[[interpreters.elixir]]`
or `[[elixir.tools]]`; `openseat-hub check` examines both.

### `restore.repository_denied`

HTTP none. Fault: operator.

The lockfile names a package host that is not in
`repositories.allowed_hosts`, or an R project is deployed and
`repositories.r` is not set. The operator adds the host, or the publisher
locks against an allowed repository.

For Elixir, the hosts are that of `repositories.hex` and that of each Git
dependency in `mix.lock`. A standard Phoenix project has one from
`github.com`.

The message can also say that a build reaches port 443 only. Then
`repositories.r`, `repositories.cargo`, `repositories.hex`, the `index` of a
private Cargo registry, a Git dependency in `Cargo.lock`, or an address the
build was sent on to, names another port. Adding a name with a port to `repositories.allowed_hosts` is not
possible. The operator serves the repository on port 443, for example behind a
reverse proxy, and corrects the address. A Rust project can instead vendor its
packages with `cargo vendor` and set `[runtime] vendor`.

### `restore.repository_unreachable`

HTTP none. Fault: operator.

The build could not reach an allowed package host. The operator checks the
Hub host's network, DNS and proxy settings. At a site whose network inspects
TLS, set `SSL_CERT_FILE` or `UV_SYSTEM_CERTS` on the Hub's service. Then
deploy again.

### `restore.timeout`

HTTP none. Fault: operator.

The build took longer than `builds.timeout`. Deploy again: what was
downloaded may be cached. If it repeats, the operator raises
`builds.timeout`, or `builds.cpu` and `builds.memory`. A Rust build has its
own limit, `builds.rust.timeout`, for the fetch and the compile together, and
so has an Elixir build, `builds.elixir.timeout`; the message says which key to
raise.

The whole `restore` phase has five minutes more than the longest of the
builds' limits. The wait for a build's turn is part of it, so a deployment can
end with this code while other builds run and its own has hardly begun. The
message then says that the restore took too long, and names
`builds.concurrent`, which is how many builds run at once. Deploy again once
the other builds have ended.

### `restore.build_note_unknown`

HTTP none. Fault: operator.

The Hub writes a note, `envs/.building-<key>` in the data directory,
before it builds an environment, and removes it when the build is
finished or put right. The note holds the build's id. This note is empty
or does not hold an id the Hub understands, so the Hub does not know which
build wrote the tree at `envs/<key>`. It leaves the tree, the note and any
earlier environment (`envs/.replaced-<key>`) as they are, and discards
nothing.

Until this is cleared, the environment is held: no instance or run starts
from it, and each deployment that needs it is refused with this code.
`openseat admin status` names the key, the error and since when, on a line
that starts with `held:`. The Hub's log has the same error.

To clear it, as root on the Hub's host, with `<data>` the data directory
(`server.data_dir`, by default `/var/lib/openseat`) and `<key>` the key:

1.  Make sure no build of the key runs. On the `systemd` kind,
    `systemctl list-units 'openseat-b-*'` lists the build units; stop one
    that still runs with `systemctl stop`.
2.  On the `systemd` kind only, the tree at `<data>/envs/<key>` may belong
    to the build's own user, which the Hub cannot remove. Note its owner
    (`stat -c %u <data>/envs/<key>`). If there is a directory under
    `<data>/builds/` with the same owner, remove it too. Then remove the
    build's account, the four files
    `/run/userdb/openseat-u<uid>.user`, `openseat-u<uid>.group`,
    `<uid>.user` and `<uid>.group`, with `<uid>` the owner.
3.  Remove `<data>/envs/<key>`, `<data>/envs/.building-<key>` and,
    if it is there, `<data>/envs/.building-<key>.new`. On the `process`
    kind, these are all you remove.
4.  Leave `<data>/envs/.replaced-<key>` if it is there: the Hub puts it
    back at the key's place at its next try, which is within a few
    minutes, at the next start or deployment of the key, or at the Hub's
    next start.

The hold then goes, and `openseat admin status` no longer names the key.
Deploy again if a deployment was refused.

The same hold, with the code of the error it met, is kept when the Hub
could not put back the earlier environment after a build in its place
failed or was cancelled, for example because the helper did not answer.
Starts and deployments of the key are refused with a message that says
the environment "is being put right". The Hub tries again at each start
or deployment of the key and in its housekeeping, with pauses that grow
from one second to five minutes, without an end. Fix what the error names
(often: the helper is not running); the next try puts it right.

## Instances

These codes are the reason of an event, or the error of a deployment whose
`start` phase failed. `openseat logs` shows what the instance wrote.

### `instance.readiness_timeout`

HTTP none. Fault: bundle.

The instance started and did not answer its readiness check within
`startup_timeout`. Usual causes: the application takes long to load; the
`entrypoint` names the wrong module or object, so the server started
something else or nothing; the application does not listen on the socket it
was given. Check the logs. Raise `[capacity] startup_timeout` if the
application is only slow.

For an Elixir application the message shows the lines a Phoenix project adds
to `config/runtime.exs`. Without them it listens on a port that nobody can
reach. See [content-types.md](./content-types.md#elixir), also for a project
without Phoenix.

With the cause `warmup_failed` (event `instance.warmup_failed`) the
instance was ready, and the one warm-up request its content type sends
before the first visitor was not answered as expected. An instance that is
stopped with the cause `unhealthy` (events `instance.health_check_failed`)
failed the health check of its content type `health_failures` times in a
row while it was serving; another instance is started in its place. Both
checks exist only in content types of the operator that name them.

### `instance.exited_at_start`

HTTP none. Fault: bundle.

The process ended before it was ready. The event carries the exit code.
Usual causes: an import error, a wrong `entrypoint`, a missing variable or
secret, or an unsupported Streamlit version. The logs show the traceback.

For an Elixir application on a `process` backend, `:eaddrinuse` in the log
says that it listens on a port, 4000 as Phoenix generates it, which another
program has. Add the lines that let it listen on the Hub's socket:
`openseat init` prints them, and [phoenix.md](./phoenix.md#when-it-does-not-start)
has the other causes.

### `instance.oom_killed`

HTTP none. Fault: bundle.

The instance used more memory than `[resources] memory` and the kernel
killed it. Raise the setting, up to the operator's `limits.memory`, lower
`slots_per_instance` so that one instance serves fewer sessions, or make the
application use less. The `process` backend does not limit memory and does
not report this.

### `instance.stopped`

HTTP none. Fault: hub.

The Hub stopped the instance on purpose: it was idle, it was drained after a
new version or a change, it reached `max_lifetime`, or the space was
deleted. This is the ordinary end of an instance. Nothing needs to be done.

### `instance.lost`

HTTP none. Fault: hub.

The Hub found that an instance it believed to be running is gone, for
example after a restart of the Hub or of the host. The Hub starts a new
instance when a request needs one. Sessions on the lost instance ended. If
it happens without a restart, the operator looks at the Hub's log.

On a Hub upgraded to stage 4 the same code says that a space, a version
or an environment has no backend recorded yet. The Hub records one at its
first start after the upgrade. Until then such a space is not started,
its running instances and runs are left alone, its unused environments
are kept, and deleting it is refused with `backend.missing`, so that
nothing it has on the host is forgotten. Restart the Hub, and try again;
if the start refuses, give the rows their backend with `openseat-hub
backend assign <name>` while the Hub is stopped.

## Runs

A run is one execution of a script or one render of a document.
`openseat runs <space>` lists them and `openseat runs log <id>` shows what a
run printed. See [Jobs](jobs.md).

### `run.already_active`

HTTP 409. Fault: caller.

A run of the space is queued or running and the space's `[job]` setting
`concurrency` is `skip`. Wait for the run to end, cancel it with
`openseat runs cancel <id>`, or set `concurrency = "queue"`.

### `run.queue_full`

HTTP 429. Fault: caller.

As many runs of the space wait as `limits.run_queue` allows. Try again when
some have run.

### `run.failed`

HTTP none. Fault: bundle.

The program exited with a code other than 0 or was ended by a signal that
no stop request explains. The run's log shows what it printed. A run with
`retries` set is tried again. A unit that a stop request ended is not
`failed`: see `run.lost`.

### `run.oom_killed`

HTTP none. Fault: bundle.

The run used more memory than its limit and the kernel ended it. Raise
`resources.memory` or make the program use less. It is not tried again.

### `run.output_refused`

HTTP none. Fault: bundle.

The program exited with code 0 and its output was not accepted. An output
may hold only regular files and directories. A symbolic link, a device, a
socket, a named pipe, a file with a set-user-id or set-group-id bit, a file
with more than one hard link, or a tree more than 128 directories deep is
refused. So is an output without an index file: a document space needs an
`index.html`, or exactly one HTML file at the top. The message names the
entry. The output is removed and the space keeps what it served before.

### `run.output_too_large`

HTTP none. Fault: bundle.

The output holds more bytes than `limits.output_size` or more files than
`limits.output_files`. Write less, or ask the operator to raise the limit.

On the `podman` backend the run's working copy and output are also
measured while it runs, every 5 seconds: past those limits (and, for the
working copy, the bundle's limits added), the run is ended with this
reason, and its log names the tree. A run that exits with status 251 by
itself fails with `run.failed` and exit code 251 where the Hub can read
the shim's exit record; where it cannot, the run is read as past its
limits, and its log then has no line that names a tree.

### `run.timed_out`

HTTP none. Fault: caller.

The run took longer than `run_timeout` of the space's `[job]` settings and
was ended. Raise the setting, up to the operator's `limits.run_timeout`.

### `run.cancelled`

HTTP none. Fault: caller.

Someone cancelled the run, or the deployment it belonged to.

### `run.lost`

HTTP none. Fault: hub.

The Hub found neither a result nor a unit for the run. This happens when the
host restarts while a run is going: the message then says that the backend
was asked to start the run and that its unit is gone. It also happens when
the Hub stops just after it recorded a run as `running` and before it
asked for the run to be started: the next Hub finds nothing of the run,
and the message says that no record of its start was found. The `process`
backend's record is gone after a restart of the host too, so there the
message cannot tell the two apart. A run with `retries` set is tried
again; otherwise start it again with `openseat run <space>`. On a
`podman` backend the second case loses no run. The kind keeps a note of
each run it made anything for, and writes a mark beside it just before
it asks Podman to start the run's container. A run with no note, or
with a note and no mark, was not started, whatever was made for it by
then: nothing, the working copy, or a container never started. The next
Hub removes what was made and queues such a run again with no attempt
used. A run with the mark counts as started: when the host restarted
while it was going it ends as `run.lost`, also when Podman shows its
container as only created afterwards.

The message "the node that ran this run stopped answering and was
declared gone" means that the run's node went silent and did not come
back within the wait of
[cluster.md](./cluster.md#the-runs-of-a-member-that-is-gone). The run
may still be going on that node, or may have ended with nothing to say
how, so it is not tried again, whatever `retries` says. Look at what it
changed, then start it again with `openseat run <space>`. When the node
comes back it stops the run and removes what is left of it.

A deployment ends with this code when the run of its migration was lost. The
Hub does not know how far the migration came. A part of the changes may
already be in the database, and the Hub does not undo them. The migration is
not tried again by itself, also when the deployment came from a followed
source. Look at the database, then deploy again: that runs the migration
again. When the message says "the migration was not started", nothing was run
and the database was not changed by it; the commit of a followed source is
then tried again, up to three tries in all.

The message "the run was stopped by a signal, and the Hub did not stop
it" means that the run's unit was ended by a terminating signal that
nobody in the Hub asked for: a stop request such as
`systemctl stop openseat-r-…` on the host, or a signal that the program or
another process in its own unit sent to its main process. systemd records
both the same way, so the message does not say which. systemd counts the
stop's signal as a clean end; the Hub does not read it as the program's
failure. A stop the Hub asked for keeps its own end: a cancel is
`run.cancelled`.

The message "the backend said that the run ended with `…`, an end this
Hub does not know" means that the helper answered with an end of another
release. Install the helper and the Hub of one release together, and run
it again.

On the `systemd` backend a run whose unit failed before it wrote its result
is not `lost`. First, an end that systemd made for the run's time limit
makes the run `timed_out`, whatever its exit status or signal: systemd's
own word for the end (`Result`) is `timeout`, and its times show an exit at
or after the limit. A program may catch the limit's SIGTERM and exit with a
status of its own. This is the answer the step that writes the result gives
too, so a run has one end whether or not that step ran. Otherwise, when
systemd recorded an exit status of the run's program, the run is `failed`
with that status, and when a signal ended the program it is `failed`
without one; an exit status of 0 is `succeeded`. A program that exits by
itself just after the limit, before systemd's timer fires, keeps that
exit. A status systemd gives for one of its own set-up steps
(200 to 243), or none at all, ends the run with the message "the run's
sandbox could not be set up", also when the step that writes the result
saw that status. The helper writes each of these answers as
the run's result, the set-up step included, so that it holds after the
unit is gone. When it cannot write it, its log says so, and it keeps the
unit, so that the next look reads systemd's record again and gives the
same answer. The helper's log has what systemd
said of the unit: its state, its own result word (`Result`), the exit
status or signal, and how the step that writes the result ended.

The same code ends a run that the Hub gave up: the helper answered 30 times
in a row that it knows no run under the run's ids, or still could not say
how the run ended a minute after its time limit. The message has the
helper's reason and says "given up and is not tried again". Such a run is
never retried, because it may still be running: the message says whether
its unit was stopped. One that "could not be stopped either" runs on until
its time limit, and its output is not published. If the Hub's log then says
every hour that the directory of that run could not be removed, see
"The time limit and the Hub" in [jobs.md](./jobs.md).

## Serving

### `space.not_deployed`

HTTP 404. Fault: caller.

The space exists and has no active version. No deployment has succeeded yet.
Run `openseat deploy`, and look at `openseat events` if a deployment failed.

### `space.at_capacity`

HTTP 503. Fault: operator.

Every slot of the space is in use, the space is at `max_instances`, and the
request waited `wait_timeout` or the waiting line was at `wait_limit`. In a
space with one instance per user it also means that the space serves as many
users as `max_instances` allows and none of them has been away for 30
seconds. Try again shortly. A publisher who may change the space raises
`[capacity] max_instances` or `slots_per_instance`, up to the operator's
limits.

### `node.at_capacity`

HTTP 503. Fault: operator.

The host's budget is used up: `limits.host_instances` instances are running,
or their memory adds up to `limits.host_memory`. No new instance can start.
The operator raises the budget if the host has room, or lowers what spaces
keep running.

### `space.crash_loop`

HTTP 503. Fault: bundle.

Instances of the space crashed `dispatch.crash_threshold` times within
`dispatch.crash_window`. The Hub stopped starting instances for every
request and tries a probe start from time to time, with a growing pause.
`openseat status` shows the state `crash_loop` and when the next probe start
is. `openseat events` lists each crash with its reason and exit code, and
`openseat logs` shows the output of the last instance. Correct the
application and deploy, or go back with `openseat rollback`.

In a space with one instance per user the code can concern one user only:
their own instance kept crashing while the application starts for others.
`openseat status` then does not show `crash_loop`. The event
`space.crash_loop` has `per_user` and the user in its details, and
`openseat logs` shows the output of that user's instances.

## The host

### `isolation.protection_missing`

HTTP 503. Fault: operator.

The backend lacks a protection that `isolation.require` lists. The Hub
serves its API and refuses every deployment. `openseat-hub check` names the
missing protection and what provides it. With the `systemd` backend this
also appears when the helper cannot be reached; `check` then says
`PENDING` for every protection. See the status of that
backend in [install.md](./install.md#read-this-first).

What `check` most often names on the `systemd` backend. A line that says
`PENDING` is a protection the probe did not decide, for one of the reasons
below; one that says `MISSING` or `PARTIAL` was seen to fail. Either way a
required one refuses deployments until a probe finds it present.

*   `network_policy` and `peer_isolation` `PENDING`, with "`/usr/bin/pasta`
    is not installed": install the package `passt` (`apt install passt`) and run
    `check` again. Nothing needs a restart.
*   `resource_limits`, with `memory`, `pids` or `cpu` "succeeded": the
    host's control groups lack that controller, as in a container or under
    cgroup v1. The limits cannot be enforced there. Use a normally booted
    host, or take `resource_limits` out of `isolation.require` on a machine
    where every publisher is trusted.
*   Attempts that were "NOT ATTEMPTED", with "the probe unit ended, or ran
    out of time, before it made this attempt", and the protection
    `PENDING`: the machine was too busy
    for the probe, which the helper had already started again twice.
    Nothing is known about such an attempt: it is never counted as
    refused, and it is no sign of a missing protection. Run `check` again.
    A running Hub does the same by itself: when its probe at start leaves
    a required protection undecided for this reason alone, it refuses
    deployments, says so in its log, and probes again after 10 seconds,
    then at growing intervals up to 5 minutes, until a probe decides. It
    needs no restart.
*   A network check whose detail says a connection "was accepted, and it is
    not known whether by" the probe's listener, or "was accepted and not
    answered": something took the connection and sent nothing, twice, the
    second time after six seconds. That may be another program holding the
    same port number, or the probe's own listener on a machine too busy to
    answer. It is never counted as refused, so `check` calls the host not
    fit. Run `check` again when the machine is quieter; if it stays, look
    for a program that listens on many ports of the loopback address.
*   A check that "could not be judged" because the helper could not open a
    TCP listener on the loopback address: the helper's unit must allow
    `AF_INET` and `IPAddressAllow=localhost`, as the packaged
    `openseat-helper.service` does.

A Hub that uses the testing-only `process` backend gives this code, with
status 503, when a space is made `public`. That backend does not isolate
content, so the Hub does not show its spaces to the world. Use `private` or
`all_users`.

The same refusal comes from any backend that is unprotected while
`[safeguards] allow_unprotected` is not set: a `systemd` backend whose
probe found `distinct_identity` missing or partial, or `fs_isolation`
missing, for instances or for builds, and one whose last recorded check
cannot be read (those two protections are then held missing until a
probe decides them). A protection a later probe left `PENDING` keeps what
the last probe that decided it found. It applies to every way a space
becomes `public`:

*   `openseat access visibility public` (`PUT /access`), and creating a space
    as `public`;
*   the first deployment of a space whose `openseat.toml` has `[access]
    visibility = "public"`. That deployment is refused in its plan phase.
    If the backend is found unprotected while the deployment is being
    built, the deployment still succeeds but the space keeps its
    visibility, and the deployment's log says ``[access] visibility =
    "public"` was not applied``.

A `systemd` backend that is not decided yet (`PENDING`, the helper not
answering) does not refuse `public` by itself; a protection that
`isolation.require` lists still refuses deployments as above. What the
backend lacks and what to do is under
[`safeguards.backend_unprotected`](#safeguardsbackend_unprotected).

### `storage.no_space`

HTTP 503. Fault: operator.

The disk of the data directory is full. The operator frees space. The Hub
removes unused environments after `retention.env_unused` and old logs after
`retention.logs`; publishers can lower `[retention] versions_kept`.

A run whose output finds the disk full ends `failed` with this code. It is
not tried again, whatever `retries` says, and the space keeps serving the
output it served before. Run the job again once there is room.

### `storage.database_unavailable`

HTTP 503. Fault: operator.

The Hub cannot read or write its database. The answer always carries the
same message, "The Hub cannot reach its database at the moment. Try again
shortly; if this lasts, the administrator finds the cause in the Hub's
log.": the cause is written to the Hub's log only, as a warning, because
a database's error can name a host, a role or a row's values.

On SQLite the operator checks that `<data_dir>/hub.db` exists, that the
Hub's user owns it, that the disk is not full or read-only, and that no
second Hub uses the same data directory. On PostgreSQL the operator checks
that the server runs and can be reached from the Hub's host, and reads the
log line for the server's own message. A Hub that cannot reach the server
at start refuses to start with this code.

A deployment, a change or a start can end with this code and a message of its
own when a sealed value does not open, for example because the database was
copied without its keys. A deployment asks before its build. A run then ends as
`lost` with `run.lost` and the same
message:

*   For a **secret**, the message names it. The operator puts the key file it
    names back into `keys_dir`, or the secret is set again.
*   For **the value the Hub made** for `SECRET_KEY_BASE`, the operator puts the
    key file back, or the publisher sets a secret of that name, such as the
    output of `openssl rand -base64 48`, and deploys again if there was no
    version yet. The secret is used in place of the Hub's value, and visitors
    sign in again. The Hub makes no new value by itself, since that would end
    every session without a word. A Hub with an
    [unprotected backend](#safeguardsbackend_unprotected) refuses secrets;
    there a plain variable of that name in `[launch] env` does the same.

While the database is away, spaces that are already serving keep serving
to known viewers for up to `access.max_stale`. A write that was answered
with this code may or may not have taken effect: the server can commit it
and lose the answer. Before sending it again, the client reads whether it
did. Only a create under a name the caller chose (a user, a group, a
space) is refused as a duplicate when it is sent again after it took
effect. A create whose identifier the Hub makes (a token, a deployment, a
run request, a session, an upload) is not recognised: sent again, it
makes a second one.

The next codes belong to a Hub on PostgreSQL. Each stops a Hub or a
command; none is an answer to a request.

### `storage.database_in_use`

HTTP none. Fault: operator.

A command that needs the database alone (a copy, a restore, an import)
found a member with a fresh heartbeat, or a Hub of a release before 5.2
uses the database. The message names the node, its member and its
process. Nodes of this release that start beside one another do not meet
this code. The operator stops the Hub on every node, or points the
command at a database of its own. A Hub stopped cleanly ends its member
at once. One that was killed leaves its row: a command waits for it as
[Commands that need the database
alone](./cluster.md#commands-that-need-the-database-alone) says. The next
start on the same host takes over from the killed Hub at once; a start of
the same node name from another host is refused with
[`node.name_taken`](#nodename_taken) while the row's heartbeat is fresh.

A second Hub on the same SQLite database is not given this code. With the
first Hub's runtime directory it is refused with `node.name_taken`; with a
runtime directory of its own, on the same database file, with
`storage.database_unavailable` ("another process has the database").

The same code is given when a command holds the `hub` lease while a Hub
starts: the Hub waits up to 35 seconds for the command to end.

A Hub that only cannot reach its database does not leave: 20 seconds
after its last answered heartbeat it starts no run, fires
no schedule, starts no instance, and answers writes with
`storage.database_unavailable`, while its apps and jobs keep running and
are served. Every write is also checked against the member's row on the
server before it commits, so a Hub whose member was ended commits
nothing; it keeps asking, and carries on once the database answers. If
its member was declared gone meanwhile, it joins again as a new member
(see [cluster.md](./cluster.md#rejoining)). The
operator looks for the reason the database could not be reached (the
log's warnings say).

`init-admin`, `rotate-keys`, `backend open` and `backend assign` refuse
with this code while a Hub runs on the database: stop the Hub first. So
does `db copy`, while a Hub has the SQLite file open or is a member of
the PostgreSQL schema whose heartbeat is fresh.

On PostgreSQL these commands are also refused for a while after a Hub
that did not stop in an orderly way (it was killed, or its host went
away): until 5 minutes and 40 seconds after its last heartbeat. What it
ran may still run until then. The message says how long is left. Wait,
or start the Hub again on its host and stop it in an orderly way: then
no command waits.

On PostgreSQL these commands count every node of the database. A node
whose heartbeat is younger than `cluster.node_timeout` is named: stop
its Hub. A node whose heartbeat stopped, because it was killed, powered
off or cut off, may still serve sessions and run jobs where nobody can
see it; the command waits for it `cluster.run_grace`, plus 10 seconds,
plus a tenth of `cluster.run_grace` or 30 seconds, whichever is longer,
after its last heartbeat, and the message says how many seconds are
left ("… s more must pass"). The operator makes sure the node's Hub
does not run, waits that long and runs the command again. A node
stopped cleanly while its jobs went on does not keep the command out;
the command names those runs on its standard error and leaves them
running. See [cluster.md](./cluster.md#commands-that-need-the-database-alone).

A Hub on PostgreSQL that must settle a pending `database_moved` of a copy
back to SQLite refuses with this code, and says that the copy still runs,
while a process holds the lock at the SQLite database's place: the copy
back has not ended, or its process is still there. The operator waits for
it to end, then starts the Hub again.

### `node.name_taken`

HTTP none. Fault: operator.

A Hub refused to start because its node's name is in use by a Hub that
it cannot take over from. There are two cases, and the message says
which.

*   *Another process holds the lock `member.lock` in this Hub's runtime
    directory.* A Hub already runs on this host with this runtime
    directory; the message names its process. Stop it first, or do not
    start a second one. A process that cannot end, because it waits on a
    mount that does not answer, holds the lock until the host restarts.
*   *A member of this name sends heartbeats from another host, or from
    another boot of this host.* The Hub waited 45 seconds for that
    heartbeat to stop. A name belongs to one host: give this node
    another `node.name`, or stop the other Hub. After a restart of the
    host the earlier row's heartbeat is stale within 30 seconds, and the
    start goes on by itself.

`openseat-hub check` says, under `node:`, which process last took the
lock and whether a Hub started now could join. See
[cluster.md](./cluster.md#what-a-start-does).

A node that has no `node.name` takes its name from the host's name
(lower case, `-` for every other character). Two hosts whose names give
the same node name meet the second case: set `node.name` on one of them.

### `node.runtime_dir`

HTTP none. Fault: operator.

A Hub refused to start because it could not make the directory of its
lock file `member.lock`, or could not open or lock the file. The message
names the path and the system's reason.

The directory is `/run/openseat` where a backend uses the helper, `run`
inside the data directory otherwise, or what
[`node.runtime_dir`](./configuration.md#node) names. The packaged unit
makes `/run/openseat` for the Hub's user (`RuntimeDirectory=openseat`). A
Hub started another way needs the directory made for its user, or
`node.runtime_dir` set to a directory on this machine that its user can
write.

A runtime directory inside a data directory that several nodes use is
refused with [`node.filesystem`](#nodefilesystem), check `runtime
directory`.

### `node.not_drainable`

HTTP 409. Fault: operator.

`openseat admin nodes drain <node>` was refused. There are two cases, and
the message says which.

*   *The node is not `active`.* Only an active node drains. A node that is
    `joining` has not finished its checks (see
    [`node.unconfirmed`](#nodeunconfirmed) and
    [`node.filesystem`](#nodefilesystem)); one that is `gone` or `left`
    ended, and drains no more. Read the state with `openseat admin nodes`,
    and drain the node once it is active. A node that drains already
    answers the command as it stands.
*   *The installation is on SQLite.* It has one node and no cluster; there
    is nothing for the node's work to move to. Stop the Hub instead.

*   *The node is the only active one.* Draining it would leave none to
    take its work. Add or activate another node first.

A drain cannot be undone: stop the node, and start it again as a new
member. See [cluster.md](./cluster.md#draining-a-node).

### `node.draining`

HTTP 503. Fault: operator. Ask again.

The node is draining (`openseat admin nodes drain`): it begins no run and
no build, and a deployment or rollback whose run waits for it, and that no
other node takes, is ended. Nothing was activated; what the space served
before, it still serves. Deploy again, or ask again: a balancer that reads
`/.openseat-hub/ready` sends the next request to another node. A
deployment made through a node that drains should be sent to one that does
not. See [cluster.md](./cluster.md#draining-a-node).

### `node.mismatch`

HTTP none. Fault: operator.

A Hub refused to join for one of two reasons.

A member that is not ended runs a release more than one before or after
this one. The message gives both serial numbers. Upgrade the nodes one
release at a time; on a node that is behind, install a newer release.

Or the node is not like the cluster in something that must be equal
([Nodes must be alike](./cluster.md#nodes-must-be-alike)). The message
names each item, for example `signing_key` or `data_dir`, and the node
that has been a member longest, whose values the cluster has. The node
stays `joining` and does no work. Make the named items equal on this
node, then start it again. A node that rejoins after it was declared
gone is compared again, and is refused the same way.

### `node.filesystem`

HTTP none. Fault: operator.

A Hub on PostgreSQL refused to become an active member because a check
of its data directory failed. The message names the check in brackets
and says what was found:

*   `mount options`: the data directory is on a network file system
    mounted with `soft` or `softerr`, with `nolock`, with `local_lock`
    other than `none`, or read-only. Mount it with `hard`, with working
    locks, and writable.
*   `sockets`: the instances' sockets would be on the data directory's
    network file system. Keep the runtime directory on the node's own
    machine. A Hub whose backends are all of the kind `kubernetes` is
    not checked for this: its sockets are made inside pods.
*   `runtime directory`: the directory of the lock `member.lock` is
    inside the data directory, and the data directory is a network
    mount or a node of another name uses it. Set
    [`node.runtime_dir`](./configuration.md#node) on each node to a
    directory on its own machine.
*   `write and sync`: a file could not be written and synced under
    `members/` in the data directory, or the directory did not answer
    within 5 s.
*   `member's file`: the file `members/<id>` of the oldest active member
    is not in this node's data directory, or holds something else. This
    node does not mount the directory that the other nodes use.
*   `root is root`: the helper, as root, could not do in the data
    directory what the Hub needs: the message names the step, such as
    a change of a file's owner that was refused. The storage maps root
    to another user ("root squash") or refuses root something else,
    and cannot be used as it is. The trial is made where a backend of
    the kind `systemd` is configured. A helper of an earlier release
    does not know it: the Hub then warns that the trial was not made,
    and says to upgrade the helper together with the Hub.
*   `not seen by another member`: no active member has read this node's
    file in its own data directory. After 15 s the node says so and
    keeps waiting. After 60 s, when another member says that its own
    directory answers, the start ends with this code: the data
    directory of this node is not the one the other nodes use (a copy,
    a replica, another export). While no other member's directory
    answers, the node waits on. A Hub that rejoins waits and is not
    ended.

While the Hub runs, the same code is in the answer `503` to a request
for a space's published output when the data directory did not answer
within 5 s. The answer has `Retry-After`. See "A directory that stands
still" in [cluster.md](./cluster.md#the-data-directory-of-a-member).

After a failed check the Hub has stopped. Its row stays `joining`
and `openseat admin nodes` shows the message with it. Put the cause
right and start the Hub again. `openseat-hub check` makes the same
checks without starting anything. See
[cluster.md](./cluster.md#the-data-directory-of-a-member).

### `node.session_elsewhere`

HTTP 503. Fault: operator.

The code for a request of a user whose own instance of the space runs
on another node of the cluster. The nodes share, in the database, which
node holds a user's own instance: a node that finds the row on another
member starts nothing for that user and answers their requests with this
code; other users are not affected. It happens when the same user
arrives a second way, from another device, while a balancer keeps
browsers on their node. It belongs to serving one database from several
nodes: a Hub on SQLite, which is the only node, never answers it. See "A user's own instance" in
[cluster.md](./cluster.md#where-instances-run).

### `node.space_elsewhere`

HTTP 503. Fault: operator.

The code for a request for a space kept on one node that reached a member
which is not the space's holder, when the member cannot send the browser
to the holder: a request that is not a page, a second arrival after the
redirect, a space in `path` mode, or a space whose holder does not answer.
The member starts nothing for the space. The operator checks that the
balancer keeps browsers on a node by the cookie the Hub sets
(`cluster.balancer_cookie`); behind a balancer whose cookie the Hub cannot
set, such as AWS Elastic Load Balancing or Traefik, a space on one node is
not supported, and work that must run once for the cluster belongs in a
scheduled job. See "A space on one node" in
[cluster.md](./cluster.md#a-space-on-one-node).

A node also answers this code for a space whose owner it cannot read. The
Hub's database was written by a newer release, which knows an owner that this
one does not. In a cluster that is being upgraded, a node of the release
before [galaxies](./galaxies.md) answers so for every space that a galaxy
owns; a node of this release serves these spaces. The node that answers this
code shows such a space, its versions,
runs and logs, and does not serve it, change it, start work for it, or give a
token to a unit of it. Who may not open the space gets the same answer as for
a space that does not exist. Finish the upgrade, so that every node runs the
newer release, and send the request again.

What an administrator does for the whole Hub stays possible on such a node,
and reaches such a space too:

- Deleting an account removes the access rules that name it, its grants, its
  connections and the run hooks it made, in every space. It also removes the
  Git source of a space if the account set the source: the space keeps its
  versions and no longer follows the repository. Somebody has to set the
  source again. Look at the source of a galaxy's spaces before you delete
  an account.
- Deleting a group removes the access rules that name it.
- Deleting an integration detaches it from every space, and removes the
  sources and the grants that use it.
- Deleting a role for spaces gives the access rules that use it the role
  named as its replacement. Without a replacement, a role in use is not
  deleted. Neither is one that a role for galaxies gives on its spaces.

`openseat-hub check` prints a line `accounts: WARNING:` for each account
whose name starts with `galaxy:`. No new account may have such a name,
because `galaxy:<name>` stands for a galaxy that owns a space. Make an
account with another name for the person, and delete the old one.

It prints a line `names: WARNING:` for each name or alias of a space that
begins with the name of a galaxy and `--`. Such a name is kept for the
addresses of that galaxy's spaces, and only a node of an older release that
was started beside this one can have stored it. Upgrade or stop that node.
Remove the alias; a space keeps its name for good, so deploy it again under
another name and delete the old one.

### `node.unconfirmed`

HTTP none. Fault: operator.

The reason a second node stays `joining`: an installation is served by
more than one node only after an administrator has confirmed it once. The
administrator looks at the spaces with data that set no placement with
`openseat admin nodes confirm` and confirms with
`openseat admin nodes confirm --yes`; the node then waits only for the
other checks of a join. See "The confirmation of a second node" in
[cluster.md](./cluster.md#the-confirmation-of-a-second-node).

### `storage.database_moved`

HTTP none. Fault: operator.

The Hub is configured for SQLite, and the installation was moved to
PostgreSQL: the file `<data_dir>/database_moved` exists. Starting on the old
file would split the installation in two, so `serve`, `backup`,
`rotate-keys` and `db copy` refuse, and `check` reports it. `db copy`
wrote the file before it committed, with `state = "pending"`, and made it
`final` after the commit. The operator points the configuration at the
PostgreSQL database. To go back to SQLite before anything was written to
PostgreSQL, the operator removes the file; afterwards, the operator copies
the installation back with `db copy` ([postgres.md](./postgres.md#back-to-sqlite)).

The Hub is configured for PostgreSQL, and the database says that its
installation left it: a copy back to SQLite marked it (a row
`database-left` in its `leases` table; the message says where the
installation went, and when, and the id of that copy and the SHA-256 of
the SQLite file it made). This holds whatever host or data directory asks. The operator uses
the configuration of the SQLite database; to move the installation to
PostgreSQL again, the operator copies it into a new schema with `db copy`.
When the data directory also holds a pending `database_moved` of the copy
back that wrote this mark, the message, and the line of `check`, say so
and name what settles it: the same `db copy` run again, or a start of the
Hub with the PostgreSQL configuration.

The Hub is configured for PostgreSQL, and the data directory says the
installation's database is another one: it holds a SQLite database and no
`database_moved` that says the installation moved to PostgreSQL (the
installation is on SQLite, or was copied back to it), or a final
`database_moved` names another installation than the one the database
holds (the message names both in full, the port included), or a pending
one names another database. The address in a final file is not compared:
a changed host or port, a fail-over and a restore under another name
start. `serve`, `backup` and `rotate-keys` refuse, and `check` reports it.
The operator uses the configuration of the database the message names,
or moves the installation to this database with `db copy`.

A pending file with `to = "sqlite"` means that a copy back stopped after
it wrote the file, and both configurations refuse; `backup`,
`rotate-keys`, `init-admin` and the `backend` commands refuse rather than
settle it, and `check` reports it. The operator runs the same `db copy`
again, or starts the Hub with the PostgreSQL configuration. Either does
it under the lock at the SQLite database's place, and reads whether the
PostgreSQL database is marked as left; the copy back marks it before it
puts its file in place, and the mark names its copy by a random id and by
the SHA-256 of the SQLite file that copy made, the two `database_moved`
names too (`copy_id`, `sqlite_sha256`):

*   marked by another copy (the mark names another id or another SHA-256,
    or the mark or the file names no id): this code is returned, whatever
    is at the place. Another copy back, from another data directory, left
    the database. The message prints what the mark says. This data
    directory does not hold the installation's database, and its
    `hub.db.copying` is stale. Nothing is renamed or removed, and no dump
    is offered. The operator uses the SQLite database the mark names, with
    its own data directory, and starts no Hub from this one as it is. To
    use this data directory again, the operator first sees that the
    installation's database is where the mark says, stops the Hub on it,
    removes `database_moved` and `hub.db.copying` here, and puts that
    database's `hub.db` in place here before any start
    ([postgres.md](./postgres.md#back-to-sqlite));
*   not marked, and no file at the place: the installation stays on
    PostgreSQL, and the file says so again. When what the copy left at
    `hub.db.copying` cannot be read or removed, a Hub on PostgreSQL starts
    all the same, leaves it and the pending file, and says so in its log
    at each start; `check` and the commands name it. The operator removes
    `hub.db.copying` and its side files, and the next start settles;
*   marked by this copy, and no file at the place: the copy's file beside
    the place (`hub.db.copying`) is put in place when its SHA-256 is the
    one the file names, and the file is removed. When the copy's file is
    not there (lost, or another file in its place), this code is returned
    with what the mark says and two steps. The PostgreSQL database still
    holds the installation as the copy read it. Step 1, dump: the operator
    runs the printed `pg_dump` command and checks the dump with
    `pg_restore -l` before anything is dropped. Step 2, restore: with no
    Hub running, the operator drops the schema, makes it again and
    restores the dump into it (the dump has no mark), and does not start
    the Hub. Then the operator runs the same `db copy` again; it removes
    any file at `hub.db.copying` first
    ([postgres.md](./postgres.md#back-to-sqlite));
*   marked by this copy, and the copy's file cannot be put in place
    without the risk of replacing a file: the file system makes no rename
    that replaces nothing, and the hard link in its stead was not made.
    This code is returned with the system's error. "Operation not
    permitted" can mean that the file system makes no hard links, or that
    the host does not let this user link the file: then the operator
    settles as the file's owner or as root, after clearing an immutable
    or append-only mark on the file. Otherwise the operator moves
    the data directory, with `database_moved` and `hub.db.copying`, to a
    file system that makes such a rename, keeps no second copy of it,
    makes `server.data_dir` in both configurations name the new place,
    and settles again; or, when the file was lost, takes the two steps
    above with the data directory there;
*   the copy's file at the place (its SHA-256 is the one the file names):
    when the database is marked by this copy, the copy back committed:
    the copy's own file at `hub.db.copying`, if a rename by a hard link
    left that name, is removed, then `database_moved`; another file at
    that name is left by the settling (a rerun that makes a new copy
    removes whatever is there first). When it is not marked, this code is returned,
    since the database may have been written to after the copy read it,
    and the operator moves the SQLite file aside and runs the copy back
    again;
*   any other file at the place is refused, and the operator moves it
    aside and runs the copy back again.

A pending file means that a copy stopped, or lost the answer to its
commit, and may have committed. The message names the target. The
operator runs the same `db copy` again, which reads the target and makes
the file final when the target holds this installation, or removes it
and copies when it does not; or starts the Hub with the PostgreSQL
configuration, which settles it the same way. A file that cannot be read,
or a link or a directory in its place, is refused with this code too,
with the reason: the operator looks at it, and removes it only when no
copy moved this installation.

### `storage.installation_mismatch`

HTTP none. Fault: operator.

The data directory belongs to another installation than the database: the
file `<data_dir>/installation_id` holds an id, and the database holds
another. Each database is given an id when it is made, and the Hub writes
it into the data directory at its first start; the keys and files of the
data directory go with the database they were made for. The message gives
both ids. The usual causes are a configuration that points at another
database (another schema or another server than before), or a data
directory copied from another installation. The operator points the
configuration back at the database this data directory belongs to, or
uses the data directory that belongs to this database. A new database
for an existing data directory is not supported in this release, and is
refused with this code before anything is written to it; so is a data
directory that holds a SQLite database and no `installation_id` on a Hub
configured for PostgreSQL, and an empty `installation_id`, which the
operator removes for the Hub to write it again. A database of a release
before the installation id (a backup of it restored, or an upgrade) takes
the data directory's id at its upgrade. The check is made before anything
is migrated, and the file is written whole, for its owner alone.

### `storage.database_unsupported`

HTTP none. Fault: operator.

The PostgreSQL server, the Hub's role or the Hub's environment is not one
the Hub uses, and the message names why: a server older than version 15; a
role that is a superuser; a connection whose schemas in use
(`current_schemas(false)`) are not exactly `database.schema`; a schema the
role does not own; a connection whose TLS settings are refused; or one of
the variables `PGHOST`, `PGHOSTADDR`, `PGPORT`, `PGUSER`, `PGPASSWORD`,
`PGPASSFILE`, `PGDATABASE`, `PGSSLMODE`, `PGSSLROOTCERT`, `PGSSLCERT`,
`PGSSLKEY`, `PGAPPNAME` or `PGOPTIONS` set in the Hub's environment, named
without its value. The operator changes the server, the role or the
environment as the message says: the Hub takes its connection only from
the `[database]` table and the password file.

A build of the Hub made without the feature `postgres` refuses
`database.kind = "postgres"` with this code as well, and so does `db
copy` given two configurations of the same database kind.

The same code refuses a Hub on SQLite whose database file is on a
network file system mounted with `nolock`, or with `local_lock` other
than `none`. Such a mount keeps locks on each machine alone, so a
second Hub on another machine could open the same file and destroy the
database. Keep the data directory on a local disk, mount it with
working locks, or use PostgreSQL. On any other network mount the Hub
starts and warns; `openseat-hub check` reports both as a problem.

The same code refuses a Hub on SQLite in a pod of a Kubernetes cluster
whose database file is on a volume that another pod could mount: a claim
whose access is not `ReadWriteOncePod` (with `ReadWriteOnce` a second pod
on the same node can mount it), a volume of another kind than a claim or
the pod's own `emptyDir`, or a volume the Hub could not read from the
cluster's API (the message says why: `the cluster's API was not
reachable` when the API did not answer, after about 30 seconds of tries;
the Hub's pod reaches the API by its service account and the cluster's
network rules, which must let it out to the API server). A Hub in a
cluster whose pod's variables `OPENSEAT_POD_NAMESPACE`, `OPENSEAT_POD_NAME`
and `OPENSEAT_POD_UID` are not set is refused the same way. Two Hub pods could then open one
SQLite file: the epoch keeps the agents from a former Hub, not the file.
Give the Hub's own claim the access `ReadWriteOncePod` (the chart's
default, `storage.state.accessMode`), or, where the storage cannot give
it, accept the risk with `accept_shared_volume_risk = true` in the
`[kubernetes]` table; the Hub then starts and warns, and `openseat-hub
check` names the risk either way. See
[kubernetes.md](./kubernetes.md#the-hubs-own-volume).

## Integrations and Git sources

### `integration.not_found`

HTTP 404. Fault: caller.

No integration has this name. `openseat integrations list` shows the ones
this Hub has; an administrator creates one with `openseat admin
integrations create`.

### `integration.invalid`

HTTP 400. Fault: caller.

An administrator's request to create or change an integration breaks a rule:
a name that is not lower-case letters, digits and `-`; an address that does
not begin with `https://`; a host that is, or resolves to, a loopback,
link-local or private address while it is not listed in
`integrations.allow_private_hosts`; `kind = "service"` for a template other
than `oauth2`; a field of another template; a missing `base_url` (gitlab) or
`authorize_url`, `token_url` and `userinfo_url` (oauth2). The message names
the rule. See [integrations.md](integrations.md).

### `integration.discovery_failed`

HTTP 502. Fault: operator.

The Hub could not read the metadata of the service at the discovery address
you gave: the service did not answer within 5 seconds, answered with
something other than a JSON document of at most 256 KiB, redirected (the Hub
follows no redirect), named another issuer than the address, or left out an
https `authorization_endpoint` or `token_endpoint`. The message says which.
Check the address, or give the full address of the metadata document, or
fill the addresses in by hand. Nothing was stored.

### `integration.kind_mismatch`

HTTP 400. Fault: caller.

The integration is not of the kind the request needs: users connect only to
integrations of kind `user`, and a space's Git source must use a `github` or
`gitlab` integration of kind `user`.

### `auth.recent_signin_required`

HTTP 403. Fault: caller.

Setting a space's Git source, and the other actions that change where a
space's code or credentials come from, need a token from `openseat login`
whose sign-in was within the last 15 minutes. A token made with `openseat
tokens create`, such as one for automation, is never enough: a stolen
automation token must not be able to point a space at another repository.

The message says which case it is:

*   "Your sign-in is more than 15 minutes old": sign in again.
*   "This token carries no recent sign-in": the token was made with
    `openseat tokens create`, or `openseat login` was approved in a browser
    whose own sign-in was not recent. A plain "Sign in with ..." at a
    provider is never recent, nor is a browser session older than 15
    minutes.

A token is also made on the account page, [Your API
tokens](account-pages.md), which asks for your password again, or for a
sign-in at your provider within the last five minutes. If it says that your
account cannot make a token there, make it with the command line:
`openseat login`, then `openseat tokens create`.

Run `openseat login --fresh` and try again within 15 minutes. The approval
page asks for your password again, or sends you to sign in again at your
provider, but only a provider the operator set `fresh_sign_in = true` on.
An account whose only way to sign in is an `oauth2` provider, or a provider
that is not set, cannot prove a recent sign-in; use a local password or an
`oidc` or `saml` provider that is set. See [When a sign-in must be
recent](sign-in.md#when-a-sign-in-must-be-recent).

### `source.invalid`

HTTP 400. Fault: caller.

The repository, ref or path of `openseat source set` breaks a rule: an empty
part, `.` or `..` as a part, a character other than letters, digits, `.`,
`_`, `-` (and `/` between parts), a ref that begins with `-` or `refs/`, a
commit id instead of a branch or tag, or a path that begins with `/`. See
[deploy-from-git.md](deploy-from-git.md).

### `source.not_set`

HTTP 409. Fault: caller.

The space has no Git source, so there is nothing to deploy from. Set one with
`openseat source set`, or deploy the directory with `openseat deploy`.

### `source.changed`

HTTP 409. Fault: caller.

The space's source is no longer the integration, repository, ref and path
the deployment expected: someone changed it since it was read, or the
`--expect-*` options of a script name another. Nothing was fetched. The
answer's `detail` holds the current source and who set it; check it with
`openseat source show` and deploy again if it is the one to deploy.

Without a terminal, `openseat deploy --from-source` stops before asking the
Hub when someone else set the source since you last deployed from it: the
message says so and names `--accept-source`. In CI, give the four
`--expect-*` options instead.

A deployment from a source that names no integration, as a CLI older than
the Hub sends, is `400` `request.invalid`: install the CLI release that
matches the Hub.

### `source.connection_missing`

HTTP 409. Fault: caller.

You have no working connection to the source's integration: you never
connected, you disconnected, the administrator changed the integration's
scopes, or the service refused to renew the connection. Connect on the
account page, `/auth/account` on the Hub, and try again. A deployment from a
source always uses the connection of the person who asks for it.

### `source.not_found`

HTTP 422. Fault: caller.

The service has no branch or tag of that name in the repository, the
connected account cannot see the repository, or the directory `path` is not
in it at the resolved commit. A branch is looked for first, then a tag.
Check the repository name, the ref and the path, or connect an account
that can see the repository.

### `source.too_large`

HTTP 413. Fault: bundle.

The repository's archive is larger than `limits.source_download`, or the
bundle made from it is larger than `limits.bundle_size`. Keep the
application in a smaller repository, or ask the operator to raise the limit.

### `source.rejected`

HTTP 422. Fault: bundle.

The archive cannot be a bundle: it is not a gzip tar archive, an entry's
name climbs out of the tree, a link points outside it, it holds a hard link
or a device, pipe or other special file, it unpacks to more than four times
`limits.source_download`, or the directory has no `openseat.toml`. The message names the entry or rule. Nothing was deployed
and the active version is unchanged.

### `source.unavailable`

HTTP 502. Fault: operator.

The service could not be reached, did not answer in time, or answered
something the Hub does not understand (a commit id that is not 40 or 64
hexadecimal digits, for one); or the download was redirected to a host that
is not one of the service's download hosts, more than three times, or to a
private address; or it took longer than `limits.source_download_time`. The
message says which. The operator checks the Hub's network,
`server.outbound_proxy`, `integrations.download_hosts`,
`integrations.allow_private_hosts` and `limits.source_download_time`.

### `source.follow_disabled`

HTTP 409. Fault: operator.

The source was set with `--follow`, and the operator does not let spaces
follow their source: `sources.follow` is `false`. Set the source without
`--follow` and deploy with `openseat deploy --from-source`, or ask the
operator. See [deploy-from-git.md](deploy-from-git.md#following-a-branch).

### `source.follow_owner_integration`

HTTP 409. Fault: caller.

A space cannot both follow its source and have an integration attached as
`owner`: every push would either be approved for the owner's token or stop
the job until the owner approves it. Either the source was set with
`--follow` on a space with such an integration, or an integration was
attached as `owner` to a space that follows its source. Detach the
integration, or turn following off with `openseat source unfollow`, first.

## The Hub socket, consent and approval

These codes are answers on a unit's Hub socket (see
[hub-socket.md](hub-socket.md)), except `integration.attach_refused`, which
the API gives. An application should show the viewer the `url` of an
answer that has one, and should not retry the others in a loop.

### `integration.attach_refused`

HTTP 409. Fault: caller.

The integration cannot be attached to this space in the way asked:
`owner` on a space that is not a job, `owner` when the owner has no
connection to the integration, or `viewer` in `host` mode on a space
without a custom domain (any other space on the content host could act as
the viewer there). Attach a custom domain first, or attach the integration
in another way.

### `integration.not_attached`

HTTP 403. Fault: caller.

The space has no integration of this name attached in a way that fits the
request: it is not attached, it was detached or removed, or it is attached
in another way (a `service` integration asked for as `viewer`, for
example). The space's owner attaches it with `openseat integrations
attach`; in a galaxy's space, whoever may deploy there does. A galaxy's space
is never given an owner's token.

An integration for viewers on a space in `host` mode also answers this
while the space has no custom domain: its addresses then share one origin
with other spaces (B12). Add a custom domain to the space, or detach it.

### `integration.identity_invalid`

HTTP 403. Fault: caller.

The identity token is missing, was altered, was issued for another space,
or the viewer's content session has ended. One answer for all of these.
Send the value of the `X-OpenSeat-Identity` header of the request the
application is handling, unchanged; an instance started with
`identity = "start"` must send it too. When the viewer signed out, they
sign in again by opening the space.

### `integration.not_connected`

HTTP 409. Fault: caller.

The viewer, or for an `owner` attachment the space's owner, has not
connected an account to the integration. The answer carries a `url` on the
Hub host: send the viewer's browser there to connect and agree.

### `integration.reconnect_needed`

HTTP 409. Fault: caller.

The connection must be made again: the integration's scopes changed, or
the service refused to refresh the token. Send the viewer to the answer's
`url`, or connect again on the account page.

### `integration.consent_needed`

HTTP 409. Fault: caller.

The viewer has not agreed that this space may act as them, or their
agreement lapsed: it was withdrawn, the space has a new owner, the members
or the roles of the galaxy that owns the space changed, or the
viewer connected another account or was granted other scopes. Send the
viewer to the answer's `url`.

### `integration.owner_approval_needed`

HTTP 409. Fault: caller.

The space's current state (its active version, settings and secrets) is
not one its owner put in place or approved, or the owner's account is
disabled or no longer owns the space. The token is judged for the whole
space: it is also withheld while a deployment is under way, and while any
instance or run of the space was not made from the approved state (an
instance of an earlier version, or a unit the Hub adopted after a restart).
See `docs/hub-socket.md`. After checking what changed, the owner runs
`openseat integrations approve <space>`; once the old units have ended or
been restarted, the token is handed out again.

### `integration.unavailable`

HTTP 503. Fault: operator.

The external service did not answer while a token had to be refreshed and
the stored token has ended, or the Hub could not decide because its
database could not be read. Try again later; check the Hub's log and the
service's status.

### `hub.self_access_off`

HTTP 403. Fault: caller.

The space asked for its own state on its Hub socket, and its owner has not
switched that on. The owner runs `openseat settings <space> --self-access
on`.

### `request.too_large`

HTTP 413. Fault: caller.

The body of a request on a Hub socket was larger than 16 KiB. Requests on
the Hub socket are small JSON objects; send only the fields they take.

### `request.rate_limited`

HTTP 429. Fault: caller.

More requests on a Hub socket than allowed: 10 a second per unit, with
bursts of 20, and five times that for all units of a space together. Keep
a token until its `expires_at` instead of asking for every page.

### `request.timeout`

HTTP 408. Fault: caller.

An upload was too slow: no bytes in its first minute, less than
`limits.upload_min_per_minute` (64 KiB) in a minute after that, or longer
than `limits.upload_time` (2 hours) in all. Nothing of it was kept.
Send it again, from a faster or steadier connection, or ask the operator
to change those limits in `[limits]` of the Hub's configuration.

This applies to `openseat deploy` as well: a bundle that takes longer
than `limits.upload_time` to send is ended. The CLI shows this answer
when it can read it. When the Hub ends the upload while the CLI is still
sending, the CLI may see only a connection that was reset or closed; it
then says that the Hub may have refused the upload as too slow or too
long.

## Galaxies and volumes

Galaxies own spaces together, and volumes hold files that their spaces share.

### `galaxy.not_found`

HTTP 404. Fault: caller.

There is no galaxy of this name, or you may not open it: the answer is the same for both. Check the name. If it is right, ask an owner of the galaxy to add you as a member.

### `galaxy.space_not_in`

HTTP 404. Fault: caller.

There is no space of this name in the galaxy, or you may not open it: the answer is the same for both. Check both names. `openseat status --space <space>` shows the owner of a space you may open.

### `galaxy.not_empty`

HTTP 409. Fault: caller.

A galaxy is deleted only when it has no spaces and no volumes. Delete or move out its spaces, delete its volumes, and wait until the volumes are removed.

### `galaxy.last_owner`

HTTP 409. Fault: caller.

The change would leave the galaxy without an account that is its owner itself, not through a group, and that is not disabled. Make another account an owner first.

### `galaxy.cluster_mixed`

HTTP 409. Fault: operator.

A node of the cluster has galaxies turned off while this one has them, and the message says so: give `galaxies.enabled` the same value on every node, and try again.

Otherwise a node of the cluster runs a release that does not know galaxies. Finish the rolling upgrade, so that every node runs the new release, and try again. The message names the nodes to a caller who holds `server.status.read`. Do not start a node of the older release again afterwards: see [Galaxies in a cluster](./upgrade.md#galaxies-in-a-cluster).

### `galaxy.owner_attachment`

HTTP 409. Fault: caller.

The space has an integration that uses its owner's own account, and a galaxy has no such account. The message names the integrations. Detach them, then move the space.

### `galaxy.at_limit`

HTTP 409. Fault: caller.

The galaxy has as many spaces, volumes or members, or as much storage, as it may have, or the Hub has as many galaxies as it may have. The message names the limit. Delete what is not needed. Some limits are fixed: a galaxy never has more than 1,000 members or 100 volumes. An administrator can raise a bound that is set for the galaxy, up to the fixed limits.

### `galaxy.turned_off`

HTTP 403. Fault: operator.

The Hub has galaxies turned off, so everything about galaxies, their volumes and the offers of their spaces is refused. The answer is the same whether or not there is what you named. An operator turns galaxies on: take `enabled = false` out of `[galaxies]` in the configuration, on every node of a cluster, and restart the Hub. See [Turning galaxies off](./galaxies.md#turning-galaxies-off).

### `space.galaxy_owned`

HTTP 409. Fault: caller.

A galaxy owns the space, and what you asked is an act of one person who owns a space, such as attaching an integration as its owner. No account can do it for a galaxy's space. Use a service integration, or move the space out of the galaxy.

### `volume.not_found`

HTTP 404. Fault: caller.

The galaxy has no volume of this name. Check the name.

When a deployment or a run fails with this code, a volume that the space mounts is deleted or being removed. The message does not name it, because not everyone who reads it may read the settings of the space. The page of the space names its volumes to who reads its settings, and the log of the server names the one that stopped the start.

### `volume.in_use`

HTTP 409. Fault: caller.

Spaces still mount the volume, so it is not deleted. The message names them. Unmount it in each, then delete it.

The same code answers when shared writers are turned off while several spaces write, or while one does and another one of before may still. Let one space write, and mount the volume read-only in the others.

### `volume.backend_mismatch`

HTTP 409. Fault: caller.

A volume belongs to one kind of backend, and a `podman` volume to one backend. The space runs on another one, or was never deployed and has no backend yet. Mount a volume that was made for the backend of the space, and deploy a new space first. A space that mounts volumes is not moved to another backend: unmount them first. The answer says how many there are, and names them to who holds `space.settings.read` in the space.

### `volume.writer_taken`

HTTP 409. Fault: caller.

Another space already mounts the volume to write, and the volume allows one writer. Mount it read-only, or turn on shared writers for the volume if its programs can write at the same time.

The space may also have given the volume up already, while something of it can still write. The message then says what is waited for, such as an instance that still serves, a run, or a node by its name. Try again when that has ended. A node that was declared gone or started again counts for one hour, and one that stopped and left its instances running for 24 hours at most: see [who may still use a volume](./cluster.md#who-may-still-use-a-volume).

### A volume that stays although it was to be removed

The event `volume.removal_delayed`: a volume was to be removed more than a day ago, and its files are still there. The event says why. Either a space or a node may still use it, which the event names: wait, stop what is named, or see [who may still use a volume](./cluster.md#who-may-still-use-a-volume). Or the backend does not answer or refuses the removal: do what its message says. The Hub tries again by itself.

### `volume.no_room`

HTTP 409. Fault: operator.

The quotas of all volumes together would be larger than the file system of `storage.volumes_dir`. Ask for a smaller quota, delete a volume that is not needed, or give the file system more space.

### `volume.unsupported`

HTTP 409. Fault: operator.

The backend cannot give this galaxy volumes. The message says why: for example the helper is older than the Hub, the Podman set-up is an older version, or the kind of backend has no volumes. Do what the message names, then try again.

### `volume.quota_unavailable`

HTTP 409. Fault: operator.

The file system of `storage.volumes_dir` cannot stop a program at a quota, and the Hub does not accept quotas that are only measured. Use XFS, or ext4 with `prjquota`, and set `storage.project_ids`; or set `storage.measured_quotas = true` if a volume may fill its disk.

### `volume.over_quota`

HTTP 409. Fault: caller.

The volume holds more than its quota, or could not be measured. A new mount that writes and a lower quota are refused until it holds less. Delete files in it, or raise its quota.

### `volume.path_invalid`

HTTP 400. Fault: caller.

The path of a mount is not one that is allowed. It lies under `/mnt` and has one to four parts of lower-case letters, digits, `.`, `_` and `-`, none of which starts with a `.`, is `shim` or begins with `openseat`; for example `/mnt/shared`. Two mounts of a space cannot have the same path.

### `volume.too_many`

HTTP 400. Fault: caller.

A space mounts at most 8 volumes. Unmount one first.

### `offer.not_found`

HTTP 404. Fault: caller.

There is no offer of this space to you, or, when you withdraw one, to anybody. It may have been withdrawn, declined or accepted already, or the account that made it may not offer the space any more. Ask somebody of the galaxy to offer it again.

### `offer.expired`

HTTP 409. Fault: caller.

An offer of a space can be accepted for seven days, and this one is older. Ask who offered it to offer it again.

## Schedules

### `schedule.invalid`

HTTP 400. Fault: caller.

The schedule is not five cron fields of the form [schedules](schedules.md)
describes, a value is out of its range, a step is on a single number, the
time zone is not an IANA name the Hub knows, or no date matches the day
and month fields (`0 0 30 2 *`). The message names the field. As a
deployment's error, `[job]` of the project file holds it; `timezone` or
`missed` without `schedule` is this error too.

### `schedule.too_frequent`

HTTP 400. Fault: caller.

The schedule fires more often on a day than
`limits.schedule_firings_per_day` allows, counted as its matching minutes
times its matching hours (288 unless the operator changed
it: one every five minutes). Fire less often, or ask the operator.

### `schedule.not_job`

HTTP 409. Fault: caller.

Only a script or a document can have a schedule; the space is a service.
Remove `schedule`, `timezone` and `missed` from `[job]`.

### `schedule.not_set`

HTTP 404. Fault: caller.

The space has no schedule to show, remove, pause or resume. Set one with
`openseat schedule <space> "<fields>"` or in the project file's `[job]`
table.

### `mail.invalid`

HTTP 400. Fault: caller.

An entry of a mail list is neither `owner`, `collaborators` nor `viewers`
and not one plain address: letters, digits and `._+-`, an `@` and a
domain. A display name, quotes, a comment, an address in brackets or a
line break is refused. A list may hold at most 20 addresses. See
[mail](mail.md).

### `mail.recipient_not_allowed`

HTTP 400. Fault: caller.

The address is not in a domain the operator lists in
`email.allowed_domains`. The domain must be listed exactly: a subdomain of
a listed domain is not allowed. Name a Hub user by role instead, or ask
the operator to add the domain.

### `mail.not_configured`

HTTP 409. Fault: operator.

The Hub has no SMTP server: `email.host` is not set. Mail settings cannot
be set and no mail can be tested until the operator configures one (see
[mail](mail.md)).

### `mail.not_job`

HTTP 409. Fault: caller.

Only a script or a document has runs that can be mailed about; the space
is a service.

## Compatibility (stage 3b)

### `space.no_type`

HTTP 409. Fault: caller.

The space has no type yet: it was created without one, and nothing has
been deployed to it. Only its title can be changed. Deploy a bundle to it;
the first deployment gives the space its type, and its settings can be
changed after that.

### `space.external_name_taken`

HTTP 409. Fault: caller.

You already own a space with this external name. External names are the
names other programs, such as a client written for another server, give a
space; each owner may use a non-empty name once. Use another name, or
deploy to the space that has it.

### `foreign.format_unknown`

HTTP 400. Fault: caller.

The Hub has no converter for the format named in `?format=`. Check the
spelling, or upload a bundle of this Hub instead.

### `foreign.not_held`

HTTP 404. Fault: caller.

The space does not hold this foreign bundle. A held archive is deleted
when a deployment has used it, when the same person uploads another to the
space (unless a deployment still needs the first), and an hour after its
upload, unless a deployment still needs it. Only the person who uploaded it may deploy it.
Upload the archive again and deploy the new one.

### `foreign.convert_timeout`

HTTP none. Fault: bundle.

The `convert` phase of a deployment took longer than the time a plan may
take (60 seconds by default) and was given up. The held archive is kept,
so the deployment can be started again without an upload within its hour.
A large archive takes longest: leave out files the content does not need
and publish again. If a small archive takes this long, the operator looks
at the host's load.

### `connect.manifest_invalid`

HTTP none. Fault: bundle.

The converted archive's `manifest.json` is missing or cannot be read. The
deployment log says what is wrong. Publish the content again with a
current client.

### `connect.mode_unsupported`

HTTP none. Fault: bundle.

The archive is of a kind of content this Hub cannot run. The deployment
log names the kind.

### `connect.requirements_unsupported`

HTTP none. Fault: bundle.

The archive's package list uses something this Hub cannot install, such as
an option of the package file it does not read. The deployment log says
which line.

### `connect.resolve_failed`

HTTP none. Fault: bundle.

The Hub could not choose package versions for the archive's package list.
The deployment log has the resolver's message. Add a lockfile to the
content and publish it again.

### `connect.lockfile_missing`

HTTP none. Fault: bundle.

The archive names no package versions and the Hub cannot make a lockfile
for it. Publish the content with its lockfile.

### `connect.package_source_unsupported`

HTTP none. Fault: bundle.

A package of the archive comes from a source this Hub cannot install from.
The deployment log names the package.

### `connect.disabled`

HTTP 409. Fault: operator.

A token for Posit Connect's clients (`openseat tokens create --connect`, or
the account page) was asked for, and the Connect extension is off. Such a
token works only with the extension. The operator switches it on with
`[extensions.connect] enabled = true` (see
[from-connect.md](from-connect.md)); until then, publish with the Hub's own
CLI.

### `params.invalid`

HTTP 400. Fault: caller.

A job's parameters break a rule. As the error of a deployment's plan
phase, `[params]` in the project file is at fault: a name, a type, a
default or a choice, more than 32 parameters, `[params]` on a service, a
content type that takes no parameters, or a bundle that carries a cache,
Quarto's `_freeze/` or a file `.openseat-params.json` at its top. The
message names the parameter and the rule, never the value. See
[project-file.md](project-file.md#params).

A space whose Connect client publishes documents keeps the declarations of
its active version, and a publish of a type that takes none fails with
this code each time. A deployment with the Hub's CLI whose project file
has no `[params]` clears the declarations.

As the answer to a request for a run (`openseat run --param`), a value
breaks its parameter's rule: an unknown name, a value of the wrong type
or outside `choices`, a string longer than 1024 bytes or with a control
character, or values for a space that declares no parameters. See
`openseat params <space>` for the declarations.

### `params.owner_only`

HTTP 403. Fault: caller.

A run with values was asked for on a space with an integration attached
as `owner`. Only the space's owner gives values there, because the run
acts with the owner's account. Start the run without `--param`, or ask
the owner to start it.

### `params.use_variant`

HTTP 409. Fault: caller.

Values were given for a run of a document. A document's runs publish its
output, which has one set of values; values for one run are for scripts
only. A document is rendered with other values by declaring a variant.

### `variants.invalid`

HTTP 400. Fault: caller.

A document's variants break a rule. As the error of a deployment's plan
phase or of a rollback, `[variants]` in the project file, or the settings
kept, is at fault: a name, a value that fails its parameter's check, a
parameter the version does not declare, variants on a type that publishes
no output or takes no parameters, or more variants than the server
allows (`limits.run_queue` less one, and at most 32). A space that has
more variants than a lowered limit allows keeps them, but may not add
one. The message names the variant and the parameter, never the value.

As the answer to a request for a run, `variant` and `params` were given
together. A variant's values are in the project file.

### `variants.unknown`

HTTP 404. Fault: caller.

A run of a variant, or the outputs of one, were asked for, and the
space's settings have no variant of that name. The variants are those of
the project file of the active version, or the settings it kept.
`openseat variants` lists them. A variant that a deployment removed is
unknown, though the Hub keeps its outputs for seven days.

### `backend.unknown`

HTTP 400. Fault: bundle.

The project file's `[backend] name` names no backend of this Hub. The
names are those of the `[[backends]]` entries of the Hub's
configuration; a Hub without the table has one backend, `default`.
Remove `[backend]` to use the space's backend, or name one that exists.

A deployment of a space whose own backend is no longer in the
configuration fails with this code too. Put the backend's entry back in
`[[backends]]`, with the same name and kind, and restart the Hub.

### `backend.closed`

HTTP 409. Fault: caller.

The backend is closed for new spaces. A space's first deployment to it,
or a move to it, is refused; spaces already on it go on as before. Name
another backend, or ask an administrator to open it.

### `backend.not_allowed`

HTTP 403. Fault: caller.

The backend admits only members of the groups its `publishers` lists,
and the user who started the deployment, the rollback or the rebuild is
not one of them. Name another backend, or ask an administrator to add
you to one of the groups.

### `backend.mismatch`

HTTP 409. Fault: caller.

The project file names a backend that is not the space's, or a rollback
was asked for to a version made on another backend. A space stays on
the backend of its first deployment; only a rebuild moves it, which needs
`server.rebuilds.manage` (`openseat admin rebuild --to-backend`).
Change `[backend] name` to the space's backend, or remove it. `openseat
status <space>` shows the space's backend.

### `backend.stopped`

HTTP 503. Fault: operator.

The space's backend was stopped by an administrator. Its spaces answer
with an error page that says they are unavailable, and nothing is
started on it: no instance, no run, no deployment, no rebuild. An administrator
opens it again with `openseat admin backends open <name>`.

### `backend.missing`

HTTP 503. Fault: operator.

The space's backend is recorded in the database but no longer in the
configuration. Its spaces are not started, and their deletion is
refused, until the `[[backends]]` entry is put back with the same name
and kind. Put the entry back, restart the Hub, and move the spaces off
it before removing it again.

Deleting a space that was deployed before the upgrade to stage 4 and was
never given a backend is refused with this code too: its data is on a
backend nothing names. Stop the Hub, run `openseat-hub backend assign
<name>`, start the Hub, and delete the space again.

### `backend.weaker`

HTTP 409. Fault: caller.

A move was asked for to a backend that lacks a protection the space's
backend has, for instances or for builds. The answer names the
protections. Choose another backend, or confirm with `--allow-weaker`.

### `backend.is_default`

HTTP 409. Fault: caller.

The default backend cannot be closed: a space that names no backend
goes there. Make another backend the default first (`default = true` in
its `[[backends]]` entry, then restart the Hub), then close this one.

### `safeguards.backend_unprotected`

HTTP 409. Fault: operator.

A backend of this Hub is unprotected: content on it could read what
the Hub stores. There are two cases.

- The backend runs content as the Hub's own user, without separating it
  from the Hub or from other spaces (the `process` kind). This is a test
  installation, and it cannot hold secrets, integrations or connections.
- A `systemd` backend whose probe found `distinct_identity` missing or
  partial, or `fs_isolation` missing, for instances or for builds. Run
  `openseat-hub check`: it says which protection is missing and why. Fix the host (see
  [`[isolation]`](configuration.md#isolation)), then restart the Hub so
  that it probes again. `check` records nothing: once its own probe
  finds present what the Hub recorded missing, it says that the running
  Hub keeps it missing until it is restarted.

While that lasts the Hub stores no secret, creates no integration,
stores no connection and releases no external token. Deleting them
stays allowed. An operator who accepts that every publisher gets every
external token sets `[safeguards] allow_unprotected = true`, which is
accepted only for a Hub reached on this machine.

The rule is the Hub's, not the space's: content on an unprotected
backend can reach every unit's Hub socket and read the database, so a
space on another backend is refused too. The answer's `detail.backend`
names the backend, the space's own when it is the unprotected one. A
space recorded on a backend that the configuration no longer names is
refused the same way, even when the Hub's own backends are protected:
nothing is known of what its content can read.

**The Hub does not start.** A Hub whose `process` backend is
unprotected also refuses to start while its database holds a secret,
an integration or a user's connection, or while its configuration names
a credential file (`server.tls_key`, `content.tls_key`, the key of an
entry of `content.certificates`, `email.password_file`, an
`auth.providers` `client_secret_file`). The message names each. Since
such a Hub refuses to store them, the data came from one of two places:

- a restored or copied database, from a Hub with a protected backend;
- this Hub, while `[safeguards] allow_unprotected` was on.

There are two ways out:

1. Delete them. Start the Hub once with `[safeguards] allow_unprotected
   = true` (it needs a loopback `server.listen` and `server.hub_host =
   "localhost"`), then, as an administrator, who acts as an owner of
   every space:
   - list each space's secrets by name with `openseat secrets list
     --space <space>` (the message names the spaces that hold some) and
     remove each with `openseat secrets unset NAME --space <space>
     --force`. `--force` stores the removal first and opens no other
     secret and tries no instance, so it works on a database copied
     without its keys and for a space recorded on a backend the
     configuration no longer names; without it the Hub opens the
     space's other secrets and tries an instance first, which can fail
     there;
   - remove the integrations with their connections (`openseat admin
     integrations delete <name> --yes`);

   then remove the setting again. A test shows this on a database
   copied without its keys
   (`the_way_out_of_the_start_refusal_works_on_a_database_without_its_keys`).
2. Start from an empty data directory.

Remove a credential file from the configuration; a test installation
holds no TLS key, mail password or client secret of value. To keep them,
use a backend that keeps content from the Hub's user, such as
`systemd`.

A `systemd` backend never refuses the start: until a probe has decided
its protections they are pending, which makes nothing unprotected. A
probe that finds one missing later withholds as above, writes the event
`backend.unprotected` and logs an error; the Hub goes on. The Hub probes
again while `distinct_identity` or `fs_isolation` is undecided, whatever
`require` says.

**Values the Hub made.** The Hub can hold values that it made for a space
itself, such as the [`SECRET_KEY_BASE`](./content-types.md#elixir) of a
Phoenix application. They are sealed like secrets, but these rules do not count
them: such a value does not stop the start, does not hold a space back from a
move, and is not in the counts that `check` and `admin status` show. Nobody
entrusted the Hub with one, and it opens nothing outside its own
application. A Hub that counted them would refuse to start again after it had
made one. They are not safe there, though: content on an unprotected backend
can read them, and with a `SECRET_KEY_BASE` it can forge sessions of that
application.

**What a probe decided stays decided until a probe decides it again.**
A probe that fails (the helper stopped or does not answer) or that does
not get to a protection's attempts changes nothing the safeguards read,
and is not recorded. At start each backend begins from its last recorded
check, so a Hub restarted while the helper is down keeps withholding
what it withheld before; a protection is pending only where no probe
ever decided it. What a probe decided is recorded before the Hub acts on
it: a probe that finds a protection present again lifts nothing until
it is recorded, and when the database cannot record it the Hub logs an
error and keeps withholding. A recorded check that cannot be read (a
damaged row, an older format) holds `distinct_identity` and
`fs_isolation` missing until a probe decides them, and says so in the
log, in `check` and in `admin status` ("the last recorded check cannot
be read"). `openseat-hub check` says `as decided by an earlier probe
(<protection> at <time>)`, the time of the probe that decided it, not
of a later one. In `openseat admin status`, a protection the backend
declares pending now is shown `PENDING`, with when it was last decided,
never as present: a deployment that requires it is refused as pending.
A protection the safeguards hold missing or partial is shown `held`
with its reason, also while the backend declares it present again and
no probe that found so was recorded. `established at` is the time of the last probe that answered. A
database from stage 3d holds no recorded check, so the upgrade starts
with nothing decided.

**What was stored before.** Secrets, integrations and connections the
Hub held before a backend was found unprotected are not deleted, and
secrets are still given to the instances and runs of their spaces.
Content on that backend may have read them. The error in the log, the
event (`detail.held`), `openseat-hub check` and the warnings of
`openseat admin status` say how many spaces hold secrets, by name, and
how many integrations and users' connections the Hub holds, never a
value or a secret's name. Treat them as readable by any content there
and replace them: new values for the secrets, a new client secret at
each provider, and each user connecting again. None of these warnings names
the values the Hub made; treat those of every space as read too. `openseat-hub
rotate-keys` does not replace them: it seals the same values under a new key.
To replace the `SECRET_KEY_BASE` of an application, its publisher sets a secret
of that name, once the space is on a backend that is not unprotected: before
that the Hub refuses every secret, and content could read the new value too.
The instances are replaced, the secret is used from then on, and visitors sign
in again. Do not remove that secret later: the Hub's old value would come back.

To watch for it: the gauge `openseat.backend.unprotected` counts, for
each backend (attribute `backend`), the protections it lacks; it is 6
for `process`. It keeps the count the last probe that decided them
found while a later probe leaves them pending, so 0 means that no
protection was ever found missing or partial, not that one was found
present: a backend whose helper never answered reads 0 too (its log
says so each time it is tried). The event `backend.unprotected` is
written at each start for each unprotected backend, and when a probe
newly finds one. After each probe that answered the Hub records what
the backend established; `openseat-hub check` shows when, in its
`safeguards:` section, and `openseat admin status` lists each backend.

**A first deployment and `public`.** While the safeguards apply, a first
deployment whose project file says `[access] visibility = "public"` is
refused in its plan phase with `isolation.protection_missing`, as
`openseat access visibility public` is, before anything is built: for an
upload, a followed push and a foreign bundle alike.

### `rebuild.in_progress`

HTTP 409. Fault: caller.

A rebuild is already running; there is one at a time. Wait for it to
end, or cancel it with `openseat admin rebuilds <id> --cancel`. The
answer's `detail.rebuild` is its id. A rebuild that a stopped Hub left
running goes on when the Hub starts again. A rebuild that runs but does
not move on is taken up again by this answer and by
`openseat admin rebuilds <id>`.

### `backend.image_unknown`

HTTP 400. Fault: bundle.

The project file names an image in `[backend] image = "<name>"` that the
configuration of the space's backend has no `[[images]]` entry for. Use
one of the names `openseat admin images` lists, or leave the key out and
let the Hub choose the first usable image whose interpreters match the
lockfile. Raised once the `podman` kind deploys (stage 4.3).
`openseat admin rebuild --image <name>` is refused with this code, with
the names the backends have, when no backend has an image of that name.

### `backend.image_unusable`

HTTP 409. Fault: operator.

The image a deployment chose is recorded as unusable: the Hub's
self-test container could not run in it, an interpreter the
configuration names is missing or reports another version, the
runtime's inspect gives it another architecture or system than the
host's, or its configuration carries a label under the prefix
`openseat.`. `openseat-hub check` shows the reason. The verdict is stored
with the image id and the `[[images]]` entry as it was when the id was
first seen: fix the image and build it again (a new id, examined when the
Hub next starts or deploys), and list it in `[[images]]`. A changed entry
for an id already recorded does not change its record; `check` says so.
`openseat-hub check --again` examines every id again but stores nothing.
Two entries that resolve to one id are refused with this code, naming
both. An R environment on a `podman` backend is refused with this code
too in this release, when the deployment is planned: no R image has been
tried with the backend yet. Deploy R content on a backend of another
kind.

`openseat-hub detect-interpreters --image` gives this code when its
container did not end within its wait, or answered more than its bound
allows; the message names the bound. A program of the image that does
not answer to `--version`, or prints a great deal, is the cause: list
the image's interpreters in its `[[images]]` entry by hand.

### `backend.image_missing`

HTTP 503. Fault: operator.

The runtime does not have the image a deployment chose, or no longer
has an image id that a version needs: it was never loaded as the runtime
user, or someone removed it (`podman rmi`, `podman image prune -a`). The Hub never pulls
and never removes images. A build or a start that needs the id is
refused with this code, also for an environment that was built before.
Load the image again with the same id (`podman load` keeps the id), or
deploy again so that a current image is chosen. A container that could
not be made for another reason that the runtime calls "not found" is not
this code: the backend asks about the image itself after such an answer,
and only the image's own "not found" makes it `backend.image_missing`.

The backend keeps each id with a tag of its own,
`localhost/openseat/keep/<installation>:<id>`, from the moment a
deployment chooses it and at every start on it, so that
`podman image prune` leaves it. It removes only tags in its own
installation's name, and old-form tags (`localhost/openseat/keep:<id>`)
it recorded in `<data dir>/podman-images/keep-tags.json`;
`openseat-hub check` names old-form keep tags it did not add, which stay.
At each housekeeping (at the start, then every hour) it says in its log
which needed ids are gone. A space whose active version is on such an id
shows `platform_changed` with the detail `image_missing`.
`openseat admin images` lists the ids and the spaces on them, and
`openseat admin rebuild --image <name>` moves the spaces onto the
image's current id. `openseat admin rebuild --image` is refused with
this code when the image's current reference is not in the runtime's
storage.

### `backend.runtime_unavailable`

HTTP 503. Fault: operator.

The Podman socket of a `podman` backend does not answer. Running
instances are not affected; new starts wait and are tried again.
Check that the runtime user's `podman.socket` is active and that its
socket is at the configured `socket` path. While it does not answer at
the Hub's start, every protection of the backend stays `Pending` and
nothing starts on it; an instance whose state cannot be read is never
counted lost for that alone. If the runtime user's manager
restarted, Podman's state may need repair: run the commands that
`openseat-hub containers recover --print` prints, as root.

A run shown as `queued` with this code waits because the backend cannot
yet remove what an earlier start of the same run left: a stopped
container, or the run's directories. The message has the backend's
words. Nothing of the run runs, no attempt is used, and other runs of
the job start meanwhile; under `concurrency = "skip"` later requests
are skipped while it waits, as behind any unfinished run. The Hub asks again by itself, after 30 seconds
and then at most every 10 minutes, and its log has a warning at each
try. Look there for what holds the removal; cancel the run if it is no
longer wanted.

On a `kubernetes` backend the code is also the refusal of a start while
the backend starts no content for one of two reasons the message names:
a probe pod could not run, so its protections are not established; or
the AppArmor profile does not let content run as it must (a workload
could not signal its own child, or the launcher was refused the signal
that ends a workload). See
[the protections](./kubernetes.md#the-protections-and-how-they-are-established).

On any kind of backend, a start is also refused with this code while the
data directory does not answer, so that the Hub cannot see whether the
environment is there (a shared directory of a cluster). Look at that
directory; the next start asks it again.

### `backend.runtime_refused`

HTTP none. Fault: operator.

The Hub checked the runtime of a `podman` backend at start or in
`openseat-hub check` and refused it; the backend starts nothing. The
message names the fact: the socket directory or socket has the wrong
owner or mode, the socket is served by another uid, Podman is older than
4.9.0 or not a tested version (set `accept_version` in
`[backends.podman]` to accept exactly that version), the runtime is not
rootless, the host is not on cgroup v2 with the systemd cgroup manager,
a controller is missing, SELinux is enforcing, a tree of the set-up has
the wrong owner or mode, a stored container-side id lies outside
`space_uids` or inside `build_uids`, a host address is missing from
the network rules, or the Hub sees no source of liveness. For the last,
the message names `ProtectProc=`, `PrivatePIDs=` and
`ProtectControlGroups=`: a drop-in that sets them stricter than the
packaged unit hides `/proc`, the signal and the cgroup scope alike;
remove it, or give the unit back the packaged settings. `openseat-hub containers setup --print` prints what the
set-up should be.

When the Hub finds that it sees no source of liveness only after it
started, at the first container it starts, the backend refuses its
runtime from then on. A run shown as `queued` with this code waits for
that: nothing is wrong with the run, and it starts, with no attempt
used, when the refusal has ended. A deployment or a rollback of a
document fails with this code at once while the refusal stands; deploy again when the refusal
has ended. The refusal ends when a source sees a container of the Hub's:
the Hub tries again by itself, at once and then at most every 5 minutes,
and lets one start through as the test each time. A run that is the
test has the beginning of its script run each time, and is then stopped.
Correct the unit's settings first, then restart the Hub. A restart
before the unit is corrected changes nothing: the first start after it
is the test again, is not seen, and the runs wait as before.

Just after a Hub's start, the same code can answer a start though no
refusal stands: the message says that the start waited for the test of
the sources of liveness on another start, and was not made. Such a
start waited 15 seconds for a container that was being tested. Nothing
was started and nothing is wrong: a run waits again with no attempt
used and is asked again 15 seconds later; an instance's start is no
crash. A deployment asks for its new instance, or for a document's
render, once more, and fails with this code only when that start waited
as long too; deploy again then. Those who wait for a page keep waiting
meanwhile.
`docs/podman.md` says more under "A refusal of the runtime after the
start".

At the start of an instance with an allowed network, the same code
refuses the start when the address rules in force miss an address of the
host or a metadata address, when an allow list on the way opens what
they deny, or when the last establishment's probe reached something
(the backend's note says "`allow` is refused on this backend"). Print
and run the rules again (`openseat-hub containers setup --print
--network-rules`), then run `openseat-hub check --again`. It also refuses
a container that Podman made other than asked (the message names each
difference); the container is deleted before it starts.

The same code refuses the start of a space that has a foreign
container: one with the `openseat.` labels of another installation (the
backend's note names it). It is not this Hub's, so the Hub never
deletes it, and the space's removal fails while it is there. Check whose
it is; then remove it as the runtime user (`podman rm -f <name>`).

### `backend.uids_exhausted`

HTTP 409. Fault: operator.

Every container-side id of the `podman` backend's `space_uids` range is
held, or every id of `build_uids` by a running build.

A space's id is held while the space exists and, after it is deleted,
until everything owned by the id has been removed from the host (the id
is then "being released"). Deleting spaces frees their ids only once
their removal has finished: the id goes when the last row of remains for
the space's data ends, and `openseat admin status` names each row that
still waits, with why. A row on a backend that is no longer configured
keeps its id until that backend is configured again; renaming or leaving
out a backend's entry never frees an id.

To make room, widen the range in `[backends.podman]` and restart the
Hub: `space_uids` for spaces, `build_uids` for builds, or lower `[builds]
concurrent`. A range lies within 1,000 to 65,535 without 65,534, holds at
most 50,001 space ids or 1,000 build ids, and the two ranges must not
overlap. The set-up need not be run again: it gives the runtime user
65,536 subordinate ids, which hold every range the configuration
accepts. Never narrow `space_uids` below an id a space holds: the Hub
then refuses to start and names the space.

### `backend.no_capacity`

HTTP 503. Fault: operator.

The cluster of a `kubernetes` backend could not place the pod within the
start time-out, or the content namespace's quota has no room for it. The
message has the cluster's words (which resource is short, or why no node
fits). It is not counted as a crash of the space. Add nodes or raise the
quota; `max_instances` and `max_memory` of the backend's entry should
not exceed what the namespace's quota allows. A start refused because
`max_instances` or `max_memory` themselves are reached is
`node.at_capacity`.

### `backend.forbidden`

HTTP 503. Fault: operator.

The cluster refused the pod of a `kubernetes` backend: an admission rule,
the Pod Security level of the content namespace, or the Hub's rights.
The message has the cluster's words. The Hub's pods meet the chart's
rules as shipped, so look for a rule or a right that was changed, or a
key of the backend's entry (`apparmor_profile`, `space_uids`, the base
definition in `pod_template_file`) that the chart's values do not agree
with. The same code is given when the pod cannot be planned at all (a
directory that is not on the shared volume, an object larger than the
limit): nothing was asked of the cluster then.

### `backend.pod_mutated`

HTTP 503. Fault: operator.

The pod the cluster admitted, or holds now, is not the pod the Hub sent:
a container or a volume was added, a field was changed by a mutating
admission webhook, a mesh's injection or a limit range, the agent
reports another identity than planned, or the agent trusts an authority
the Hub did not give it. The message names the first difference. The pod
is deleted and no secret of the space was sent to it. Exclude the
content namespace from whatever changes pods there (the chart labels it
against injection); see `docs/kubernetes.md`, "What the cluster enforces
in the content namespace".

### `backend.image_wrong_platform`

HTTP 409. Fault: operator.

The pod of a `kubernetes` backend runs on another architecture than the
backend's `architecture`, or the launcher could not execute the image's
command (an exec format error): the image is of another platform. Give
the image's digest for the backend's architecture, or the digest of an
index that holds it.

### `backend.image_changed`

HTTP 409. Fault: operator.

The image a pod of a `kubernetes` backend runs is not the one that was
recorded for its reference: the node reports another image id. The pod
is deleted. Refer to images by digest: a tag can be moved to another
image while pods of the earlier one run.

### `backend.volume_mismatch`

HTTP 503. Fault: operator.

A directory of the shared volume in a pod of a `kubernetes` backend is
not as the Hub made it: the agent reports another owner, group or mode
for it, the cluster could not mount it, or the Hub found it missing or
made by someone else before it planned the pod. The kubelet creates a
missing sub-directory itself, as root, so a directory owned by root
under the volume is one the Hub never made. The pod is deleted before
any secret of the space is sent. The message names the directory. Remove
a stray directory as an administrator of the volume, check the volume's
mount options and its group against `docs/kubernetes.md`, "Storage", and
start the space again.

### `backend.listener_exposed`

HTTP 409. Fault: bundle.

The application in a pod of a `kubernetes` backend listens on an address
other than loopback, which nodes and pods on the host network can reach
whatever the network rules say. The message has the address and the
port. The instance is ended, and it counts as a crash of the space. Make
the application listen on the Unix socket the Hub names, or on
`127.0.0.1`.

### `backend.pod_evicted`

HTTP 503. Fault: operator.

The cluster ended a pod of a `kubernetes` backend to free a node or for
the node's sake (a drain, pressure on the node's memory or disk, a
preemption). It is not counted as a crash of the space; the next request
starts a new instance. A pod ended for exceeding its own memory or
storage limit is the instance's own end, as on other backends.

### `backend.pod_gone`

HTTP 503. Fault: operator.

The pod of an instance on a `kubernetes` backend is no longer in the
cluster and nothing says why: its node was lost, or someone deleted it.
The Hub concludes this only from an answer of the cluster for the pod's
name, or a complete list; an API that does not answer closes nothing.

### `backend.environment_missing`

HTTP 503. Fault: operator.

The environment a space or a job runs from is not on this node: its
directory below `<data dir>/envs` is gone. A backup without `envs/` was
restored, or someone removed it. Nothing was started, and it does not count
as a crash of the application. A start does not build an environment: deploy
the space again, or have an administrator run
`openseat admin rebuild --all`, which does it for every space. The Hub's log
names the environment, and `openseat-hub check` says how many spaces are
without theirs.

In a cluster the shared data directory may only have been away for a
moment. The Hub looks again at the next request, at most half a minute
later, and serves the space once the environment is there. A directory that
does not answer is `backend.runtime_unavailable` instead: whether the
environment is there is not known then.

### `backend.start_interrupted`

HTTP 503. Fault: operator.

The Hub that began to start an instance on a `kubernetes` backend
stopped before it had handed the environment to the pod's agent. The
environment was only in that Hub's memory, so the pod can never run its
workload: the Hub that finds it deletes it. The next request starts a
new instance.

### `backend.authority_rotated`

HTTP 503. Fault: operator.

An instance on a `kubernetes` backend was replaced by a rotation of the
agents' authority (`openseat-hub rotate-keys --agent-authority` with
`--replace`, or `--compromised`): its agent had not confirmed the new
authority. The pod is deleted when the Hub next reaches the cluster, and
the next request starts a new instance.

### `backend.epoch_ahead`

HTTP 503. Fault: operator.

The agent of a pod on a `kubernetes` backend has seen a holder's epoch
that no holder the database knows had, and that the Hub cannot go above:
more than 24 hours ahead of the Hub's clock. The pod is deleted. Check
the clocks of the Hub's hosts and whether a second installation uses the
same content namespace and authority.

### `backend.agent_unbound`

HTTP 503. Fault: operator.

The agent of a pod on a `kubernetes` backend is of a release before the
binding of its first certificate: its certificate carries its one-time
value and no binding to its key. A Hub outside the cluster accepts no
such agent, and a Hub inside accepts one only for a pod made before its
own upgrade. The pod is deleted before anything secret is sent to it. Set
the backend's `agent_image` to an image of the Hub's release or later
(docs/kubernetes.md, "The agent's first certificate, bound to its
one-time value") and start the instance again.

## Webhooks

### `hook.not_found`

HTTP 404. Fault: caller.

No hook answers to this address: the secret is wrong, the hook was removed, rotated or expired, or hooks are off on this Hub (`hooks.enabled = false`). The answer does not say which, so that it tells nothing about secrets that once were. Make a new hook, or ask the space's collaborators for the current address.

### `hook.inactive`

HTTP 403. Fault: caller.

The hook exists, but the person who made it may not start runs of the space now: the account is disabled, must change its password, or is no longer a collaborator of the space. Nothing was deleted; the hook works again when the account's role is back. Rotate it as someone else to take it over.

### `hook.rate_limited`

HTTP 429. Fault: caller.

The hook was called more often than `limits.hook_runs_per_hour` allows in this clock hour; calls that were refused count too. `Retry-After` names the end of the hour.

### `hook.not_job`

HTTP 409. Fault: caller.

Run hooks are for scripts and documents. The space is a service, or a deployment turned it into one.

### `hook.disabled`

HTTP 409. Fault: operator.

Hooks are off on this Hub (`hooks.enabled = false`); none can be made. The operator turns them on.

### `hook.too_many`

HTTP 409. Fault: caller.

A space has at most ten run hooks and one push hook. Remove one first.

### `hook.signature_invalid`

HTTP 401. Fault: caller.

A push hook's delivery did not carry the secret of the hook, in the form the Git service uses: GitHub's `X-Hub-Signature-256`, or GitLab's `X-Gitlab-Token`. Check the secret in the service's webhook settings, and that the content type is `application/json`.

### `hook.not_json`

HTTP 415. Fault: caller.

A push hook takes a JSON body. Choose `application/json` as the content type in the Git service's webhook settings.

### `hook.not_creator`

HTTP 403. Fault: caller.

Only the person who made a run hook, the space's owner or an administrator may rotate it. Anyone who may make hooks may delete one.

### `notify.disabled`

HTTP 409. Fault: operator.

Notifications are off on this Hub (`notifications.enabled = false`). The operator turns them on.

### `notify.not_set`

HTTP 404. Fault: caller.

The space has no notification. The space's owner sets one with `openseat notify`.

### `notify.suspended`

HTTP 409. Fault: caller.

The space's notification is suspended because its owner changed. Rotating its secret or sending a test is refused; the new owner sets an address again with `openseat notify --url <address>`, which makes a new secret and lifts the suspension, or clears it.

### `notify.address_invalid`

HTTP 400. Fault: caller.

The address of a notification must be an `https://` address with a host name, without a user name or password, of at most 2,000 characters.

### `notify.address_refused`

HTTP 400. Fault: caller.

The address is, or its name resolves to, a private address, which the Hub does not call unless the operator lists the host in `notifications.allow_private_hosts`. Under split DNS a name that is public elsewhere may resolve to a private address here.

### `notify.host_not_allowed`

HTTP 400. Fault: caller.

The operator limits notifications to the hosts of `notifications.allow_hosts`, and this host is not one of them.

## Problems without a code

### A space stays stopped after a move

A move stops the space, has its data handed from the old backend to the
new one, and starts it there. When a step of the move or of its undo
fails, the space stays stopped, and the Hub tries the step again without
end: after 1, 5, 15 and 60 seconds, then every minute. It does so also
after a restart of the Hub. Nothing else waits for it: other spaces
start, and later rebuilds run.

`openseat admin status` names each such space from the moment the move
stops it, with the backends and since when the space is stopped; once a
step failed, also how often it was tried, when last, and its error.
`openseat admin rebuilds <id>` shows the space's row of the move: its
state stays `deploying`, its `phase` says where the move is, and its
reason says how often and when the step was tried last, with the error.

| Phase | Where the data is | What the Hub tries again |
|---|---|---|
| `stopping`, `draining` | On the old backend. | The space starts there again. |
| `handed_over` | Being handed over: on the old backend, or with the Hub's user. | The hand-over, to its end, then the old backend takes the data back. |
| `taken` | With the Hub's user, or taken by the new backend. | The take, to its end, then the new backend hands the data back. |
| `deploying`, `giving_back` | On the new backend. | The new backend hands the data back to the Hub's user. |
| `given_back` | With the Hub's user. | The old backend takes it. |

On the way forward, a backend that answers `busy` (a unit of the space's
user is still stopping) is asked again after 1, 5, 15 and 60 seconds,
then every minute, and the move goes on when it answers. Each such answer
is noted in the rebuild's row of the space, and `openseat admin status`
shows it. A backend that still answers `busy` after five minutes, or a
final answer, undoes the move.

A step is repeated when its error does not show that nothing was
changed: a helper that did not answer, a walk of the data stopped
part-way, or `busy`. The same request finishes what the step left. A step
is not repeated when its error shows that nothing was changed: a refusal
by a rule, nothing found, or a stopped backend. The move then goes on with
its next step.

What to do depends on the error:

- `backend.stopped`: the old backend was stopped, and it takes no data
  back while it is stopped. Open it with
  `openseat admin backends open <name>`; the next try ends the move.
- `busy`, or a unit or process of the space's user that still runs:
  this ends by itself.
- An error of `openseat-helper` on that host: run `openseat-hub check`
  there, and read the helper's log. The data is safe, with the Hub's user
  or on one of the two backends. It is never on both.

Deleting the space ends the tries and removes its data on both backends
and with the Hub's user. If a step is under way, the deletion waits for
it up to a minute. If the step does not end in that time, the deletion
is refused with `deploy.in_progress`; the move goes on as before, and the
space can be deleted again. A deletion that is refused by a check
changes nothing: the move's deployment is stopped only once the deletion
holds the move, and only after every check and every read the deletion
needs has answered.

A deletion ends the space's runs and cancels its deployments before it
deletes the space's records. When that last step fails (the database
did not answer, for example), the space is not deleted, and the answer
says how many runs it had already ended and how many deployments it had
already cancelled:

```text
space `sales` was not deleted: …. Before the deletion failed, it had ended 1 run(s) of the space and cancelled 1 deployment(s) of it; these stay ended. Nothing else of the space changed. Delete the space again
```

Those runs and deployments stay ended. The space still serves its last
output, and its versions, settings and secrets are as they were. Run the
deletion again once the database answers. When the answer of that step
was lost, the deletion reads again whether the space is still there, and
goes on as for a step that went through when it is gone.

### What a deleted space or a move left

A deletion first removes the space's records and, in the same step, writes
a row for each thing of the space that is still to be removed: its data on
each backend it was on (both backends of a move), each of its private
environments (made from the environments the step deletes, so that one
built while the deletion waited is named too), and its files with the Hub
(held archives, outputs, bundles, and the logs of its deployments and
runs). Only then is each thing removed, each on its own, and its row
deleted once it is gone. A thing that cannot be removed does not keep the
others. The deletion tries these removals for ten seconds in all, a
backend that answers `busy` included; what is not gone by then waits for
the housekeeping. A deployment that was building the space's environment
when the space was deleted removes what it built, or leaves a row for it.

The deletion then answers that the space was deleted. An administrator is
told how many things wait, what each is and why, with the paths on the
Hub. An owner who is not an administrator is told only that some files
are still being removed, and which kind:

```text
space `sales` was deleted. Some of its files are still being removed: its data on the backend `b`. The Hub removes them by itself; its administrator sees the details
```

A move writes the rows for both of its backends in the same store write
that records its first phase, and names its old backend in its own row,
so that a restart of the Hub knows both. When the move ends, the row for
the new backend goes, and the data the move left on the old one is
removed; when that removal fails, its row stays. When the move is undone,
the row for the old backend goes, and what the move put on the new one is
removed. A directory the move found on the new backend that is not empty
before the hand-over is not the space's data: it is not removed with the
undo, and its row names it until the housekeeping removes it. A move
stays held, and is tried again, while the end of its rows cannot be
stored. Data a row names is removed only while nothing names that backend
for the space: no move towards it, no version on it.

A move towards a backend that has a row of the space first removes what
is there, and ends the row. While that fails, the move does not go on:
the space stays where it is, the rebuild's row of the space says why, and
the row of remains notes the try.

The Hub tries each row again in its housekeeping (at most 20 rows a pass)
and once at its start, until the thing is gone. Each look at a row is
noted as a try, also when the row only waits, and the rows looked at
longest ago come first, so rows that wait do not keep the others from
being tried. A row whose backend is no longer configured is kept, and
named with that reason, until the backend is configured again.
`openseat admin status` names each row (at most 200, and says when there
are more) with the time since it waits, how often it was tried, when
last, and its error:

```text
remains of space `sales`: its data on `b`, since 2026-05-04T10:12:00Z; tried 3 time(s), last at 2026-05-04T11:00:00Z: busy: a unit of the space's user is still stopping. The Hub tries again in its housekeeping until it is gone
```

What to do depends on the error, as for a move: open a stopped backend,
check `openseat-helper` on that host with `openseat-hub check`, or wait
for `busy` to end. A second deletion of the space answers `404`: the space
is gone, and only the rows are left.

### A variant's address is not found

`<address>/.openseat/variants/<name>/` answers `404` when:

*   the page says the variant has **no output yet**: no run with the
    variant's present values has succeeded. A deployment that changes its
    values, or a default it takes, starts it afresh. Render it with
    `openseat run <space> --variant <name>`, or wait for the refresh that
    follows each activation; `openseat runs` shows whether that run
    failed;
*   the name is not a variant of the space, or a deployment removed it.
    `openseat variants` lists the variants;
*   the space is a service. Services have no variants, and nothing under
    `/.openseat/` reaches an application.

A user without access to the space gets the space's own refusal instead.
See [reports.md](./reports.md#addresses).

### A variant's page has no styles or scripts

The page refers to its files with addresses that begin with `/`. Those
load from the root of the space's address, which serves the default
rendering, or from the host's root under a path prefix. Use relative
addresses, as Quarto and R Markdown write them by default. See
[reports.md](./reports.md#links-in-a-page).

### The CLI says the Hub does not know Git sources

The Hub is older than the CLI and has no route for a space's source.
Upgrade the Hub, or use the CLI release that matches it.

### An event says a token was not revoked

The event `connection.revoke_failed`: the Hub asked a service to revoke a
token, for the reason in the event's `reason`, and the service refused or
could not be reached. The token may
still be good at the service until it ends: revoke it there, in the
service's settings of authorised applications.

### The Hub does not start

`openseat-hub serve` prints one message and exits. The message names the key
of `hub.toml` or the file that is wrong and says what to change. Run
`openseat-hub check` for the full picture.

*   `cannot listen on ...`: the port is in use, or it is below 1024 and the
    Hub's user may not bind it.
*   A message about the database and a running Hub: another Hub holds the
    data directory. `openseat-hub init-admin` must run while the Hub is
    stopped.
*   A message about `layout_version`: the data directory was written by a
    newer release. See [upgrade.md](./upgrade.md).

### A space's id is a dynamic user's

On the `systemd` kind, starting an instance, a run or a build of a space
fails with a message that names the space's user id and what holds it. The
helper's log (`journalctl -u openseat-helper -u openseat-helper-accounts`)
says the same.

The helper gives each space a user id of its own and writes its account
to `/run/userdb`. A reboot empties `/run`; the unit
`openseat-helper-accounts.service` writes the accounts again early in the
boot. If systemd gave one of those ids to a service with `DynamicUser=`
before that (the unit disabled, or a service that starts before
`sysinit.target`), or a process that is not one of the space's own runs as
the id, the helper starts nothing of the space as that id: the other
program could read and change the space's files, and the space its.

1.  Find what holds the id: `getent passwd <id>` names the account, and
    `ls /run/systemd/dynamic-uid/` lists the ids systemd gave out. For a
    process, the message names it: `ps -o pid,user,unit -p <pid>`.
2.  Make sure the helper's accounts are there, and are written again at
    the next boot: `systemctl enable openseat-helper-accounts.service`,
    then `systemctl restart openseat-helper.service`, which writes them
    under its lock. Start `openseat-helper-accounts.service` by hand only
    while the helper is stopped: both take one lock on the accounts, and
    a request of the helper that waits for it longer than 10 seconds is
    answered "busy", with what the holder noted it was doing.
3.  Restart the service that holds the id (`systemctl restart <unit>`).
    systemd then gives it another id: it sees the helper's account now.
    Stop a process that is not a service's.
4.  When the message says "until an operator has acted", the collision was
    found while the accounts were written again, and the helper marked the
    space. Once the id is free (step 1 shows nothing but the helper's
    account `openseat-u<id>`), remove the mark:
    `rm /var/lib/openseat/spaces/<space id>/held`. The space's id is in the
    message.
5.  Start the space again.

Choosing a `uid_range` outside systemd's for a new installation keeps this
from happening; see `uid_range` in [configuration.md](./configuration.md).

### An instance with network access does not start, or reaches nothing

This is about `network = "allow"` on the `systemd` backend. Each such
instance has a unit of its own for its network, `openseat-n-i-<instance>.service`, which runs `pasta`.
`journalctl -u 'openseat-n-i-*'` shows why one did not start; the helper
quotes what `pasta` said in its own error. Where that is `Permission
denied`, see the next entry. `pasta`
needs a default IPv4 route on the host and `/dev/net/tun`. An instance
resolves names through `169.254.1.1`, which `pasta` forwards to the first
`nameserver` of the host's `/etc/resolv.conf`; if the host itself cannot
resolve a name, neither can an instance. An instance cannot reach the
host's own addresses or link-local addresses, over IPv4 or IPv6; that is
intended. An instance has IPv6 only where the host has a default IPv6
route. If `pasta` ends, systemd stops the instance, and the Hub starts
a new one.

### pasta cannot open the network namespace

Seen on Ubuntu 26.04 (one host). `openseat-hub check` reports many attempts
not attempted, and the probe units with a network say:

```
not attempted: the network namespace of `openseat-p-<run>-first.service` could not be made: its unit `openseat-n-p-<run>-first.service` ended with status 1. pasta said: "Couldn't open network namespace /run/openseat-netns/p-<run>-first: Permission denied". AppArmor is enabled on this host and refuses pasta the namespace ...
```

The helper's log (`journalctl -u openseat-helper`) has the same text. An
instance with `network = "allow"` does not start, or stops at once with
its network unit. The kernel log shows the refusal:

```bash
sudo journalctl -k -g 'apparmor=.DENIED.'
```

```
apparmor="DENIED" operation="open" class="file" profile="pasta" name="/run/openseat-netns/p-..." comm="pasta.avx2" requested_mask="r"
```

The `passt` of Ubuntu 26.04 confines `/usr/bin/pasta` by a profile of its
own, `/etc/apparmor.d/usr.bin.pasta`, which does not allow the directory
`/run/openseat-netns`. The package of the Hub installs a profile for
`pasta` of its own, `/etc/apparmor.d/openseat-pasta`, and the network
units ask systemd to run `pasta` under it. The message says which applies:

*   **The profile is not loaded** (the installation ran where AppArmor
    was off, or `apparmor_parser` failed). Load it, then check again:

    ```bash
    sudo apparmor_parser -r /etc/apparmor.d/openseat-pasta
    ```

    ```bash
    sudo -u openseat openseat-hub check
    ```

*   **The profile is missing** (a package from before it was added).
    Install the current package, or add the line
    `/run/openseat-netns/{,*} r,` inside the profile `pasta` of
    `/etc/apparmor.d/usr.bin.pasta` and load that file with
    `sudo apparmor_parser -r /etc/apparmor.d/usr.bin.pasta`. That edit
    changes a configuration file of `passt`, and an update of `passt` may
    ask about it.
*   **The profile is loaded and `pasta` is still refused.** It allows
    namespaces under `/run/openseat*-netns/`. A helper whose configuration
    sets `isolation.namespace` (for tests) binds them under
    `/run/openseat-ns-<namespace>-netns/`, which the rule covers too.

### A space is held after restoring the accounts, and another installation shares the host

With `isolation.namespace`, two helpers can share one host, each with its
own prefix and its own range of user ids. The accounts of one are foreign
to the other, and a helper never replaces or removes another installation's
`<id>.user` link. If the ids of two ranges overlap, the helper of the
later start finds the id held by the other installation's record: it does
not choose it, and `restore-accounts` holds the space whose id it is, as it
does for an id that systemd gave to a dynamic user. Give each installation
a range of its own (`isolation.uid_range`) and restart.

On one Ubuntu 26.04 host both were tried: the line added by hand to
`usr.bin.pasta`, and then, with that line removed, the package's own
profile. Each made every attempt of `check` refused. With the package's
profile unloaded there, `check` gave the message above and named the
command; after that command it reported `result: ready` again.

Where `pasta` fails for another reason, the message quotes what `pasta`
said instead; see the entry above.

### The client cannot reach the server

Exit code 4. The address in `--server` or the profile is wrong, the Hub is
not running, or a proxy from `HTTP_PROXY` or `HTTPS_PROXY` stands between;
add the Hub's host to `NO_PROXY`.

### A space opens the sign-in page again and again

The browser does not keep the cookie. Over plain HTTP, cookies are set only
with `server.allow_insecure_cookies = true`. Behind a reverse proxy, the
proxy must send `X-Forwarded-Proto` and be listed in
`server.trusted_proxies`.

### The start fails with a message about a socket path

The path of the instance's socket is longer than Linux allows. With the
`process` backend the socket is under `<data_dir>/run`. Use a shorter
`server.data_dir`.

### A GNU tar unpacks nothing on the systemd kind

On the `systemd` kind the units of builds, runs and instances keep
`RestrictSUIDSGID=yes`, so that content cannot make set-user-id files that
outlive the unit. Under it systemd makes `openat2` fail with `ENOSYS`. A GNU
`tar` that opens every member with `openat2` and does not fall back (the
one of Ubuntu 26.04) then unpacks nothing: it ends with an error for each
member, or with none, and the directory stays empty. Content that calls
such a `tar` itself, in a build, a run or an instance, fails this way.

The Hub's own restore of R packages is not affected: on the `systemd` kind it
unpacks with R's `untar` (`renv.tar.exe = ""`). The way round for content is
another unpacker (R's `untar`, Python's `tarfile`, `bsdtar` or `unzip`
on an archive of the other format), or the `podman` kind, whose filter has no
such rule. The restriction is kept on purpose: removing it for one tool
would open it for every space.

The Hub and its helper run under the same restriction and do not call
`openat2` for what they need. Until that was repaired, an installed Hub on
the `systemd` kind published no output: see the next entry.

### A run ended and its output could not be taken over

The run's log and the Hub's say `the run ended and its output could not be
taken over after 5 tries`, with the cause. The run is kept with its output
and tried again, at most a minute apart; `openseat runs cancel <ID>` gives
the output up.

*   `cannot open the output directory: Function not implemented (os error
    38)`: the package is one from before the repair of the changelog's
    "Published outputs on an installed Hub". Install a newer one. The Hub
    then finishes the runs that wait.
*   `cannot tell the mount of an entry (Linux 5.8 or later is needed)`: the
    host's kernel is too old for published outputs.
*   `/proc must be mounted`: the helper runs where `/proc` is hidden, which
    its packaged unit does not do. Look for a drop-in of
    `openseat-helper.service`.
*   `Too many open files`, or an error of the disk: the host's.

Where the Hub cannot read an output that was taken over, a viewer gets `404`
with "The Hub could not read this page of the space's output", and the Hub's
log has the error `a file of a space's output could not be served` with the
cause.
