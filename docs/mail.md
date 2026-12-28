# Mail

The Hub can mail people when a run of a script or a document ends: its
readers when it succeeded, its owner when it failed. Mail is off until the
operator names a mail server. A space mails nobody until its owner says
whom. See [jobs.md](./jobs.md) for runs and [schedules.md](./schedules.md)
for runs at set times.

## For operators: the mail server

The `[email]` table of `hub.toml` names the SMTP server. Without `host`,
mail is off.

```toml
[email]
host = "mail.example.com"
encryption = "starttls"
username = "openseat-hub"
password_file = "/etc/openseat/smtp-password"
from = "Open Seat Hub <hub@example.com>"
allowed_domains = ["example.com"]
```

| Key | Default | Meaning |
| --- | --- | --- |
| `host` | unset | The SMTP server: a host name or an IP address. Mail is off without it. |
| `port` | 465 with `tls`, 587 with `starttls`, 25 with `none` | Its port. |
| `encryption` | `"starttls"` | `"tls"` (TLS from the first byte), `"starttls"` (required, never optional) or `"none"`. |
| `ca_file` | unset | Certificates, in one PEM file, trusted for the server instead of the system's. |
| `username`, `password_file` | unset | Signing in, if the server needs it. The two go together. |
| `from` | required with `host` | The sender: `hub@example.com` or `Name <hub@example.com>`. |
| `allowed_domains` | `[]` | Domains to which mail may go at addresses a space lists. |
| `verified_addresses_only` | `false` | Whether users are mailed only at addresses their sign-in provider said it verified, or an administrator set. |

*   With `tls` and `starttls` the server's certificate and name are always
    checked, against the system's certificates or, with `ca_file`, against
    that file's alone. There is no key to switch that off. A server that
    does not offer STARTTLS gets no mail with `starttls`.
*   `none` sends in plain text and is accepted only for a loopback
    address, such as a relay on the same machine.
*   The password file holds the password on one line and must be readable
    by its owner alone, the Hub's user or root (`chmod 600`). The password
    appears in no log, no event and no answer.
*   Connecting (up to the end of signing in) and sending one mail each time
    out after 30 seconds.
*   The Hub greets the server with `server.hub_host`.

Two keys of `[limits]` bound how much mail the Hub sends:

| Key | Default | Meaning |
| --- | --- | --- |
| `mail_per_space_per_hour` | `200` | Mails one space may cause in a clock hour. |
| `mail_per_hour` | `2000` | Mails the Hub may send in a clock hour. |

`openseat-hub check` reports the mail settings and refuses a password file
or a certificate file it cannot use. It does not contact the server; to do
that, an administrator sends a test mail:

```bash
openseat admin mail test ops@example.com
```

It sends one mail at once, without the outbox and its limits, and prints
the server's answer or the error. When the mail was not sent it ends with
exit code 1. Any single plain address may be used.

Without `host`, mail is off: a run's end writes nothing to the outbox, and
nothing waits to be sent later.

A Hub whose mail settings cannot be used (the password file is missing,
for example) starts all the same and says why in its log. It sends no
mail, test mails included, but runs still write their rows into the
outbox. Every try fails as with a server that cannot be reached, and a
row is given up 24 hours after its run ended, with `mail.send_failed`.
Fix the settings and restart the Hub within a day; failure mail of runs
that ended more than a day before is lost.

## For owners: whom a space mails

A space's mail settings are set through the API or the CLI by its owner (in
a [galaxy's space](#a-space-of-a-galaxy), by an `owner` or `admin` of the
galaxy).
They are a property of the space, never read from a bundle, and a
deployment does not change them.

```bash
openseat mail sales-report --on-success viewers,finance@example.com --on-failure owner
openseat mail sales-report             # show them
openseat mail sales-report --clear     # mail nobody
```

The CLI reads the settings and sends their revision with the change, so a
change someone made meanwhile is not undone: the command fails with
`conflict.revision`, and is run again.

Each list holds entries:

| Entry | Who |
| --- | --- |
| `owner` | The space's owner. |
| `collaborators` | Users the space's access rules make collaborators, directly or through a group. |
| `viewers` | Users the space's access rules name as viewers, directly or through a group. |
| An address | That address. |

*   `on_success` is used for a run that `succeeded`; `on_failure` for one
    that `failed`, `timed_out` or was `lost`.
*   An address is one plain address: letters, digits and `._+-`, an `@`,
    and a domain. No name, quotes, comments or line breaks, and no `%` or
    `!`, with which some servers pass a mail on to another address
    (`mail.invalid`). An account's own address that breaks this rule gets
    no mail. Its domain must be in `email.allowed_domains`,
    exactly: a subdomain is not allowed unless it is listed
    (`mail.recipient_not_allowed`). At most 20 addresses per list.
*   A space visible to all users, or public, does not make every user a
    viewer: only the rules count. Being an administrator does not either.
    A user whose server role is `viewer` counts as a viewer whatever a rule
    says.
*   Setting them is refused with `mail.not_configured` when the Hub has no
    mail server, and with `mail.not_job` for a service. Reading them
    (`GET`) needs `space.settings.read`, which a collaborator holds; setting
    them needs `space.notifications.manage`, which the owner holds.

### A space of a galaxy

No person owns the space of a [galaxy](./galaxies.md). The entries mean:

| Entry | Who |
| --- | --- |
| `owner` | Every account that is an owner of the galaxy itself, not through a group. |
| `collaborators` | Accounts that may deploy to the space by its access rules, directly or through a group, or by the galaxy role that the account holds itself. |
| `viewers` | The same, for accounts that may open the space and not deploy to it. |

*   **A group that is a member of the galaxy puts nobody on a list.** To mail
    its accounts, name the group in an access rule of the space, or list an
    address.
*   An account with the galaxy role `admin` may deploy, so it is one of the
    `collaborators`. One with `publisher` or `member` is one of the
    `viewers`, unless a rule of the space lets it deploy. A direct owner of
    the galaxy is on the list `owner` only.
*   The rule of the account that made the space or moved it in counts while
    the account is a member of the galaxy, also through a group.
*   A galaxy whose direct owners are all disabled, or have no address that
    may be used, mails nobody by `owner`.

When a space moves into a galaxy or out of one, its mail settings stay, the
listed addresses too, and `owner` means the new owner from then on. Look at
them after the move with `openseat mail <space>`.

### Mail of variants

Each variant of a document has mail settings of its own, set by the
owner as above with `--variant`, or with `?variant=<name>` in the API
(see [reports.md](./reports.md#mail)):

```bash
openseat mail sales-report --variant apac --on-success apac-sales@example.com
openseat mail sales-report --variant apac             # show them
```

*   A variant's settings take the revision of that variant's own, `0`
    when it has none; two empty lists remove them. Through the API, a
    change sends it in `If-Match` with the variant's name, `apac:1`: each
    variant counts its revisions on its own, and a revision read for
    another variant is refused with `conflict.revision`.
*   A run of a variant with settings of its own mails those lists only.
    The space's own lists get nothing about it, so a variant whose own
    settings have `on_success` and an empty `on_failure` mails its
    failures to nobody.
*   A variant without settings of its own mails its failures to the
    default's `on_failure` list, and sends nothing when a run succeeds:
    readers of the default report are not sent the other variants.
*   `openseat mail --variant` and `GET .../mail?variant=` say which
    applies: `own` is `true` when the variant has settings of its own.
*   The mail names the space and the variant in its subject
    (`<space>, variant <name>: run succeeded`) and in a `Variant:` line of
    its body, and links to `<space address>/.openseat/variants/<name>/`.
    It never holds a parameter's value.
*   The limits below are the space's, shared by the default and every
    variant. A space whose many variants fail at once can reach them.
*   The runs that refresh the variants after each activation mail
    nobody, as a deployment's run does not.
*   A variant that a deployment removes keeps its settings for seven
    days; if it comes back with the same values within them, it has them
    again. Otherwise they are deleted.

## Which runs are mailed

A run is mailed when it reaches its end and will not be tried again. A run
that will be retried mails nobody; its last attempt does.

| Started by | Mail |
| --- | --- |
| A schedule, a request through the API or the CLI, or the space itself through its Hub socket, and their retries | Yes |
| A deployment or a rollback | No: the person doing it is watching |

A cancelled run mails nobody, nor does a firing that started no run.

Besides runs, a space that follows its Git source mails its source owner
once about a commit that following will not try again
([deploy-from-git.md](./deploy-from-git.md#when-a-followed-commit-fails)),
whatever the space's mail settings say. It goes only to that person, only
while they may still deploy to the space (its owner, a collaborator, or an
administrator, also one with no role on the space) and have not switched
mail off. It is tried again and given up as a mail about a run is; its
limit is below.

## Who receives it

The run's end writes one row per entry into an outbox, in the same update
that records the end: a run's result never waits on mail. A run that will
be tried again writes its retry in that update instead, so a Hub that
stops at any moment leaves either the retry or the mail. A space has at
most 500 rows waiting: the end of a run whose rows would go beyond that
writes none, and `mail.rate_limited` says so, once per space and hour,
with `outbox_full`. Those rows count as dropped. The row of the owner's
failure mail is outside this limit and is always written. A task of the Hub
sends the outbox's mail and works out who each entry names when it sends,
not when the run ended. A person removed from the space in between gets
nothing.

*   Only enabled accounts that have an email address and have not
    switched mail off are mailed. With `email.verified_addresses_only =
    true`, only at a verified address: one the sign-in provider sent
    `email_verified: true` with when the account was made, or one an
    administrator set. Some providers never send that claim; with the rule
    on, their users get no mail. `openseat-hub check` says how many
    enabled accounts have an address that is not verified.
*   A person gets one mail per run, whichever entries name them.
*   A listed address is checked against `email.allowed_domains` again: an
    address whose domain the operator removed gets nothing. A listed
    address of an account that switched mail off, or that is disabled,
    gets nothing either. A listed address is an account's when the two
    are the same once letters are put in lower case, in the part before
    `@` as in the domain.

## Limits

Each mail counts against the space's clock hour and the Hub's, the hour
in which it is sent. Within a run the recipients are served in this order:
the owner, collaborators, listed addresses, viewers. When a limit is
reached, the rest of that hour's mails are dropped, and one event per
space and hour, `mail.rate_limited`, says how many the look that reached
it dropped, and which hour.

A mail to the owner about a failure is exempt from the space's limit, and
does not count against it, so a group of viewers that grows can never
silence it. It is bounded on its own: at most 12 per space and clock hour.
Beyond that they are dropped, with `mail.rate_limited`: the owner has
heard of twelve failures that hour already. The bound counts mails and
not failures: in the space of a galaxy with three direct owners it is used up
by four failures.

Nor does the Hub's limit apply to it, which one busy space could
otherwise use up for every other: it is sent when the Hub's hour is full,
and does not count against that hour. The Hub therefore sends at most
`mail_per_hour` mails an hour and 12 more for each space whose runs fail
(24 with the mail below).

The mail to a source owner about a commit that following gave up on is
treated the same way, with a bound of its own: neither the space's limit
nor the Hub's holds it back or counts it, and at most 12 per space and
clock hour are sent, apart from the 12 failure mails of runs, so that
failing runs cannot use up its room. Beyond that they are dropped, with
`mail.rate_limited`.

## Sending

*   One mail at a time, each on a connection of its own.
*   A mail the server refuses for good (a `5xx` answer to the sender, a
    recipient or the end of the data) is given up at once.
*   A mail refused for now (a `4xx` answer), or a server that cannot be
    reached, refuses the connection, TLS or signing in, or does not answer
    in time, is tried again after 1, 5 and 30 minutes and then every 2
    hours. While the server cannot be reached, the other mails due wait as
    well.
*   A row older than 24 hours is given up.
*   When mails of a run were given up, one event `mail.send_failed` names
    the space, the run and how many. It names no address.
*   Rows are deleted when sent or given up. Each mail sent is recorded
    at once, before the next is sent, so a person mailed before a failure,
    or before the Hub stopped, is not mailed again when the rest is tried.
    Only the one mail being sent at the moment the Hub stops can go twice.
*   A row whose recipients cannot be worked out (the database cannot be
    read, for example) is tried again like a mail refused for now, and is
    given up after 24 hours as one mail.
*   A look at the outbox sends for at most 10 seconds, and never once the
    lease may have lapsed. It stops between two mails, even within one
    run; what is left is sent by the next look.

The task runs under the lease `scheduler`, beside the scheduler, and looks
every five seconds.

## The mail

```text
From: Open Seat Hub <hub@example.com>
To: <one recipient>
Subject: [hub.example.com] sales-report: run succeeded
Auto-Submitted: auto-generated

Space:    sales-report
Title:    Weekly sales
Version:  4
Run:      <run id>, started 2026-12-04 07:00:03 UTC, took 2 min 5 s
Result:   succeeded

Open: https://sales-report.apps.example.com/

You get this mail because you are a viewer of sales-report. To stop all mail from this Hub:
openseat account mail off
```

*   For a failure the subject ends `run failed`, `run timed out` or `run
    lost`, the result line adds the reason code, and `Open:` is replaced by
    `Log: openseat runs log <run id>`.
*   `Date` and `Message-ID` are set by the Hub.
*   The address is the one the Hub made from the space's name, never an
    alias or a custom domain. The mail holds nothing the run printed or
    published.
*   The title is the publisher's, the one free text: it appears only in the
    body, on one line, cut to 200 characters, with line breaks and other
    control characters removed. The subject holds only the Hub's host, the
    space's name and the result.
*   The reason is the role, or "the owner of <space> listed this address".

A program is told about the same ends by a notification, which calls an
address with a signed message: see [notifications.md](./notifications.md).

## For recipients: switching mail off

```bash
openseat account mail off
openseat account mail on
```

or the button on the account page (`/account`). It applies to every mail
the Hub would send you, from every space.

## API

| Request | Who | Body and answer |
| --- | --- | --- |
| `GET /api/v1/spaces/{name}/mail` | collaborator, scope `read` | `{on_success, on_failure, set_by, revision}`, empty lists and revision `0` when none are set. `?variant=<name>`: a variant's own, with `variant` and `own` |
| `PUT /api/v1/spaces/{name}/mail` | owner (`space.notifications.manage`), scope `deploy` | `If-Match` with the `revision` read; `{on_success, on_failure}`; two empty lists remove them. A revision that is no longer the stored one is refused with `409` `conflict.revision`. `?variant=<name>`: a variant's own, with `If-Match` `<name>:<revision>`; `409` `conflict.revision` for another variant's; `404` `variants.unknown` for a name the settings do not have |
| `PUT /api/v1/users/me/mail` | any user, scope `deploy` | `{off}`; answers the user, with `mail_off` |
| `POST /api/v1/admin/mail/test` | admin | `{to}`; answers `{accepted, answer}` or `{accepted, error}`, or `409` `mail.not_configured` |

## Events

| Event | When |
| --- | --- |
| `space.mail_changed` | The owner set the space's mail settings. |
| `mail.rate_limited` | A limit dropped mails of the space in an hour, or its outbox was full; once per space and hour, with the run and the number dropped. |
| `mail.send_failed` | Mails of a run were given up; with the run and how many. |
