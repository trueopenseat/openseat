# The dashboard

The dashboard is the Hub's web application on its own host name (see
[dashboard-token.md](dashboard-token.md) for how it signs in and
[dashboard-build.md](dashboard-build.md) for how it is built). This page says
what the screens of a space show and do beyond reading, and what they leave
undone.

## A space's page

From piece FE-P1b a space's page has five parts, Overview, Deploys, Logs, Access and Settings, with a second row of links for what each holds; every address below still works. It had a part for each of: Status, Versions, Settings, Secrets,
Access, Integrations, Deployments, Logs, Runs, Schedule, Parameters,
Addresses, Source, Mail and Notifications, of which
it shows the parts of the space's kind: a service has no Runs, Schedule or
Parameters; a script or a document has them. Notifications, Settings, Secrets
and Integrations are shown to collaborators and owners of a space of any kind,
and not to a viewer; Access is shown to the owner alone. Every part has an address of its own
(`#/spaces/<name>/runs`), so that it can be linked and reloaded. The page
shows what the API answers for the signed-in person, and does nothing the API
would refuse them: a button is shown only to a collaborator or an owner of the space (a
space seen only through its visibility, or by an administrator with no role of
its own, has none), and where the API
refuses all the same, its message and its code are shown. The code is a link to
its entry in the documentation site's page of error codes (the link sends no referrer), and a few refusals add a sentence that says what to
do. A code that is not of the form `area.reason` is shown as text. The
server's list of
features (`GET /meta`) holds `notifications` when the operator turned them on, which
the Notifications part uses to say that they are off; no part is hidden by it.
A viewer of a script or a document sees its Runs, which the Hub lets
viewers read, and its Parameters part with the variants only (the declared
parameters are shown to collaborators and owners), and not its Schedule, which
only collaborators and owners read; where the API refuses a part all the same, the part shows the
refusal's message.

### Logs

The Logs part follows the log of the space. It opens on **All instances**,
the merged log, where each line begins with the first eight characters of the
id of the instance that wrote it. The list above the log names each running
instance as its short id, its version and its state; choosing one opens
the log of that instance alone, with no prefix. The address of the screen
holds the choice (`#/spaces/<name>/logs/<instance id>`), so the log of one
instance can be linked and bookmarked. The Instances table of the Status part
shows the short id of each instance (the whole id is its tooltip) and a
**Log** link to its log. If the address names an instance the Hub does not
know, or one that has ended, the Hub's answer is shown with a link back to
All instances. When the followed instance ends, the note under the list says
"This instance has ended." The log of an instance that has already ended is
not shown.

The log of one instance has a header between the list and the search. It says
which instance this is: its whole id, its version, its state, the slots in use
("1 of 4") and when it started. It says whether the instance runs the space's
current settings or older ones (it is replaced when it ends), when the Hub
says. Where the Hub gives them, it also names the pod and the node (the node
is shown to administrators). The header is a picture of the moment the screen
was opened and is not refreshed. The note under it says which instance is
followed. All instances has no header.

Two checkboxes, **Standard output** and **Standard error**, both checked,
choose which streams of the instances show. A line the Hub wrote itself always
shows. The boxes and the search act together on the lines already loaded; the
Hub is not asked again.

### Runs

For a script or a document; a service has no such part. Viewers read it too:
the list, one run and its log, without the values a run was given and
without any button. The list shows each run's state, what started it,
its version, who asked, its variant and when it ended, newest first, fifty to
a page. **Open** shows one run: its state, version, exit code, the reason it
did not succeed, the values it ran with, and its log, followed until it ends.

**Start a run** asks for a run now. A document takes no values for one run,
so its form has the button alone (the dashboard knows the document types
`quarto`, `rmarkdown` and `static`; a document type an operator defines shows
value fields, and the Hub refuses them with `params.use_variant`); its variants (Parameters) render with
values. For a script, if the active version declares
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

### Notifications

The one address the Hub tells when a run or a deployment of the space ends (see
[notifications.md](notifications.md)). Collaborators and the owner see it; a
viewer is shown no such part. The part shows the **host** the Hub posts to, and
never the address or the signing secret: neither is in what the API answers. It
shows what the notification is told (`failure` or `always`), whether it is active
or suspended (when the owner of the space changed, the new owner sets it again),
who set it, the last delivery and when, and the counts of calls given up and
dropped. The owner has **Clear the notification**, a review of the first strength
that names the space and the host, and makes the same change as
`openseat notify --clear` (`DELETE /spaces/{name}/notify`, which needs the owner
of the space) and records `notify.cleared`; a collaborator is told that only the
owner clears it. **Setting** a notification, **making a new secret** and **asking
for a test delivery** are not done here, because each shows a secret once and the
dashboard never sees one; the part shows the commands (`openseat notify -s
<space> --url ...`, `--rotate-secret`, `--test`). When notifications are off on
the Hub (`notifications.enabled`), the part says so: a stored notification is
still shown and Clear still works, and nothing is sent.

### Versions and rolling back

The versions the space keeps, newest first: number, whether it serves, when
it was made, how (a request, a followed source, a rebuild), its source and
its interpreter. A collaborator or an owner has **Roll back** on each version
that does not serve and that this release can read. A rollback is a review of
the first strength ([reviews.md](reviews.md)) unless it brings back a strong
setting: the Hub's page says which version the space goes back to, what that
does by the kind of space (a service's instances are replaced; a job or a
document runs that version's code from now on, a document with no kept output
is rendered first), and whether the settings the version was deployed with come
back or the space keeps the ones it has now (the box under the table, "Keep the
settings the space has now", chooses; the command line's `--keep-settings`).
When they come back, each setting that differs is listed, old to new, and so is
the schedule (changed, given or removed). A rollback that restores a strong key
(`launch.env.*`, `launch.command`, `resources.network`, the identity settings,
or a key the Hub has no review for) is a strong review and takes the password
and the name of the space, as a change of that setting would. The words also say
which settings the owner approved change, and the review is refused if the
space changed after it was prepared. If the space
follows its Git source now, the words say that following stops. The Hub refuses when the review is
prepared what the rollback route would (a version the space does not keep, one
built on another backend, one this release cannot read, a backend that does not
admit the person) and the version that serves already; the dashboard shows the
code and message. The Hub makes the rollback as a change of the space, which
the review's outcome says is begun, not made: its end is on the Deployments
part. It is refused with `review.object_changed` when another change of the
space is not over. The Access tab reads the rules again when a button is
clicked and applies only that button's action to them. The review is the only change of its page.

### Settings

What the space has set, as the API stores it (a setting left out has its
default), and a row for each setting the Hub has words for: the value now, a
box for a new one, and **Review the change** and **Return to default**; a
setting that is a switch has **Turn on** and **Turn off**. The dashboard types
the value for the Hub (a whole number, a number of cores, or the text
typed: a time such as `30s`, a size such as `512MiB`, a word such as `deny`)
and refuses an empty or malformed one before it asks; the Hub's refusal of a
value (`settings.invalid`) is shown as it is. Settings of the first strength
(capacity, retention, the limits of a session, the cpu, memory and number of
processes, a job's timeout, concurrency and retries) are confirmed with the
button on the Hub's page; those marked with a star in the table (the network,
the identity given to the process, passing on the authorization header, the
connect identity) and the variables of the launch environment need the
password and the name of the space typed. The launch environment is listed
apart, with **Remove** for each variable and **Set a variable**. The launch
command, a job's schedule (the Schedule part has it) and the settings of
variants are not changed here: the command line and the project file have
them. Collaborators and owners may change settings; the Hub's review refuses
a key its words do not cover.

### Secrets

The names of the space's secrets and when each was changed: never a value,
because the API never gives one back. **Delete** is a review of the first
strength. **Set a secret** takes a name and a value and is a strong review
(a secret reaches the instances as an environment variable, as `launch.env`
does): the person gives the password and the name of the space on the Hub's
page. The value is typed into a password field, sent once to prepare the
review (where the Hub seals it, and empties it when the review ends or runs
out) and the field is emptied at the same moment. It is never drawn on a
screen, written to the session storage or kept in any variable of the page,
and the dashboard's token cannot read it back.

### Access

For the owner alone: who may open the space (private, all users, public) and
the rules that give a user or a group the role of viewer or collaborator. The
owner has every role with no rule. Each button prepares a review that carries
the whole list as it would be, so that **Make it public**, **Make a
collaborator**, **Take away** and **Give a user or a group a role** (a name and
whether it is a group) are each a strong review: the Hub's page lists the
visibility and each rule given, replaced or lost, each person by name, kind and
id, and asks for the password and the name of the space. The review is made on
the revision the space had when it was prepared, and refused if the space, or
the account a name stood for, changed meanwhile. Giving the role of owner is
not offered.

### Integrations

The integrations attached to the space, as whom each acts (viewers, the
service, the owner) and who attached it. Collaborators and owners see the
list; the owner has **Detach** and **Attach an integration**, a name with a
button for each way of acting. Each is a strong review: the Hub's page names
the integration by name, kind and id, and for an attachment as the owner's the
parts of the space that changed since the owner last approved it. An
attachment as the owner's carries the state of the space the owner saw, which
the dashboard takes from the space's own answer (`owner_approval`); the Hub
refuses it with `conflict.revision` if the state moved. An attachment for the
service needs an administrator, as the route does, and the Hub's refusal is
shown. Registering an integration is an administrator's change (Administration).

## Administration

An administrator sees **Administration** in the frame, with **Users** and
**Groups**. Nobody else sees the link, and the address `#/admin/...` is "Not
found" for them (the Hub refuses their calls all the same, with
`auth.forbidden`).

**Empty lists.** A list with nothing in it says why, in its first sentence, and
below it what to do: the command that makes the thing (named in code), or who
may make it ("A collaborator or the owner can start one."). The commands are
those of the [command reference](cli.md). A person who may not make the thing
is not told to.

**The sign-in again.** An administrator's reads (the users, a user, the groups,
a group, a user's identities) are answered to a dashboard token only if its
session proved who the person is within the last 15 minutes: a password typed,
or a provider asked again. Otherwise the Hub answers `403
auth.fresh_signin_required`. The screen then shows "Sign in again", which sends
the browser to the Hub's page `/auth/dashboard/fresh`, takes the password (or
sends the person on to their provider, if the provider is set to ask again,
`fresh_sign_in`) and returns to the dashboard and to **the same screen**, with
a new token. The session is kept and made fresh in place, so the person's other
tabs go on and read again at once; no new session is made. The trip is the one
of the first sign-in (session storage, three tries in a tab at most). The page
is for administrators and for the session that proves. An account that cannot
prove a fresh sign-in (a provider that does not set `fresh_sign_in`, an account
with no password) gets a page that says so and names the command line:
`openseat login --admin`, then `openseat admin users ...` or `openseat admin
groups ...`.

**Users.** The list (name, email, role, state, groups). Per user, the buttons
make a review: a role (`Make administrator`, `Make publisher`, `Make viewer`,
for the roles the user does not have), `Disable` or `Enable`, `Reset password`.
**Create a user** takes a name, an optional email and a role. The buttons are
not drawn for the administrator's own account: its row says "Your account.
Another administrator disables, demotes or deletes it." An administrator cannot
disable, demote or delete their own account, whoever else is an administrator;
the Hub refuses it with `409` `user.self_lockout`, for a review when it is
prepared and again when it is agreed to. Resetting one's own password is not
affected.

**Groups.** The list with members. A group is created with members, members are
taken off one by one or added by name, and a group is deleted. A group of a
sign-in provider is changed at the provider: the Hub refuses its members with
the reason when the review is prepared.

Every change is a **strong review** of the Hub's own (see
[reviews.md](reviews.md)): it names no space, the page asks for the password
and the name of the account or group, and the Hub makes it as the person. A
one-time password (a new account, a reset) is shown once, on the Hub's page
after the agreement, with a back link; it is in no redirect and no row.
A fresh sign-in made through the dashboard also counts as the Hub's
five-minute proof of the same session, as an ordinary fresh password sign-in
does: the tokens page for a provider's account, and the approval of devices
below administrator, accept it for those minutes.
Changing an email and deleting an account are not on these screens: they are
made with `openseat admin users`.

## The server's parts

Beside **Users** and **Groups**, an administrator's **Administration** has
these screens. The reads of **Backends**, **Nodes**, **Images**, **Events** and
**Status** need the same fresh sign-in as the users do (an administrator's
reads). **Integrations** and **Content types** (and the interpreters on it) are
plain reads of the Hub and need none; their changes are reviews all the same.

*   **Integrations.** The list (name, display name, template, kind, client id, scopes, redirect address). **Register**
    takes a template (GitHub, GitLab or a generic OAuth 2 provider, one form
    each), a name, a display name, the client id and the client secret, and for
    OAuth 2 the endpoints; **Change** takes a display name, scopes or a new
    secret; **Delete** says what goes with it. Each makes a strong review. The
    secret is typed on the dashboard once, sealed in the review, and shown
    nowhere: not in the words, not on the Hub's page, not in a list. **Delete**
    names the spaces whose attachment, grants or Git source go with it; if that
    set has changed when the review is agreed to, the Hub refuses
    (`review.object_changed`). The
    number of connections is not on the list, because the dashboard's token
    reads integrations as an ordinary read.
*   **Backends.** The list, and **Stop**, **Open** or **Close** for each, as a
    strong review that says what the backend holds (spaces, instances). The
    default backend cannot be closed: the Hub refuses it when the review is
    prepared. Stopping a backend that is stopped already is allowed: it stops
    again what a stop that failed in part left running. If a step after the state
    was written fails, the review page says the state was written and the stop
    is incomplete, and what to do (prepare a stop again, or `openseat admin
    backends`).

    For a backend of the `kubernetes` kind the part shows, under the list,
    what the Hub knows of how it reaches the cluster, as it last found it
    (read only; the page asks the cluster nothing, and no `check` runs from
    it): the namespace of content pods; whether the Hub runs in the cluster or
    outside it, and for a Hub outside the route to the pods, direct or relay,
    with the relay's address; when the Hub last read a complete list of the
    cluster's pods, which is the last time it found the API to answer (none
    since the Hub started is said as such); the credential the Hub reaches the
    API with, its kind, how near its end it is and when it ends, never its
    value; the protections for instances, builds and runs, each present,
    partial, missing or pending with the reason the Hub records, and when each
    was decided; `hub.lock` (its mode, whether its gate is open or shut, how
    long ago it was last confirmed, and why it is shut: that text can name the
path of `hub.lock` and the error the file system gave, as `admin status` does,
and is read by an administrator with a fresh sign-in only); why the Hub's machine
    for the backend stood down, if it has; and the sweep of pods without a row.
    All of it is in the answer of `GET /api/v1/admin/backends` (bounded as the
    status is: a part it did not read is named in the entry's `unknown`)
    (`kubernetes`, `api_token`, `sweep`, `established_at`), which the dashboard's
    token reads as it reads the other administrator's reads; the namespace,
    relay address and the cluster's words are foreign text and reach the page as
    text. **Status** shows the same for each such backend. Other kinds show
    nothing more than before.
*   **Nodes.** The members of the cluster, with each node's state in words:
    for a node that drains, since when (`drained_at`), its deadline, or that
    it has none, and whether nothing is left on it; and the versions it lists
    and cannot start, with the space and number, and that a newer release wrote
    what this release cannot read (`Version.not_understood`,
    `node.version_unavailable`). An active node has a **Drain** button, which
    prepares a review of the kind `node_drain` with the deadline typed under
    the table (none, or a duration such as `30m`). The review's page names the
    node and says what draining does: it leaves the balancer, its instances end
    as others take their place, no new work starts there, the deadline, and
    that there is no way back (the API has no undrain). The Hub makes the
    drain of `POST /api/v1/admin/nodes/{name}/drain`, with the route's own
    guards and in its words (`node.not_drainable` on SQLite, for a node that is
    no member, for one that ended or is not active yet, and for the last
    active node; a node that drains already is refused when the review is
    prepared with `node.not_drainable`, in words that say since when). No button is offered for the node that is the only
    active member, nor for one that is not active. At the agreement the Hub
    refuses with `review.object_changed` a node that is another start of its
    name, or no longer active.
*   **Images, Content types, Status.** Read-only. Status lists the server's warnings first; a part the Hub did not read (the gate of `hub.lock` is shut, or a read did not answer in 2 s) is shown as unknown and never as absent, and a warning says why.
*   **Events.** The Hub's event log, oldest first, over a window (the last 24
    hours by default) with a search over what is loaded, and **Load more**. A
    client address is never shown in an event's detail, and an event of a space
    that has been deleted says "A space since deleted" (`space_gone`) where the
    Hub's own events show no space.

A space's **Status** lists, for an instance on a `kubernetes` backend, its pod:
the name, the phase, the restarts of its containers, when the cluster made it,
when the Hub saw it, and a **Node** column where the Hub gave a node. The Hub
gives the node to an administrator whose token has the `admin` scope, and to a
dashboard token of an administrator whose sign-in by proof is within fifteen
minutes (as for the administrator's reads); to anyone else it leaves it out,
and the page shows the column only when a row has a node. A phase or restarts
the cluster's status did not give is shown as "Unknown", never made up.

The Hub has these from the last complete list of the pods of each backend, which
it reads about once a minute. It asks the cluster nothing when the page is read,
so a pod the Hub has not listed yet shows no row. A list that was cut, or an API
that did not answer, leaves the earlier list in place with the time it was read:
once that time is more than ten rounds (ten minutes) old the Hub marks the pods `stale`, and
the page says "As last seen at" that time. The pod is looked for on every
backend's list by its name, which carries the instance's id, so an instance left
on the backend its space moved from still shows its pod. The phase, the node and
the restarts are the cluster's words and reach the page as text.

**Not here.** Caches have no API and are left out. Rebuilding images and
reloading, detecting and checking a content type stay with the command line
(`openseat admin`).

## Owed

*   **The Hub's `Date` header.** The dashboard counts a token's life from
    the arrival of the answer, by the answer's `expires_in`
    ([dashboard-token.md](dashboard-token.md)). A Hub older than `expires_in`
    does not send it, and does not expose `Date` to the dashboard's origin, so
    the dashboard then assumes five minutes. Exposing `Date` is not owed
    while `expires_in` is sent.
*   **Firefox and WebKit** for the browser tests (DB-21).
