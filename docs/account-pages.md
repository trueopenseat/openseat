# The password, tokens and sessions pages

Three pages of the Hub, beside your account page (`/auth/account`), let you
manage your own sign-in in a browser. All are made by the Hub and have no
script. Open them from the links on the account page.

| Page | Address | What it does |
| --- | --- | --- |
| Password | `/auth/account/password` | Changes your password. Signs you out everywhere else. |
| Tokens | `/auth/account/tokens` | Lists your API tokens, makes one, revokes one. |
| Sessions | `/auth/account/sessions` | Lists where you are signed in in a browser; ends one, or all the others. |

You must be signed in. If you are not, the page sends you to the sign-in
page and you come back to it.

## The fresh proof

A cookie in a browser can be stolen. So the pages that make a lasting
credential do not trust the sign-in alone. They ask you to prove who you
are again, on the page itself, and the proof may be at most five minutes
old:

*   An account with a **local password** types the password again in the
    form.
*   An account of the **host** (`type = "pam"`) types the password of its
    host account again.
*   An account that signs in at an **OIDC or SAML provider** is sent to the
    provider to sign in again, and comes back to the form. The form then
    works for five minutes. This is only done for a provider that the
    operator set `fresh_sign_in = true` on (see
    [configuration.md](./configuration.md#authproviders)). The setting is
    off by default, because the Hub cannot see whether a provider really
    signs a person in again when asked. If the account is linked to more
    than one provider, the first one that is set is used.

The same proof is asked by the page for Posit Connect's tokens
(`/auth/account/connect-tokens`), by `openseat login --fresh` and by
`openseat login --admin`. `fresh_sign_in` is the one rule for all of them.
A plain `openseat login` asks for the password again, or for a browser
session that is at most five minutes old.

An account of a Hub with `auth.local = "admin_only"` that is not an
administrator has no password here: no page asks it for one, and the
password page says so.

The proof is needed to **make a token** and to **change the password**, and
for every scope: `read`, `deploy`, `run` and `admin` alike. Revoking a token
and signing out the other sessions do not need it.

The same rule holds in the Hub's code that makes a token (the one the API
calls): when the caller is a browser session and not a token, the session's
sign-in must be at most five minutes old. Today the Hub's API takes tokens
in the `Authorization` header and no cookie, so a cookie that reaches the
API is refused at once with `auth.invalid_credentials`. A caller that is a
token is not asked for a proof here; its own scopes rule, as before.

### An account that cannot give the proof

An account that signs in only at a plain OAuth 2.0 service, or at a provider
the operator has not set, cannot prove a fresh sign-in on a page. The
tokens page says so and shows the command to use instead, and does not send
you to the provider again and again:

```bash
openseat login
openseat tokens create --label <label> --scope <scope>
```

Such an account has no password on the Hub, so the password page tells you
to change the password where it is kept.

## The tokens page

The page lists your own tokens that have not expired: the label, the kind
(the Hub's own or for Posit Connect's clients), every entry of its scope,
a role by its name, when it
expires and when it was last used (or "Never"). Each has a **Revoke**
button. A revoked token stops working at once. The page never shows
another person's tokens.

To make a token, fill in:

*   a **label** that says what the token is for;
*   the **scopes**: `read`, `deploy` and `run`, and `admin` if your account
    holds a server permission other than `server.spaces.create`. A space
    name in the optional field limits `deploy` and `run` to that space;
*   optionally **more entries**, such as `space.logs.read:sales` or
    `space-role:viewer`, separated by spaces or commas. They are added to
    the boxes and are checked as `openseat tokens create --scope` checks
    them ([cli.md](./cli.md#openseat-tokens)). The space field does not
    limit them;
*   when it **expires**: 30 days, or one of the longer times the operator's
    `auth.token_max_lifetime` allows;
*   your password, if the page asks for it (see above).

The page then shows the value of the token **once**. Copy it then: the Hub
keeps only a hash and cannot show it again. The page is sent with
`Cache-Control: no-store`.

If you sign in again at the provider and it names another account than
yours, the sign-in ends with a page that says so, and nothing is proved.

## The password page

Type your password now, and the new one twice. The new one must follow the
same rules as before (at least 12 characters, and not the same as the old
one).

When it is changed:

*   you stay signed in in this browser;
*   every other browser sign-in of yours ends;
*   **every API token of yours is revoked**, the one the command line uses
    too. Run `openseat login` again where you used one;
*   the approvals of `openseat login` that were made in a browser and that
    the command line has not yet collected end too, so a sign-in approved
    with the old password gives no token afterwards.

The page also has **Sign out everywhere else**. It ends every other browser
sign-in of yours and keeps this one. It ends the approvals of
`openseat login` that were made in a browser and not yet collected, as the
sessions page does (below). It does not touch your tokens.

## The sessions page

It lists your own browser sign-ins, the newest first: when each began and
when it was last used, with the one you are looking at marked **(this
session)**. How a session signed in is shown only where the Hub recorded
it: the time of a proof (a password the Hub checked, or a sign-in again at
a provider), and, for a session made through SAML, the latest time it can
last. A session made before that was recorded, or without a proof, has no
such line; nothing is guessed.

**End this session** ends one of them. **End all other sessions** ends
every one but this one. If you end the session you are using, you are sent
to the sign-in page. Neither asks for your password again: they need the
signed-in browser and the form of the page, which the Hub signs for that
browser session alone and refuses from another. A session of another person,
or one that does not exist, is answered as not found.

Ending sessions also ends:

*   the content sessions of the ended browser sessions, as every sign-out
    does;
*   the approvals of `openseat login` that you made in a browser and that
    the command line has not yet collected. The Hub does not record which
    of your sessions made an approval, so all of yours that wait go, and
    the command line asks again.

Your API tokens and your tokens for Posit Connect's clients stay. They are
credentials of their own: list and end them on the tokens pages.

## Forms from other sites

The forms of these pages are refused when they are posted from another
site, as the other forms of the Hub's pages are: the Hub host refuses a
`POST` whose `Origin` is not its own.
