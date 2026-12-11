# The dashboard

The dashboard is the Hub's web application on its own host name (see
[dashboard-token.md](dashboard-token.md) for how it signs in and
[dashboard-build.md](dashboard-build.md) for how it is built). This page says
what the screens of a space show and do beyond reading, and what they leave
undone.

## A space's page

A space's page has a part for each of: Status, Versions, Deployments, Logs,
Runs, Schedule, Parameters, Addresses, Source and Mail. Every part has an address of its own
(`#/spaces/<name>/runs`), so that it can be linked and reloaded. The page
shows what the API answers for the signed-in person, and does nothing the API
would refuse them: a button is shown only to a collaborator or an owner of the space (a
space seen only through its visibility, or by an administrator with no role of
its own, has none), and where the API
refuses all the same, its code and message are shown. The server's list of
features (`GET /meta`) is empty on this release, so no part is hidden by it:
where the API refuses a part (a space of another kind, a role that may not),
the part shows the refusal's message.

### Runs

For a script or a document. The list shows each run's state, what started it,
its version, who asked, its variant and when it ended, newest first, fifty to
a page. **Open** shows one run: its state, version, exit code, the reason it
did not succeed, the values it ran with, and its log, followed until it ends.

**Start a run** asks for a run now. If the active version declares
parameters, the form has a field for each, with its type and, where it has
them, its choices; a field left empty takes the default, and a value is sent
as the text typed, which the API reads in the parameter's type
(`params.invalid` is shown as it is). **Cancel** ends a run that is queued or
running. The runs of a deployment or a rollback are steps of it and have no
Cancel here: the dashboard's token may not end them. Starting and cancelling are things the
dashboard's token does itself ([dashboard-token.md](dashboard-token.md)).

### Schedule

The schedule shows its fields, its time zone, what becomes of missed firings,
its state (active, paused, or waiting for an active version), the next five
firings and the last one that started a run. **Pause** and **Resume** are
made by the dashboard's token itself and take effect at once.

**Set a schedule** and **Clear the schedule** are changes that need a review
([reviews.md](reviews.md)): the dashboard prepares the change, the browser goes
to a page of the Hub's own that says in words what will change (the schedule
as old and new), and the change is made when you press its button there. The
Hub refuses at once what the schedule route would refuse (a service, five
fields that are not five fields, a zone that is none, a schedule that fires
too often), and the dashboard shows the refusal where you are. After the
button the Hub sends the browser back to the dashboard, which comes back to
the same part, says how the review ended ("The change was made.") and shows
the schedule as it now is. A schedule set here lasts until the next
deployment, which takes it from the project file.

### Parameters and variants

The declarations of the active version (name, type, default, choices), and the
variants of a document: each one's values, its schedule and its state, what it
serves and its address. **Render now** asks for a run of the variant, with its
values. **Pause** and **Resume** act on a variant's schedule. The parameters
and the variants themselves are written in the project file (`[params]`,
`[variants.<name>]`) and change with a deployment; no route of the API changes
them, so the dashboard shows where to change them and does not offer to.

### Addresses

The addresses of a space: the one made from its name, its aliases and its
custom domains, with which one names the space, whether a domain has a
certificate, and a link to each. Only the owner of the space sees and changes
them. **Add an address** (an alias, or a custom domain), **Take off** and
**Make primary** are each a strong review ([reviews.md](reviews.md)): the Hub's
page says what changes, and asks for your password (or a sign-in again at your
provider) and the name of the space typed before its button works. The address
list is a read the dashboard's token makes with the scope `read` (DB-35).

### Source

Where the space's code comes from when it is deployed from a Git repository:
the integration, repository, ref, directory, who set it and when, whether the
space follows the ref and, when it was tried, the commit and the number of
tries; when following stopped, why. A collaborator or an owner may change it.
**Set the source** is a strong review (it chooses the code later deployments
run); you need a working connection to the integration, as on the command line.
**Stop following** and **Remove the source** are reviews of the first strength.
The Hub refuses when the review is prepared what the source route would (an
integration that is not a GitHub or GitLab one of kind user, a repository, ref
or directory that is not valid, no connection, following that is off or
refused beside an owner's integration). Deploying from the source is not part
of this screen.

### Mail

Whom the runs of a script or a document are mailed to when they succeed and
when they fail, for the space itself. A collaborator sees it; the owner changes
it with **Change the mail settings**, a review of the first strength that shows
each list as old and new. A variant's own mail settings are shown and changed
with the command line. A Hub with no mail server, a service, and an address
outside the allowed domains are refused when the review is prepared.

## Owed

*   **Sign in again, and back to the same screen.** A call that needs a fresh
    sign-in (an administrator's reads, `403 auth.fresh_signin_required`) shows
    words that say what to do: sign in again at the Hub, then reload. The Hub
    has no page that does it and returns to the dashboard: its "sign in again"
    is a form on the tokens page (`/auth/account/tokens`) that posts to the Hub
    and returns to that page. The dashboard links to the tokens page. A page
    of the Hub that starts a fresh sign-in and returns to the dashboard's
    address is owed; the dashboard then sends the browser to it and back to
    the same screen.
*   **Reviews, for the other screens.** The screens of a space make a review
    only for a schedule, addresses, a source and mail. A change of a setting, a secret, access or
    an integration still shows "This change needs a review, which this screen
    does not make"; the Hub has words for them, and the screens for them (and
    for rolling back) are not built. The Hub's own page of a review returns to
    the dashboard's one page (`/`): a path with no fragment cannot name a
    screen, so the dashboard keeps the screen in the tab's session storage for
    the trip and puts it back.
*   **The Hub's `Date` header and an `expires_in`.** The dashboard counts a
    token's life from its arrival. The Hub does not expose `Date` to the
    dashboard's origin and its answer has no `expires_in`, so the dashboard
    assumes five minutes. Either, from the Hub, makes it exact.
*   **Firefox and WebKit** for the browser tests (DB-21).
