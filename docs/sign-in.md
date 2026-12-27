# Sign-in through a provider

The Hub can let people sign in with the account they already have at an
identity provider: a service that speaks OpenID Connect (OIDC), or a service
that speaks plain OAuth 2.0 and has an address that reports the signed-in
user. Local passwords keep working beside it. The Hub is never a provider
itself.

This guide is for the operator. It covers how to configure a provider, how
accounts come to exist, how groups follow the provider, what the Hub cannot
know, and how `openseat login` works once a provider exists.

**What was tested.** Every statement of behaviour in this guide is covered
by an automated test against a small test provider that runs inside the
test (`crates/openseat-hub/tests/sign_in.rs`) and signs its tokens with
ES256. In a headless Chromium, the sign-in page's link to the provider and
the way back, and the device page with a code of a running `openseat
login`, were driven against the same test provider
(`crates/openseat-hub/tests/e2e_browser_sign_in.rs`). The main paths were also tested against one real provider, dex; see
[Tested against dex](#tested-against-dex) for what was and was not. No
other OIDC provider was tried: not Keycloak's OIDC, not a hosted service.
SAML was tested against Keycloak; see [SAML](#saml). Expect to find
differences with other providers, and report them.

## Configure a provider

1.  Choose an id for the provider, such as `corp`: lower-case letters,
    digits and `-`, starting with a letter. The id is part of the redirect
    address and is recorded with every identity. **Never reuse an id for
    another provider**, see [The id and the issuer](#the-id-and-the-issuer).

2.  Register the Hub at the provider as a confidential client (a "web
    application") with the authorization code flow. Give this redirect
    address:

    ```text
    https://<hub_host>/auth/callback/<id>
    ```

    `openseat-hub check` prints the address for each configured provider.

3.  Write the client secret to a file that only the Hub's user can read:

    ```bash
    sudo install -m 0600 -o openseat -g openseat /dev/null /etc/openseat/provider-corp.secret
    sudoedit /etc/openseat/provider-corp.secret
    ```

    The Hub does not use a secret file that its group or others can read,
    or one that belongs to another user than the Hub's own or root. It
    starts without that provider and says why.

4.  Add the provider to `hub.toml`:

    ```toml
    [[auth.providers]]
    id = "corp"
    name = "Example Corp"
    type = "oidc"
    issuer = "https://login.example.com"
    client_id = "openseat"
    client_secret_file = "/etc/openseat/provider-corp.secret"
    create_accounts = ["data-team"]
    default_role = "viewer"

    [auth.providers.group_map]
    "data-team" = "analysts"
    ```

    Every key is in [configuration.md](./configuration.md#auth).

5.  Run `openseat-hub check`. For each provider it reads the secret,
    compares the configuration with the database, and fetches the
    provider's configuration. Then restart the Hub. The sign-in page shows
    a link "Sign in with Example Corp".

6.  Sign in through the provider once. `check` cannot tell whether the
    provider accepts the client id and secret; only a sign-in shows it. If
    the provider refuses them, the sign-in fails with
    `auth.provider_misconfigured`, and the page and the Hub's log say so.

A provider that cannot be used does not stop the Hub. The Hub starts
without it, logs a warning, and a sign-in through it shows
`auth.provider_misconfigured`. Local sign-in keeps working.

### Where a sign-in ends

A person who asked for a page of the Hub goes on to that page after signing
in. A return address that could lead to another host is not followed. A
return address longer than the Hub keeps through a provider (1024 bytes) is
dropped, and the person is treated as having asked for no page.

A person who asked for no page, or for the front page, goes to:

*   the dashboard, if it is on and their account may create spaces (the
    permission `server.spaces.create`, from their own role or from the role
    of a group);
*   the Hub's front page, the [list of spaces](./spaces-list.md), in every
    other case.

This is the same for a password, a host account, OIDC, OAuth 2.0 and SAML. A
Hub without a `[dashboard]` table sends everyone to the front page. So does a
Hub whose `dashboard.host` is still the example's name (a name under
`example.com`, while `server.hub_host` is not): the Hub warns of it at start,
and no page links to it.

Some browsers hold a whole chain of redirects to the `form-action` rule of
the page that held the sign-in form. If your identity provider's sign-in page
sets such a rule and names only the Hub, add the dashboard's address there
too, or the last step to the dashboard is blocked although the person is
signed in.

### What the Hub does at sign-in

For `type = "oidc"` the Hub uses the authorization code flow with PKCE
(S256), a `state` and a `nonce`. It authenticates to the token address with
the client id and secret in the `Authorization` header
(`client_secret_basic`). It checks the ID token's signature against the
provider's published keys, and its issuer, audience, expiry and nonce, with
60 seconds of tolerance for the clocks. A token for several audiences must
name this client in `azp`. It accepts RS256, RS384, PS256,
PS384, ES256, ES384 and EdDSA. It reads the claims from the ID token only;
it does not ask the user-info address. If your provider puts groups only in
the user-info answer, the Hub does not see them. Some providers put the
groups in the token only when they are asked for a scope: dex, for one,
needs `scopes = ["openid", "profile", "email", "groups"]`. Without it dex
sends no groups claim, and the groups never change (see [Groups](#groups)).

When a token is signed with a key the Hub has not seen, the Hub fetches the
provider's keys again, at most once a minute.

At the start of each sign-in the Hub reads the provider's published
configuration, unless it read it in the last 5 seconds. One request for it
is under way at a time: sign-ins that start while the provider has not
answered wait for that answer. When the provider cannot be read, the
sign-ins that start in the next 3 seconds get `auth.provider_unavailable`
at once, without another request. A sign-in that is on its way back from
the provider uses what was read before, for up to an hour. One client address
can start 300 sign-ins through providers a minute; after that it gets
`auth.throttled` until the minute has passed. An IPv6 address is counted
with its /64 network. The figure allows for some hundreds of people behind
one address, such as an office or a campus behind one gateway; a start
costs the Hub little, because the provider is asked once in 5 seconds at
most however many sign-ins start. The count is kept in memory by the one
Hub process, for 10 000 addresses at a time. When more than that start
sign-ins within one minute, each further address is counted with its wider
network, a /24 of IPv4 or a /48 of IPv6, which may start 3 000 a minute,
for 10 000 such networks at a time; beyond those the further ones are not
counted and not refused. A table kept full is looked through for counts
that have ended at most 20 times a minute, not at every start.

For `type = "oauth2"` there is no signed token. The Hub exchanges the code
and asks `userinfo_url` who signed in, with the access token. `subject_claim`
must name a value in that answer that never changes for a user, such as a
numeric id. The names `email`, `login`, `name`, `nickname`,
`preferred_username` and the like are refused: they can change or pass to
another person.

The provider's addresses must be `https`. `http` is accepted for a loopback
address only, for tests. An `oidc` provider may publish loopback `http`
addresses only when its configured issuer is such an address itself.

## How accounts come to exist

A person who signs in at a provider is known to the Hub by the pair
(provider id, subject). The Hub signs them in as the account that pair is
linked to. **Nothing else links an identity to an account**: not the email
address, not the user name. A provider account with the email address of an
administrator is a stranger until an administrator links it.

When the pair is not linked, `create_accounts` decides:

| Value | Meaning |
| --- | --- |
| `"never"` (default) | No account is created. The sign-in fails with `auth.no_account`. An administrator creates the account and links it. |
| `["data-team", ...]` | An account is created for a person in at least one of these provider groups. Others get `auth.no_account`. |
| `"always"` | An account is created for everyone the provider signs in. Not allowed with `type = "oauth2"`. |

A created account has the server role that `default_role` names (any server
role but `admin`; a name that is no server role makes it a `viewer`), no local password, and the email address the provider
reports. Its user name comes from `username_claim`: lower case, every
character outside letters, digits, `.`, `_` and `-` replaced by `-`, cut to
64 characters.

If that user name is taken, the sign-in fails with `auth.username_taken`.
The Hub never signs the person in as the existing account and never invents
another name. An administrator decides: link the identity to the existing
account, if it is the same person, or create an account with another name
and link that.

A disabled account is refused with `auth.account_disabled`, whatever the
provider says.

### Moving stage 1 accounts

Accounts made before a provider existed have a local password and no
identity. To let such a person sign in through the provider as the same
account, with their spaces and access rules, link the identity:

```bash
openseat admin users link alice --provider corp --subject 8f2c1d7e
```

`--subject` is the value of the subject claim at the provider (`sub` for
OIDC). Find it in the provider's administration pages. It is not the user
name and not the email address.

With `--remove-password` the account's local password is removed in the same
step, so the provider is the only way in. This does not end the account's
sessions or revoke its tokens.

`openseat admin users identities alice` lists what is linked.
`openseat admin users unlink alice --provider corp --subject 8f2c1d7e`
removes a link. With the account's last link to a provider, the account also
leaves that provider's Hub groups, since no later sign-in could correct them.
One identity is linked to one account at most.

When every person has moved, set `auth.local = "admin_only"`. Then only an
account with the `admin` role can sign in with a local password; for every
other account a password is refused with `auth.invalid_credentials`,
whether it is right or not. Keep at least one administrator with a local
password: it is the way in when the provider is down.

### Linking needs what the groups give

Whoever signs in through a provider is put into the Hub groups that its
`group_map` names. The Hub cannot know beforehand which of them the person
will be in. So the account that links an identity must be able to give what
each of these groups gives: its server role, its rules in spaces, and its
galaxy roles. The groups are those of the `group_map` that exist and belong to
the provider. The rule holds for your own account too. Otherwise the answer is
[`role.not_held`](./troubleshooting.md#rolenot_held). On many Hubs only an
administrator can link.

*   A link that exists is not checked again.
*   What you give to a provider's group later reaches everybody whom the
    provider puts there, now or in future. Whoever manages the groups at the
    provider decides about that.

If your Hub ran before this rule, look once at the links that exist:
[upgrade.md](./upgrade.md#look-at-the-linked-identities-once).

## Groups

`group_map` names the provider groups the Hub cares about and the Hub group
each becomes. At every sign-in through the provider, the user's membership
of that provider's Hub groups is replaced with what the provider reports
just then:

*   A provider group in the map: the user is in the Hub group. The Hub group
    is created when it is first needed.
*   A provider group that is not in the map: ignored.
*   The user is no longer in a provider group: removed from the Hub group at
    the next sign-in.
*   The provider sends an empty list: removed from all of that provider's
    groups.
*   The provider sends no groups claim at all: **nothing changes**, and the
    event `sign_in.groups_unchanged` is recorded. A provider that stops
    sending the claim after a configuration change therefore does not empty
    every group.

A Hub group belongs to one source: one provider, or the administrators
(`local`). An administrator cannot add members to a provider's group, remove
them or rename it, and a provider never touches a local group. An
administrator may delete a provider's group; the next sign-in that needs it
creates it again. A local group cannot be created under, or renamed to, a
name that a configured provider's `group_map` yields
(`conflict.name_taken`).

The Hub does not start using a provider whose `group_map` names a Hub group
that is local or belongs to another provider. If such a group appears while
the Hub runs, each sign-in through the provider that reports groups fails
with `auth.provider_misconfigured` and records the event
`sign_in.group_conflict`, until the group is deleted; no restart is needed. Groups of a provider that was removed from the
configuration stay, with their members, until an administrator deletes them.
Unlinking an identity of such a provider still works, and still takes the
account out of its groups.

### The limit: membership can be out of date

The Hub learns about groups only when a person signs in. Between sign-ins
it knows nothing. A person removed from a group at the provider keeps the
access that group gave:

*   in the browser, until their sign-in session ends: at most
    `auth.session_max` (default 7 days) after they signed in;
*   with a token, until the token expires or is revoked: up to 30 days for
    a token from `openseat login`, longer for a token created with a later
    expiry.

The same holds for a person who was removed at the provider altogether.
There is no back-channel from the provider to the Hub in this stage.

To cut someone off now, disable the account:

```bash
openseat admin users update alice --disable
```

That ends the account's sessions, and tokens stop working within
`access.cache_ttl` (default 30 seconds). Lower `auth.session_max` if a
shorter window matters more than signing in less often.

## `openseat login` with a provider

A CLI cannot take part in a browser redirect, so it uses the device
authorization grant (RFC 8628). When the server has a provider,
`openseat login` prints an address and a code:

```text
To sign in, open this page in a browser and sign in there:

    https://hub.example.com/auth/device

Then type this code:

    KDPX-7M2R
```

The person opens the page, signs in if they are not signed in, types the
code, sees what is asking, and chooses Approve or Deny. The CLI does not
open a browser itself. The CLI then gets a
token for that person that lasts 30 days, with the scopes `read`, `deploy`
and `run`. The CLI waits at most 30 minutes and polls at least once a
minute, whatever the server says. `openseat login --password` uses a local password instead.

What the Hub does about the weak points of this grant:

*   The code lasts 10 minutes and works once.
*   The page never takes a code from a link. It is typed.
*   Typing the code grants nothing. The page then shows the label the CLI
    gave (marked as supplied by the requester), the address the request came
    from, the scopes asked for, and the account that would be granted.
    Only the Approve button grants.
*   Five wrong codes delay the person's next try, as failed passwords do.
    Wrong codes are counted per account and client address, failed
    passwords per user name and client address; an IPv6 address is
    counted with its /64 network for both.
    Typing a right code in between does not reset the count, and neither
    does a decision, Approve or Deny. The count is forgotten an hour
    after the last delay has passed.
*   One address can start 10 sign-ins in 10 minutes and have 10 waiting
    for approval; beyond that `openseat login` gets `auth.throttled`. An
    IPv6 address is counted with its /64 network. The addresses of one
    wider network, a /24 of IPv4 or a /48 of IPv6, can have 100 waiting
    together; one customer of a provider commonly holds all of such a
    network.
*   At most 10 000 sign-ins of all clients wait for approval at one time.
    A further one is not refused at first: the oldest waiting sign-in of
    the wider network that has the most waiting expires for it, and its
    `openseat login` says that the code expired. At most 60 sign-ins
    expire this way in a minute. Beyond that a start gets `auth.throttled`
    with a wait of 60 seconds, and nothing expires for it. When a waiting
    sign-in has expired for another, or a start was refused for this, the
    Hub records the event `device.pending_full`, at most once a minute,
    with how many expired (`evicted`) and how many were refused
    (`refused`) since the event before.
*   What remains: somebody who holds 100 wider networks, such as 100 /48s
    of IPv6, can fill every place. They then make up to 60 waiting
    sign-ins of others expire each minute, and for the rest of each
    minute nobody can start a sign-in. A sign-in that waits long can
    expire before its ten minutes are over; run `openseat login` again.
    Sign-in with a password and through a provider in the browser are not
    affected. The counts of expired codes and refused starts are kept in
    memory by the one Hub process; the waiting codes are in the database.
*   The label is shown without invisible characters and characters that
    change the direction of text, and is cut to 50 characters.
*   The `admin` scope (`openseat login --admin`) can be approved only by an
    account that holds a server permission other than
    `server.spaces.create`, and only after proving presence again:
    by typing the local password, or by a new sign-in at the provider that
    the provider says happened within the last 5 minutes. A provider of
    type `oauth2` cannot say when a sign-in happened, so the `admin` scope
    cannot be approved through one.
*   `openseat login --fresh` asks for the same proof of presence, from an
    account of any role, so that the token counts as a recent sign-in
    (see [When a sign-in must be recent](#when-a-sign-in-must-be-recent)).

### The risk that remains

**A person can be talked into approving someone else's sign-in.** An
attacker runs `openseat login`, sends the code to a user ("please enter
this code to fix your access"), and the user types it and presses Approve.
The attacker then holds a token as that user for 30 days. The label on the
page is chosen by the attacker. Nothing in the protocol prevents this; the
measures above make it harder and limit what an ordinary user can give
away. It is not eliminated.

Tell users: approve a code only when you started `openseat login` yourself,
just now. `openseat tokens list` shows a user's tokens, and `openseat
tokens revoke <ID>` removes one. The events `device.approved`,
`device.denied` and `device.wrong_code` record who did what from which
address.

## When a sign-in must be recent

Some actions need a sign-in in person within the last 15 minutes: in the
API, setting a space's Git source, attaching or detaching an integration,
approving a space's use of an integration as its owner and turning on a
space's own access. One rule says which sign-ins count, for every kind of
account:

*   **The Hub checked the password just now.** A sign-in with the local
    password or the password of a host account, in the browser or with
    `openseat login --password`, is recent.
*   **A provider was asked to sign the person in again, and says it did.**
    An `oidc` provider is asked with `prompt=login` and `max_age=0`, a
    `saml` provider with `ForceAuthn`; the answer must show a sign-in
    within the last five minutes, or it is refused. An ordinary "Sign in
    with ..." asks for neither and is never recent, whatever time the
    provider gives: a provider may answer from its own older session and
    give the time of its answer. An `oauth2` provider cannot say when a
    person signed in, so a sign-in through it is never recent.
*   **One rule for which providers may be asked.** The operator's setting
    `fresh_sign_in = true` on an `oidc` or `saml` provider
    ([configuration.md](./configuration.md#authproviders)) is the only way a
    provider is asked to sign a person in again: for `openseat login --fresh`
    and `--admin`, for the account pages, and for the page for Posit
    Connect's tokens. It is off by default. Every provider linked to the
    account is looked at, and the first one that is set is used. An account
    with a password types it instead; an account with neither is told to
    use the command line.
*   **A token from `openseat login` through the browser** is recent only
    if its approval proved a recent sign-in: the page asked for the
    password again or sent the person to sign in again at the provider
    (always for `--admin` and `--fresh`), or, for a plain `openseat login`,
    the browser's session was signed in by one of the ways above within
    the last five minutes. Its sign-in time is that proof's, not the
    approval's. A token made by an older session is never recent.

### An ordinary `openseat login`

A plain `openseat login`, without `--admin` or `--fresh`, asks for a little
more than it did. The approval page asks for your password again, or accepts
a browser session that is at most five minutes old: a password sign-in, or
a sign-in at a provider made in the last five minutes. If the session is
older, an account with a password the Hub can check is asked for it. An
account without one is told to sign out and sign in again, with a button.
The code you typed is kept in a short cookie that only the approval page
sets, not in the address (a `user_code` in the address is ignored), and the
page for codes shows it once after you sign in. If the five minutes run out
between opening the page and pressing Approve, the same page comes back
with the code kept and the reason. `--admin` keeps its own, stronger
rule: the password typed again or a forced sign-in at the provider, and a
recent session is not enough.

A token made with `openseat tokens create` never counts, and a browser's
sign-in session never counts for the API. When an action refuses with
`auth.recent_signin_required`, run `openseat login --fresh` and try again
within 15 minutes. The page then asks for your password, or sends you to
sign in again at your provider.

A sign-in session records when its person signed in, by the rule above;
renewing the session does not change it. Sessions made before this release
do not know when their person signed in, so their person signs in again
first. Every form of the Hub's pages is refused when it is posted from
another site.

### The account pages and the five minutes

The account pages for [your password and your API
tokens](./account-pages.md), and the page for Posit Connect's tokens, ask
for a fresh proof of their own, shorter than the 15 minutes above: the
password typed again on the page, or a sign-in again at the provider that
is at most five minutes old. It holds for every scope. A provider counts
only if the operator set `fresh_sign_in = true` on it; an account that
cannot give the proof is told so and is pointed to the command line.
Where a forced sign-in at the provider returns a different account than
the browser's, the sign-in ends with a page that says so and proves
nothing.

## When the provider is down

A sign-in through the provider fails with `auth.provider_unavailable` and a
page that names the provider. Sessions and tokens that exist keep working:
the Hub does not ask the provider about them. Accounts with a local
password can sign in, under the rule of `auth.local`.

Failed passwords are counted per user name and client address, an IPv6
address with its /64 network. After five in a row, each further try of that
user name from that address waits a delay that starts at one second and
doubles, up to five minutes; the count is forgotten an hour after the last
delay has passed. Machines that share one /64 network, or one IPv4 address
behind a gateway, share that count: when one of them keeps typing a wrong
password for an account, the others wait too before they can sign in as
that account. Other accounts, and other networks, are not held up.

## The id and the issuer

An identity is stored as (provider id, subject). Subjects are unique only
within one provider. If the id `corp` pointed at another provider tomorrow,
a person there with the same subject would sign in as an existing account.

So the Hub records the issuer of each provider id when it first sees it
(for `oauth2`, the token address and the user-info address). When the configuration later names
another issuer under the same id, the Hub does not use the provider:
sign-ins through it fail with `auth.provider_misconfigured`, and
`openseat-hub check` reports it with the recorded issuer. Restore the
address, or give the new provider a new id and link the accounts again.

## Tested against dex

`crates/openseat-hub/tests/sign_in_dex.rs` runs the real `openseat-hub` and
`openseat` programs against dex 2.46.1, with the configuration in
`tests/e2e/idp/dex.yaml`: dex's own password database, its login and grant
pages, and its RS256 signatures. CI runs dex from its official image,
pinned by digest. The tests find dex through the variable
`OPENSEAT_TEST_DEX`; without it they print a line that says they were
skipped. The browser's part is played by requests as a browser sends
them, at the Hub and at dex.

Tested against dex:

*   The authorization code flow with PKCE and a nonce, the scopes of the
    configuration, and the secret sent with `client_secret_basic` (the test
    secret has spaces and a comma, which must be encoded).
*   An ID token signed with RS256, checked against dex's published keys.
*   An account created for a member of an allowed group, with the e-mail
    address and the mapped groups dex reports; an unmapped group ignored;
    the same account found by dex's subject at the next sign-in; a person
    outside the allowed groups refused with `auth.no_account`.
*   `openseat login` through the device page, with the sign-in at dex on
    the way, and the token the client then holds.
*   A client secret dex refuses: `auth.provider_misconfigured`, and the
    reason on the page and in the Hub's log.
*   An issuer that differs from the one dex publishes (here by a closing
    `/`): `openseat-hub check` reports it, and sign-ins through the
    provider fail with `auth.provider_misconfigured`.
*   Another issuer under the id that dex had: the provider is not used
    until the address is restored.

Not tested against dex: groups from an upstream directory (dex's
connectors to LDAP, GitHub and others), the new sign-in that the `admin`
scope needs, a change of dex's signing keys while the Hub runs, dex being
down, the Deny button, and dex over `https` with a real certificate (it was
plain HTTP on this machine). These are covered against the test provider
only. Plain OAuth 2.0 (`type = "oauth2"`) was not tried against any real
service.

## SAML

A provider of `type = "saml"` signs people in through a SAML identity
provider. Its keys are in
[configuration.md](./configuration.md#a-provider-of-type-saml). The Hub
starts every sign-in, sends the request by the HTTP-Redirect binding,
takes the answer only by HTTP-POST, and reads only what the provider
signed.

**SAML sign-in rests on a pre-1.0 library.** The Hub checks responses
with the pure-Rust crate `saml`, an alpha with one owner, pinned to one
exact version. A set of 61 forged, altered and replayed responses runs
against it in every CI run, and the Hub adds checks of its own; see
[What the Hub does with a sign-in](#what-the-hub-does-with-a-sign-in).
Upgrades of the library are made only when that set still passes. Weigh
this before you rely on SAML for administrators; an OIDC provider, or an
OIDC broker in front of the SAML provider, is the alternative.

**What was tested.** The checks and the binding to the browser in process,
with signed responses made for the tests
(`crates/openseat-hub/tests/sign_in_saml.rs`). Against a real provider,
Keycloak 26.8.2, in a real Chromium; see
[Tested against Keycloak](#tested-against-keycloak). Entra ID, Okta, ADFS
and Shibboleth were **not tried**: the notes for them below are from their
documentation. Firefox and Safari were not tried either.

### Set up a SAML provider

1.  Choose an id, such as `corp`. It is part of the Hub's addresses for
    this provider and of its entity id. Never reuse it for another
    provider.

2.  Get the provider's metadata as a file. It must describe exactly one
    identity provider (one `IDPSSODescriptor`), with at least one signing
    certificate and a single sign-on address with the HTTP-Redirect
    binding. Put it where only root can change it:

    ```bash
    sudo install -d -m 0755 -o root -g root /etc/openseat/saml
    sudo install -m 0644 -o root -g root corp-idp.xml /etc/openseat/saml/corp-idp.xml
    ```

3.  Add the provider to `hub.toml`. The Hub must be served over HTTPS
    (`tls_cert`, or a proxy in front with `allow_insecure_cookies = false`):

    ```toml
    [[auth.providers]]
    id = "corp"
    name = "Corporate sign-in"
    type = "saml"
    idp_metadata_file = "/etc/openseat/saml/corp-idp.xml"
    subject = "name_id"
    username_attribute = "username"
    email_attribute = "email"
    groups_attribute = "groups"
    create_accounts = ["data-team"]

    [auth.providers.group_map]
    "data-team" = "analysts"
    ```

4.  Run `openseat-hub check`. It reads the metadata and prints the two
    addresses to register:

    ```text
    register the Hub at the provider with its metadata: https://hub.example.test/auth/saml/corp/metadata (entity id; assertion consumer address https://hub.example.test/auth/saml/corp/acs)
    ```

    Restart the Hub. The sign-in page shows "Sign in with Corporate
    sign-in".

5.  Register the Hub at the provider. Most providers can read the Hub's
    metadata from `https://<hub_host>/auth/saml/<id>/metadata`; save it as
    a file and import it, or copy the two addresses. Then check these
    settings at the provider, whatever the import did:

    | Setting | Value |
    | --- | --- |
    | Entity id of the Hub (audience) | `https://<hub_host>/auth/saml/<id>/metadata` |
    | Assertion consumer address, HTTP-POST | `https://<hub_host>/auth/saml/<id>/acs` |
    | Sign the assertion | Yes. A response signed only as a whole is also taken. |
    | Encrypt the assertion | No. An encrypted assertion is refused. |
    | Require signed requests | No. The Hub does not sign its requests. |
    | Name id | Persistent, if `subject = "name_id"`. |
    | Attributes | The user name, e-mail and groups, under the names of the configuration. |
    | Single logout | None. |

6.  Sign in through the provider once. The Hub records the provider's
    entity id for this id (see [The entity id](#the-entity-id)).

The local administrator keeps signing in with a password whatever happens
to the provider. The Hub never asks the provider anything over the
network: it reads the metadata file at start, and the provider's answers
come through the browser.

### The subject

The subject is the identity of a person at the provider for good. Use the
persistent name id (`subject = "name_id"`), or an attribute with the
provider's own fixed id for the person (Entra ID's `objectidentifier`,
Okta's user id, Keycloak's user id). Never use an e-mail address, a user
principal name or a user name: they change, and they are given to other
people later, who would then sign in to the old account. `openseat-hub
check` warns when `subject` names such an attribute.

With `subject = "name_id"`, the Hub asks for the persistent format and
refuses any other. Some providers make the persistent name id per
registered application: if the Hub is registered again as a new
application, for example after its address changed, everyone may get a new
name id, and with it a new identity. Link the accounts again with
`openseat admin users link`, or prefer an attribute subject with the
provider's fixed user id.

### The entity id

*   **The Hub's entity id** is `https://<hub_host>/auth/saml/<id>/metadata`.
    It changes when `hub_host` changes; then register the Hub at the
    provider again.
*   **The provider's entity id** is what the Hub records at the first
    sign-in, as it records the issuer of an OIDC provider. When the
    metadata file later names another entity id under the same `id`, the
    provider is out of use: sign-ins fail with `auth.provider_misconfigured`
    and `openseat-hub check` names the recorded one. Restore the file, or
    give the new provider a new id and link the accounts again.

### Certificate rollover

Every certificate of the metadata with use `signing`, or without a use,
may sign. To change the provider's signing key: add the new certificate to
the metadata file and restart the Hub; switch the provider to the new key;
then remove the old certificate from the file and restart again. A
sign-in that was waiting at the provider during the restart keeps the
certificates of the moment it started, for its ten minutes.

When the provider's key changed and the file did not, every response is
refused with the reason `signature` (see
[troubleshooting.md](./troubleshooting.md#authprovider_error)). A
`validUntil` in the metadata that has passed puts the provider out of use,
also while the Hub runs; fetch the provider's current metadata and restart.

### Recent sign-ins and `ForceAuthn`

The `admin` scope and `--fresh` of `openseat login`, and the account
page's form for Posit Connect's tokens, need a recent sign-in (see
[When a sign-in must be recent](#when-a-sign-in-must-be-recent)). With a
SAML provider, the Hub sends the person to the provider with `ForceAuthn`
and accepts the answer only if its `AuthnInstant` is within the last five
minutes; an older one is refused with the reason `not_fresh`.

Only such a sign-in counts as recent. A session made from an answer to a
request without `ForceAuthn`, the ordinary "Sign in with ...", never
counts as recent, whatever its `AuthnInstant` says. A provider may report
the time of the response, not the time the person proved who they are,
and **Keycloak 26.8.2 does so**: a sign-in that Keycloak answers from its
own session, without asking for a password, carries the time of the
response. So the first time a person opens the token form after an
ordinary sign-in, the form page shows a button "Sign in again at ...". The
button posts, and the answer is a page with a link that sends the person to
the provider once more, with `ForceAuthn`, and back to the form; for five
minutes after that the form opens at once. The ordinary sign-in itself never asks for `ForceAuthn`.
The `admin` scope always asks for it.

`ForceAuthn` is only as good as the provider. One that ignores it and
answers from its own session with an old `AuthnInstant` is refused
(`not_fresh`). One that ignores it and reports the time of the response
would pass; Keycloak honours it and asks for the password again. Results
per provider:

| Provider | `ForceAuthn` honoured | `AuthnInstant` of a sign-in from the provider's session |
| --- | --- | --- |
| Keycloak 26.8.2 | yes (tested): the password is asked again | the time of the response (tested); the Hub does not count it as recent |
| Entra ID, Okta, ADFS, Shibboleth | not tried | not tried |

### Single logout

There is none. Signing out of the Hub ends the Hub's session only. The
person stays signed in at the provider, and the next "Sign in with ..."
may come back without a password. Tell people to sign out at the provider
too on a shared computer. The Hub's session ends at the latest at the
assertion's `SessionNotOnOrAfter`.

### What the Hub does with a sign-in

*   **The binding to the browser.** A sign-in starts at the Hub, which
    stores it as a waiting sign-in under a random key, sends the key to the
    provider as `RelayState`, and gives the browser a random value in the
    cookie `__Host-openseat_saml_<key>` (`SameSite=None`, `Secure`,
    `HttpOnly`, `Path=/`, ten minutes). A response is read only when it
    comes with that cookie. This relies on the browser enforcing the
    `__Host-` prefix: such a cookie is taken only from the Hub's own host,
    with `Secure`, `Path=/` and no `Domain`, so a space on a sibling host
    cannot plant one. Current browsers enforce it; a browser that does not
    is not protected against a sign-in planted by such a space.
*   **The one address open to other sites.** The provider's page posts the
    response from its own site to `POST /auth/saml/<id>/acs`. That address,
    and no other, takes a post from another origin. It changes nothing
    unless every check passes.
*   **The checks.** The response must be well-formed, fit the SAML schema,
    hold exactly one assertion, not encrypted, signed with a certificate
    of the metadata by an allowed algorithm (no SHA-1); come from the
    provider's entity id; answer the request of this waiting sign-in; name
    the Hub as audience and the assertion consumer address as recipient;
    be within its time limits, with 60 seconds of difference between the
    clocks; and have a single subject. The Hub reads values only from the
    signed assertion. More than 1,000 groups, or a group name longer than
    256 bytes, is a refusal, not a cut.
*   **Waiting sign-ins.** At most 100 wait for one client address (an IPv6
    address with its /64), 200 for one wider network (a /24 of IPv4, a /48
    of IPv6), and 10,000 in all, for ten minutes each. A start beyond a cap
    is not refused: it takes the place of the oldest waiting sign-in of the
    address, else of the network, else of the network with the most.
*   **Responses.** A post refused before the cookie is checked (a
    `RelayState` that is no key, no waiting sign-in, no cookie or the wrong
    one) counts against its address: after 120 in a minute, such posts get
    `auth.throttled` until the minute has passed. A browser that sends the
    cookie of the sign-in it names is still served. A response that came
    with the cookie and is refused counts against its sign-in, which is
    deleted after three. At most eight responses are checked at one time;
    a post that finds no turn within two seconds gets `503`
    `auth.provider_unavailable` with `Retry-After: 5`, and nothing is
    counted against it. A sign-in is used once: of two responses posted
    for it at once, the first takes it and the other is refused. An
    assertion is used once: posted again, it is refused.
*   **A refusal** shows one page, `400` `auth.provider_error`, that says
    only that the sign-in failed. The Hub's log names the reason, and so
    does the event `sign_in.provider_refused` (at most ten a minute per
    provider; the rest are counted in `sign_in.provider_refused_suppressed`)
    and the metric `openseat.saml.refusals`. The response and the
    attribute values are never logged. The reasons are listed in
    [troubleshooting.md](./troubleshooting.md#authprovider_error).
*   **The session.** A session made from an assertion ends at its
    `SessionNotOnOrAfter`, if that is earlier than the Hub's own end.
    Keys for Posit Connect's clients made on the account page, and tokens
    of `openseat login` (the device flow), keep their own lifetimes: they
    do not end with the session that made them. Revoke them with
    `openseat tokens revoke` when the person leaves.
*   **The `admin` scope.** The device page sends the person to the
    provider again, with `ForceAuthn`. The account that approves is the one
    the waiting sign-in names. A session cookie that the post may carry
    when the provider is on the same site does not matter when it has
    expired; a live one of another account refuses the approval.
*   **Groups.** Every value of the groups attribute counts, whether the
    provider sends them as values of one attribute or as several
    attributes of the same name. A response without the attribute leaves
    the account's groups as they were; an empty one removes them all.

### Keycloak

Tested with Keycloak 26.8.2. The names are those of Keycloak's
administration console.

1.  **Keycloak's address.** Start Keycloak with a fixed `--hostname`. Its
    entity id and addresses are made from it; without it they follow the
    address each request came to, and the Hub's recorded entity id stops
    matching.
2.  **The metadata for the Hub.** Save
    `https://<keycloak>/realms/<realm>/protocol/saml/descriptor` as the
    `idp_metadata_file`. It always says `WantAuthnRequestsSigned="true"`,
    for the whole realm; `openseat-hub check` notes that the Hub does not
    sign requests. That is expected: what matters is the client's setting
    in step 4.
3.  **The client.** Clients, Import client: give the Hub's metadata file
    (from `https://<hub_host>/auth/saml/<id>/metadata`). Keycloak takes the
    entity id as the client id, the assertion consumer address, signed
    assertions and the persistent name id from it.
4.  **What the import does not set.** On the client's Keys tab, turn
    "Client signature required" **off**: the import leaves it on, and
    Keycloak then refuses the Hub's requests with `invalid_signature` in
    its log. On the Settings tab, keep "Sign assertions" on, "Include
    AuthnStatement" on and "Front channel logout" off. Leave "Encrypt
    assertions" off.
5.  **The attributes.** On the client's dedicated client scope, add
    mappers "by configuration": a "User Property" mapper with property
    `username` and SAML attribute name `username`, one with `email`, and a
    "Group list" mapper with the group attribute name `groups` and "Full
    group path" off. "Single Group Attribute" may be on or off; the Hub
    reads both forms. Name the same attributes in `username_attribute`,
    `email_attribute` and `groups_attribute`.
6.  **The subject.** The default, the persistent name id, works; Keycloak
    makes it per client, of the form `G-` and a random id. An attribute
    with Keycloak's user id (a "User Property" mapper of the property
    `id`) is an alternative that survives a new client; it was not tried.

What to know about Keycloak:

*   A sign-in from Keycloak's own session reports the time of the response
    as `AuthnInstant`. The Hub counts only sign-ins with `ForceAuthn` as
    recent (see [Recent sign-ins](#recent-sign-ins-and-forceauthn)).
*   `SessionNotOnOrAfter` is the time of the response plus the realm's
    "SSO Session Max", counted again at every response. A Hub session can
    therefore last longer than the Keycloak session it came from, up to
    that time; the Hub's own `auth.session_max` and the idle limit still
    hold.
*   Keycloak signs with RSA-SHA256. A new realm key: add its certificate
    to the metadata file as under [Certificate rollover](#certificate-rollover).

### Entra ID (not tried)

From Microsoft's documentation, not tried with the Hub:

*   Enterprise applications, New application, Create your own application,
    then Single sign-on, SAML. Upload the Hub's metadata file, or set the
    Identifier (Entity ID) to the Hub's metadata address and the Reply URL
    to the assertion consumer address.
*   Use `subject = "http://schemas.microsoft.com/identity/claims/objectidentifier"`.
    Entra ID's default name id is the user principal name, which can
    change: do not use `subject = "name_id"` with it.
*   Groups: add a group claim. It sends the groups' object ids, so
    `group_map` maps object ids. A person in more groups than Entra ID puts
    in a token gets a link instead of the groups; the Hub then sees no
    groups attribute and keeps the account's groups as they were. Limit
    the claim to the groups assigned to the application.
*   Download "Federation Metadata XML" as the `idp_metadata_file`. Keep
    the default signing (the assertion, SHA-256) and leave token
    encryption off.

### Okta (not tried)

From Okta's documentation, not tried with the Hub:

*   Applications, Create App Integration, SAML 2.0. "Single sign-on URL":
    the assertion consumer address, used for the recipient and destination
    too. "Audience URI (SP Entity ID)": the Hub's metadata address.
*   The subject: an attribute statement with Okta's user id
    (`user.id`), named for example `okta-user-id`, and
    `subject = "okta-user-id"`. Okta's name id formats are made from the
    user name or e-mail by default.
*   A group attribute statement named `groups`, with a filter for the
    groups the Hub should see.
*   Assertion signature: signed. Assertion encryption: unencrypted. Save
    the application's "Identity Provider metadata" as the
    `idp_metadata_file`.

### Tested against Keycloak

`crates/openseat-hub/tests/sign_in_keycloak.rs` runs the real
`openseat-hub` and `openseat` programs against Keycloak 26.8.2, with the
realms of `tests/e2e/idp/keycloak/`, in a headless Chromium driven by
`crates/openseat-hub/tests/browser/saml_keycloak.cjs`. The Hub serves TLS
with a certificate of a test CA made at run time; Keycloak is `idp.test`
to the browser, so its post to the Hub is cross-site. CI runs Keycloak's
official image, pinned by digest, in a job of its own. The tests find it
through `OPENSEAT_TEST_KEYCLOAK`; without it they say they were skipped,
and with `OPENSEAT_REQUIRE_KEYCLOAK=1`, as in CI, they fail instead.

Tested against Keycloak:

*   Sign-in through Keycloak's own login form: the account made from the
    attributes, the groups mapped from Keycloak's groups (sent one
    attribute per group), an unmapped group ignored, the persistent name
    id as the identity.
*   The `__Host-openseat_saml_<key>` cookie with `SameSite=None`, sent by
    Chromium on Keycloak's cross-site post through the Hub's TLS listener,
    and taken at the assertion consumer address although that post has
    `Origin: null`; the session cookie set on the answer and present after
    the redirect; the waiting sign-in's cookie gone.
*   Sign-out, and sign-in again from Keycloak's session without the form,
    with the groups changed at Keycloak in between: the Hub's groups
    follow.
*   The `admin` scope of `openseat login --admin`, approved on the device
    page: the request carries `ForceAuthn`, Keycloak asks for the password
    again although its session is live, and the CLI gets its token.
*   The token form for Posit Connect's clients, opened with the session of
    a sign-in that Keycloak answered without the password: the Hub sends
    the person to sign in again with `ForceAuthn`, Keycloak asks for the
    password, and the person comes back to the form, which then opens.
*   A response changed on its way (one attribute value): refused with the
    reason `signature`. A response posted again: refused (`no_request`).
    An earlier response posted into a new sign-in of the same browser,
    with its cookie: refused (`in_response_to`). None makes a session. A
    post from Keycloak's site to the Hub's sign-out address is refused
    (`403`).
*   The Hub's metadata imported into Keycloak's second realm as a new
    client; a person in no group gets an account without groups.
*   The session ends at `SessionNotOnOrAfter`, 60 seconds after the
    sign-in in that realm.
*   Keycloak's entity id changed in the metadata file: `openseat-hub
    check` reports the provider unusable, and a sign-in gets `503`
    `auth.provider_misconfigured`; the local administrator still signs in.

Not tested against Keycloak: a rollover of Keycloak's key, ECDSA
signatures, encrypted assertions (refused by design), an attribute
subject, the token form for Posit Connect's clients (its button and link
for signing in again: the test and the browser script were updated for them and
have not been run), and WebSockets at the session's
end (tested in process). Firefox and Safari were not tried.

### WebSockets end with the session

A WebSocket opened through a space ends when the credential it was
opened with ends: the content session, whose end is never later than its
sign-in session's (with SAML, never later than `SessionNotOnOrAfter`), or
the token. The end is the one known when the WebSocket opens. Using the
space does not move it: an application that keeps a page open opens a new
WebSocket afterwards, which needs a session that is still good. This holds
for every way of signing in.

## Host accounts

A provider of type `pam` lets the accounts of the Hub's own host sign in
with their host password. The Hub does not check the password itself: it
asks `openseat-pam`, a small root program that systemd starts for each
sign-in. Setting it up is in [install.md](./install.md#host-accounts), its
keys in [configuration.md](./configuration.md#a-provider-of-type-pam).

**What was tested.** In process, against a stand-in for the program on a
Unix socket: the form, the password exchange of the CLI, the device page's
`admin` scope, every answer of the program, the throttles, the identity
rule and the queue (`crates/openseat-auth/src/pam/tests.rs`,
`crates/openseat-hub/tests/sign_in_pam.rs`). Against the real program and
the host's real PAM, as the Hub's user on a test host:
`crates/openseat-hub/tests/e2e_pam.rs`, run by `scripts/host-tests.sh`.

**Not on the testing backend.** A Hub with a backend of kind `process`, the
testing backend, refuses to start with a provider of type `pam`. Content
there runs as the Hub's own user with no sandbox, so it can read what the
Hub reads and act as the Hub. The passwords of the host's accounts would
pass through a Hub that protects nothing. `safeguards.allow_unprotected`
does not lift this refusal, and no other key does. Use the `systemd`
backend with `openseat-pam`, or remove the provider (see
[configuration.md](./configuration.md#what-a-hub-with-the-testing-backend-refuses)).

### The page and the CLI

When the provider is usable, the sign-in page shows a second form under the
local one, titled with the provider's `name`. It posts to
`/auth/signin/<id>`. A success sets the session and goes to the return
address. Every refusal says the same thing: "The user name or password is
wrong." The program's journal says why. `429` means wait. `503` with
`auth.busy` means the Hub is checking another sign-in of the same name, or
four from the same address: try again in a few seconds. `503` with
`auth.provider_unavailable` means the Hub got no answer from the program;
the page says only that, and the Hub's log says why.

From the CLI, `openseat login` uses the device flow, whose page offers the
form. `openseat login --password --provider <id>` exchanges the host
password for a token directly; the password is read from the terminal, or
from standard input with `--password-stdin`, never from the command line.
`--admin` there is granted to an account that holds a server permission
other than `server.spaces.create`, since the
password was just typed. An account whose only way to sign in is a host
account grants the `admin` scope of a device request by typing its host
password again on the device page.

`openseat login --provider` sends a password only over HTTPS, or over plain
HTTP to a Hub on this machine (`localhost` or a loopback address). It first
reads the Hub's `/api/v1/meta` and refuses a provider that is not of type
`pam`. If the profile holds a token of that Hub, the CLI sends it along: a
valid token of the account counts as a browser known to it (see
[Throttling](#throttling)).

### Warnings

*   **No second factor.** The shipped service file asks for the password
    only. Where SSH or the console require a second factor, the Hub does
    not: the password alone signs the person in to the Hub. A site that
    needs a second factor uses SAML or OIDC instead.
*   **A stack that lets people in without the password.** A `sufficient`
    line, or a one-time-code module with `nullok`
    (`pam_google_authenticator`, `pam_oath`), can let a person in without
    the password or without the code. `openseat-hub check` warns.
*   **Rules on the remote host.** The program gives PAM the address the
    Hub reports as `PAM_RHOST`. `pam_access`, `pam_rhosts` and other rules
    on the remote host trust the Hub: a Hub that has been taken over can
    claim any address. Do not rely on such rules for this service.
*   **`pam_faillock`.** The shipped file has no lock-out module, so
    failures through the Hub never lock the host account for SSH, the
    console or `sudo`. A stack with `pam_faillock` breaks that.
*   **Administrators' accounts.** The program refuses accounts in the
    groups `sudo`, `wheel`, `adm`, `admin` and `root` unless
    `allow_admin_accounts = true` in `/etc/openseat/pam.toml`.
*   **Host passwords pass through the Hub's memory.** The Hub reads the
    password from the form or the JSON body, passes it to the program, and
    wipes its own copy when the request ends. The buffers the request
    arrived in are not wiped. It is never logged, stored, or part of an
    error or an event. The Hub refuses the provider unless it serves
    HTTPS, or its `hub_host` is a loopback name and `listen` a loopback
    address. It refuses with `400`, before the password is checked, a host
    password that arrived over plain HTTP, unless the connection came from
    a loopback address with no forwarding header (`X-Forwarded-For`,
    `Forwarded`, `X-Forwarded-Proto`, `X-Real-IP`) to a Hub whose
    `hub_host` is a loopback name. A proxy on the same machine therefore
    needs HTTPS, or `X-Forwarded-Proto: https` from an address in
    `trusted_proxies`.

### The account

The identity of a host account is its numeric id and its name together,
`<uid>:<name>`, as the program reports them: never the id alone, since two
names can share an id, and never what was typed, since the host decides
the name's case. When the id is linked under another name, or the name
under another id, the sign-in is refused with `auth.account_mismatch` and
an administrator decides. A name deleted and created again on the host
often gets the same id, and the Hub cannot tell. A host account that is
deleted and created again for another person, with the same name and the
same uid, signs in to the old person's Hub account, with its spaces and
tokens. **Removing a host account means disabling or deleting its Hub
account too** (`openseat admin users update <NAME> --disable`).

`create_accounts` and `group_map` work as for other providers, with the
host's Unix groups. The program's `report_groups` limits which groups reach
the Hub. A group name with a control character is dropped. The recorded
issuer is `pam:<machine id>`: a database restored on another host finds
the provider unusable, because uid 1001 there is someone else. The machine
id is that of `/etc/machine-id`: machines started from one image that
share it share the issuer, and a database moved between them is not
refused. Give each machine its own id (`systemd-machine-id-setup` on a
fresh copy).

**Aliases.** PAM may accept a name for an account of another name, by
case or through a module that maps names. The Hub counts the attempt
under the typed name before it asks, and, when the program accepts it,
also checks the counters of the account name it answers with: a name
held back is not signed in through its alias. A failure names no
account, so failures through an alias are counted under the alias only:
the name's counters do not hold back guessing through aliases. Where PAM
maps names, use `allowed_groups` and a host password policy.

### Throttling

Nothing here ever locks a host account. What a stranger can do is delay a
person's sign-in to the Hub, within these bounds. Before the program is
asked, the Hub counts the attempt:

| Counter | Free failures | Then |
| --- | --- | --- |
| A name from one address (IPv6 by /64) | 5 | 1 s, doubling, at most 5 minutes |
| A name from any address | 10 | the same; not for a known browser, until its name has 30 failures in the hour |
| An address with any name | 20 | the same |
| The provider, in the current hour | `failure_budget` (200) | attempts from browsers not known to the account pass a bucket for the whole provider: 5 at once, then one more every 10 seconds, until the hour ends; the event `sign_in.failure_budget_exceeded` once, and the metric `openseat.sign_in.budget_exceeded` |

The failure that uses up a counter's free failures starts its delay, and is
answered with `429` and the wait. A success gives back its own count on
the address and the budget, and clears the name's counters: the address
and the budget count failures, and an office behind one address is not
held back by its people signing in. Beyond the budget the answer says that
sign-in with host accounts is being slowed down because of many failed
attempts, and how long to wait.

A browser that signed in to an account before holds the cookie
`openseat_known` (`__Host-` over HTTPS, 90 days, up to eight accounts). It
passes the name's counter and the budget, and may use four places at the
program kept for it. Signing out takes the account out of the cookie, and
removes the cookie if it named no other. For the CLI, a password exchange
that carries a valid token of the same account (`Authorization: Bearer`)
counts as such a browser. So does typing the host password again for the
`admin` scope. These known attempts are counted too, per name: after 30
failures in an hour, the name's counter applies to them as well until the
hour ends. Five wrong host passwords typed again for the `admin` scope end
the sign-in session they were typed in.

An attempt the program never answered is not counted. The counters are in
the database and survive a restart; the bucket and the known browsers'
places are in memory. Recommended: `allowed_groups`, so that only the
Hub's people can be tried at all, and a password policy on the host, since
throttling slows guessing and cannot stop a weak password.

The Hub checks one sign-in of a name at a time, and at most four from one
address (IPv6 by /64). Another is answered at once with `503`
`auth.busy` and `Retry-After: 5`, and is not counted: a double click is
not a wrong password. The program serves at most 16 sign-ins at once.
Further ones wait in the Hub up to 10 seconds and then get `503`
`auth.busy`; an answer may take up to 25 seconds. The metric
`openseat.pam.wait.duration` shows the wait.

Refusals the Hub answers without the program (a name it would refuse, an
attempt held back) are recorded as events at most 10 a minute for the
provider. The others are counted in one event,
`sign_in.refused_suppressed`, with the provider and the count.

## Errors

| Code | Meaning |
| --- | --- |
| `auth.provider_unavailable` | The provider did not answer, or answered with a server error. |
| `auth.provider_misconfigured` | The Hub's configuration of the provider is wrong: the secret, the issuer, the client, the group map. |
| `auth.provider_error` | The sign-in was not completed: the provider reported an error, or the answer did not pass the Hub's checks. Start again. For SAML, the Hub's log names the check. |
| `auth.no_account` | The person has no account and none is created for them. |
| `auth.username_taken` | An account would be created, but its name belongs to another account. |
| `auth.account_disabled` | The account is disabled. |
| `auth.account_mismatch` | A host account's id or name is linked under another pairing; an administrator decides. |
| `auth.busy` | A sign-in with a host account was not checked: another of the same name, or too many from the same address, are being checked. Try again in a few seconds. |

Each has an entry in [troubleshooting.md](./troubleshooting.md).
