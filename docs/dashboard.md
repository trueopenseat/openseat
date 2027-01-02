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
Parameters; a script or a document has them. A part is shown to a person
whose role in the space, a custom one included, holds the permission its reads
need:

| Permission | Parts |
| --- | --- |
| `space.open` | Status, Parameters |
| `space.deployments.read` | Versions, Deployments |
| `space.logs.read` | Logs, and the instances on Status |
| `space.runs.read` | Runs |
| `space.settings.read` | Settings, Secrets, Integrations, Schedule, Source, Mail, Notifications |
| `space.access.read` | Access, Addresses |

Every part has an address of its own
(`#/spaces/<name>/runs`), so that it can be linked and reloaded. The page
shows what the API answers for the signed-in person, and does nothing the API
would refuse them: a button is shown only to a person who holds the permission
of its change in the space (the Hub lists them in `my_permissions`), and a part
with no button for the person says so. Where the API
refuses all the same, its message and its code are shown. The code is a link to
its entry in the documentation site's page of error codes (the link sends no referrer), and a few refusals add a sentence that says what to
do. A code that is not of the form `area.reason` is shown as text. The
server's list of
features (`GET /meta`) holds `notifications` when the operator turned them on, which
the Notifications part uses to say that they are off; no part is hidden by it.
The seeded role `viewer` sees the Runs of a script or a document, and its
Parameters part with the variants only: the declared parameters need
`space.settings.read`, as the Schedule does. Where the API refuses a part all the
same, the part shows the refusal's message.

Overview also says who owns the space. For a space of a galaxy that is the
galaxy, with a link for a person who may open it, and the volumes that the
space uses: each with the path inside the space, and whether the space writes
to it or only reads it. The volumes need `space.settings.read`.

The card of the instances says how many run, and names the others by their
state: "1 running, 1 exited".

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
needs `server.status.read` and a fresh sign-in). The header is a picture of the moment the screen
was opened and is not refreshed. The note under it says which instance is
followed. All instances has no header.

Two checkboxes, **Standard output** and **Standard error**, both checked,
choose which streams of the instances show. A line the Hub wrote itself always
shows. The boxes and the search act together on the lines already loaded; the
Hub is not asked again.

### Runs

For a script or a document; a service has no such part. It needs
`space.runs.read`, which the seeded role `viewer` holds: the list, one run and
its log. The values a run was given need `space.outputs.read`, and the buttons
`space.runs.start`. The list shows each run's state, what started it,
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
Cancel here: a deployment is cancelled as a whole, on its own screen. The run
of a migration has the trigger "database migration". Starting and cancelling are things the
dashboard's token does itself ([dashboard-token.md](dashboard-token.md)).

### A state, and Save

Where you set a state that lasts (who can open a space, a setting with fixed
values, an active or paused schedule, following a source, which address names
the space, an enabled account, an open backend), the page shows every state.
The present one is chosen and has the mark "current". **Save** can be used
only when you chose another. A change that needs a review goes to the Hub's
page first, and until you agree there the dashboard shows the state the Hub
has. A state you may not set is shown, cannot be chosen, and says why.

### Schedule

The schedule shows its fields, its time zone, what becomes of missed firings,
its state (active, paused, or waiting for an active version), the next five
firings and the last one that started a run. Active or Paused is a
[state with Save](#a-state-and-save); the dashboard's token makes the change
itself, and it takes effect at once.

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
values. A variant's schedule is Active or Paused, set in its row. The parameters
and the variants themselves are written in the project file (`[params]`,
`[variants.<name>]`) and change with a deployment; no route of the API changes
them, so the dashboard shows where to change them and does not offer to.

### Addresses

The addresses of a space: the one made from its name, its aliases and its
custom domains, with which one names the space, whether a domain has a
certificate, and a link to each. The part needs `space.access.read`, and its
buttons `space.addresses.manage`. **Add an address** (an alias, or a custom domain), **Take off** and
another choice under **The address that names the space** are each a strong review ([reviews.md](reviews.md)): the Hub's
page says what changes, and asks for your password (or a sign-in again at your
provider) and the name of the space typed before its button works. The address
list is a read the dashboard's token makes with the scope `read` (DB-35).

### Source

Where the space's code comes from when it is deployed from a Git repository:
the integration, repository, ref, directory, who set it and when, whether the
space follows the ref and, when it was tried, the commit and the number of
tries; when following stopped, why. Changing it needs `space.deploy`.
**Set the source** is a strong review (it chooses the code later deployments
run); you need a working connection to the integration, as on the command line.
**Following the branch or tag** is On or Off. Turning it off, and **Remove the
source**, are reviews of the first strength. Turning it on sets the same source
again in your name, which is a strong review.
The Hub refuses when the review is prepared what the source route would (an
integration that is not a GitHub or GitLab one of kind user, a repository, ref
or directory that is not valid, no connection, following that is off or
refused beside an owner's integration). Deploying from the source is not part
of this screen.

### Mail

Whom the runs of a script or a document are mailed to when they succeed and
when they fail, for the space itself. A person with
`space.notifications.manage` changes it
with **Change the mail settings**, a review of the first strength that shows
each list as old and new. A variant's own mail settings are shown and changed
with the command line. A Hub with no mail server, a service, and an address
outside the allowed domains are refused when the review is prepared.

### Notifications

The one address the Hub tells when a run or a deployment of the space ends (see
[notifications.md](notifications.md)). It needs `space.settings.read`. The part shows the **host** the Hub posts to, and
never the address or the signing secret: neither is in what the API answers. It
shows what the notification is told (`failure` or `always`), whether it is active
or suspended (when the owner of the space changed, the new owner sets it again),
who set it, the last delivery and when, and the counts of calls given up and
dropped. A person with `space.notifications.manage` has **Clear the
notification**, a review of the first strength
that names the space and the host, and makes the same change as
`openseat notify --clear` (`DELETE /spaces/{name}/notify`) and records
`notify.cleared`; another person is told that their role does not let them
clear it. **Setting** a notification, **making a new secret** and **asking
for a test delivery** are not done here, because each shows a secret once and the
dashboard never sees one; the part shows the commands (`openseat notify -s
<space> --url ...`, `--rotate-secret`, `--test`). When notifications are off on
the Hub (`notifications.enabled`), the part says so: a stored notification is
still shown and Clear still works, and nothing is sent.

### Versions and rolling back

The versions the space keeps, newest first: number, whether it serves, when
it was made, how (a request, a followed source, a rebuild), its source and
its program: the interpreter's version, or what it was built with ("Rust
1.97.0", "Elixir 1.18.4, Erlang/OTP 27.3.4"). A program that its publisher
uploaded is "Uploaded program" with the first 12 characters of its SHA-256; the
whole value is shown when the pointer rests on it, and is what a screen reader
reads. When such a version is the active one, the Overview says so too: "The
program that serves was uploaded. The Hub did not build it." (for a job, "that
runs"). It is said to whoever may list the versions. A person with `space.deploy` has **Roll back** on each version that
does not serve and that this release can read. A rollback is a review of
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
space is not over. The review is the only change of its page.

### Deployments

The deployments of the space, each with a screen of its own that follows its
state, its phases and its log. While the command that changes the database
runs, the state is "migrating the database".

A person with `space.deploy` has **Cancel the deployment** there, for as long
as the Hub would still cancel it: not once the new version is being activated.
In a state that the dashboard does not know it is not offered.
It asks first. While the database is migrated, the question says that a part
of the changes may already be in the database and that the Hub does not undo
them. A deployment that ends before the cancel arrives is shown with its true
end. The dashboard's token does this itself, with no review
([dashboard-token.md](dashboard-token.md)).

A message of more than 400 characters is shown with its beginning, and **The
whole message** opens the rest with its line breaks; one of several short
lines is open at once. It is shown as text, up to 20,000 characters. A state
or a phase of a newer Hub is shown by its name.

### Settings

What the space has set, as the API stores it (a setting left out has its
default), and a row for each setting the Hub has words for: the value now, a
box for a new one, and **Review the change** and **Return to default**. A
setting with a few fixed values (On and Off; allow and deny) shows them as
[a state with Save](#a-state-and-save). One that is not set has the state
Default as well: the Hub's answer does not say what the default comes to, so
the page does not either. The dashboard types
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
them. The changes need `space.settings.edit`; the Hub's review refuses
a key its words do not cover.

### Secrets

The names of the space's secrets and when each was changed: never a value,
because the API never gives one back. A value the Hub makes for the space is
named under the table, "`SECRET_KEY_BASE` is provided by the Hub": it is no
secret of the space, and there is nothing to change or delete. The changes need `space.secrets.edit`. **Delete** is a review of the first
strength. **Set a secret** takes a name and a value and is a strong review
(a secret reaches the instances as an environment variable, as `launch.env`
does): the person gives the password and the name of the space on the Hub's
page. The value is typed into a password field, sent once to prepare the
review (where the Hub seals it, and empties it when the review ends or runs
out) and the field is emptied at the same moment. It is never drawn on a
screen, written to the session storage or kept in any variable of the page,
and the dashboard's token cannot read it back.

### Access

Who may open the space (private, all users, public) and the rules that give a
user or a group a role in it. The owner has every role with no rule. The list
**Who can use this space, and why** has a line for each rule and one for a
space that is not private. For a space of a galaxy it also has a line for each
role of the galaxy, with how many people hold it, and for each of its groups;
only a person who may open the galaxy sees those. An account that is disabled
is not counted there, and its own rule says that it gives nothing. A public
space has a line for who is not signed in, who can only open it. What a user
may do is also limited by their server role, which the page says under the
list. A Hub of an older release does not say why somebody may use the space:
then the list has the rules and the visibility. A person
with `space.access.read` sees the part; one with `space.access.manage` also has
its buttons:

*   **Who can open this space**: Private, All users or Public, as
    [a state with Save](#a-state-and-save). Everyone
    holds the role `viewer` in a space that is not private, so opening a space
    and making it private again need every permission of `viewer` too. A person
    who lacks one sees the states and cannot choose them, and each says why.
*   **Give a user or a group a role**: a name, whether it is a group, and the
    role.
*   **Change the role** and **Take away**, beside each rule. A rule whose role
    holds more than the person does has neither, and says so. A rule that
    counts only while its user is a member of the galaxy can only be taken
    away. No other change on this page removes such a rule, and a new rule for
    the same user is refused until it is gone.

A role is picked from all the space roles of the Hub, the custom ones and
`owner` included, each with its description. A role that holds a permission
the person does not hold in the space is shown and cannot be chosen; the text
under it names what is missing (three permissions at most, and how many more).
If the Hub's roles cannot be read, the part says so, and rules can only be
taken away.

Each button prepares a strong review that carries the whole list as it would
be, and the revision at which the page read it. If somebody changed the space
since, no review is prepared (`conflict.revision`): the page says so and shows
the access as it is now. The Hub's page lists the
visibility and each rule given, replaced or lost, each person by name, kind and
id, and asks for the password and the name of the space. The review is made on
the revision the space had when it was prepared, and refused if the space, or
the account a name stood for, changed meanwhile.

### Integrations

Every integration that is connected to the space, and every one the person may
connect, each in a row: the service, whose account the application uses,
**Connected** (by whom and when) or **Not connected**, and one button,
**Connect** or **Disconnect**. The list needs `space.settings.read`. The
command line calls the same acts `attach` and `detach`.

The buttons are for the owner of the space, in person and not by a role, who
also holds `space.deploy` there; in a galaxy's space, for who may deploy to
it. An integration with one shared account is connected by a person with
`server.integrations.manage`, as the route needs; the owner can disconnect it.
Whose account is used follows from the integration and the space: each
viewer's own, or the shared one. A run of a job has no viewer, so a job uses its
owner's account, and only the owner connects it: the row says that connecting
approves the state of the space the owner sees now. A job of a galaxy has no
such owner and can only use a shared account. A job that is already connected
for viewers stays in the list, which says that its runs get no token this way,
and can be disconnected. With no integration on the Hub, the page says who adds
one.

Each change is a strong review: the Hub's page names
the integration by name, kind and id, and for the owner's account the
parts of the space that changed since the owner last approved it. That
connection carries the state of the space the owner saw, which
the dashboard takes from the space's own answer (`owner_approval`); the Hub
refuses it with `conflict.revision` if the state moved. In `host` mode the Hub
refuses the viewers' accounts for a space with no custom domain, and the page
shows its reason. Registering an integration needs `server.integrations.manage` (Administration).

## Galaxies

**Galaxies** (`#/galaxies`), under Spaces in the frame, lists the
[galaxies](galaxies.md) the signed-in person may open, and above them the
spaces that are offered to the person: from which galaxy, by whom, until when,
and how many secrets, integrations and access rules come along. An
administrator who signed in more than 15 minutes ago sees only the galaxies
they are a member of; the screen says so and offers to sign in again.

Where the operator [turned galaxies off](galaxies.md#turning-galaxies-off) the
frame has no such link, the Roles screen leaves galaxy roles out, and an
address below `#/galaxies` says that galaxies are turned off on this Hub.

A galaxy's page (`#/galaxies/<name>`) has these parts:

| Part | Shows | Changes, each by a strong review | Permission |
| --- | --- | --- | --- |
| Spaces | the spaces of the galaxy that the person may open, how many there are and may be, and for who may offer a space the offers that nobody has answered yet | **Offer** a space to a person (`space_move`) | `galaxy.spaces.transfer`, and everything in the space |
| | | **Move a space of yours into this galaxy** (`space_move`) | `galaxy.spaces.create`, for the space's owner |
| | | **Change the limits** (`galaxy_bounds`) | `server.galaxies.manage` |
| Members | each account and group with its galaxy role, and what each role gives | **Add a member**, **Change the role**, **Remove** (`galaxy_member`) | `galaxy.members.manage` |
| Volumes | the storage that its spaces share: what each volume holds of its storage limit (its quota) and when that was measured, whether the limit is enforced, its state, which spaces use it, and what is wrong | **Make a volume** (`volume_create`), **Change the limit** and who may write (`volume_update`), **Delete** (`volume_delete`) | `galaxy.volumes.manage` |
| | | **Connect to a space**, **Disconnect** (`volume_mount`) | `galaxy.volumes.manage`, and `space.settings.edit` in the space |
| | | **Restore** a deleted volume (`volume_restore`) | `server.galaxies.manage` |
| Events | what the Hub recorded of the galaxy, its members and its spaces | nothing | `galaxy.events.read` |

Each form of a volume says before the review what happens: connecting and
disconnecting replace the running instances of the space, and a deleted
volume keeps its files until the date the page then shows. A new storage limit
may be lower than what the volume holds. The volume is then over its limit: no
other space can start to write to it, a write fails where the limit is
enforced, and as long as it is over, a still lower limit is refused. A volume that a
space uses has no **Delete**. Back from the Hub's page, a warning of the Hub
stands under the outcome, and a change that is still going on has the button
**See how it stands**: the page asks the Hub only when it is pressed. Of a
change that the Hub made in part, the page says how much was made; where the
Hub or its database stopped in the middle, it says that nobody knows, and to
look before the change is prepared again.

A button is drawn for a permission the person has in this galaxy
(`my_galaxy_permissions`), and the Hub decides again. A role that holds more
than the person does cannot be chosen, and a member who has one has no
buttons. A galaxy the person may not open reads as one that does not exist.

**Not here.** The command line makes a galaxy, changes its title and
description, deletes it, and makes a space in it (`openseat deploy --galaxy`).
An offer is withdrawn with `openseat spaces withdraw` and declined with
`openseat spaces decline`: neither has a review.

## Tokens

**Tokens** (`#/tokens`), under Spaces in the frame, lists the signed-in person's
own API tokens: the label, the scope as it was written (a role by the name it
has now), the last use and the end. **What it can do now** asks the Hub, each
time it is opened, what each entry of the scope gives at that moment: the
permissions the account still holds, and the spaces where it holds them (at most
100 by name, and how many more). The screen changes nothing: tokens are made
and revoked on the Hub's account page, which it links to, or with
`openseat tokens`. The dashboard's own token and the tokens of other people are
not listed.

## Administration

**Administration** is in the frame for a person whose server role holds the
permission of one of its parts, and shows those parts only:

| Permission | Parts |
| --- | --- |
| `server.users.read` | Users |
| `server.groups.read` | Groups |
| `server.roles.manage` | Roles |
| `server.integrations.manage` | Integrations |
| `server.status.read` | Backends, Nodes, Images, Content types, Server status |
| `server.events.read` | Event log |

The address of a part the person may not read is "Not found" (the Hub refuses
their calls all the same, with `auth.forbidden`).

**Empty lists.** A list with nothing in it says why, in its first sentence, and
below it what to do: the command that makes the thing (named in code), or who
may make it, or that the person's role does not let them. The commands are
those of the [command reference](cli.md). A person who may not make the thing
is not told to.

**The sign-in again.** The reads of accounts and groups (the users, a user, the groups,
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
is for accounts that hold a server permission other than
`server.spaces.create`, or an every-space role, and for the session that proves. An account that cannot
prove a fresh sign-in (a provider that does not set `fresh_sign_in`, an account
with no password) gets a page that says so and names the command line:
`openseat login --admin`, then `openseat admin users ...` or `openseat admin
groups ...`.

**Users.** The list (name, email, role, state, groups). The role is the
account's own; under it stands each role the account has from a group, with the
group's name. A person with `server.users.manage` has these buttons for each
account, and each makes a review: **Change the role** and **Reset password**.
Under State the account is Enabled or Disabled, as
[a state with Save](#a-state-and-save), which is a review too. **Change the role** opens a panel above the list with every
server role of the Hub, the custom ones included; the present one is marked. A
role that holds a server permission the person does not hold is shown and
cannot be chosen, and the text under it names what is missing. The panel does
not compare a role's reach or its every-space role: the Hub refuses those when
the review is prepared, and the panel shows its message. It refuses in the same
way to change an account that holds more than the person does
(`role.target_exceeds`).
**Create a user** takes a name, an optional email and a role from the same
choice, `viewer` at first. Neither is
drawn for the person's own account: its row says "Your account.
Another administrator disables, demotes or deletes it." An administrator cannot
disable, demote or delete their own account, whoever else is an administrator;
the Hub refuses it with `409` `user.self_lockout`, for a review when it is
prepared and again when it is agreed to. Resetting one's own password is not
affected.

**Groups.** The list with members and the server role each group gives them, if
any. A person with `server.groups.manage` has **Change the server role**, the
same panel with "No server role" first (the Hub refuses `admin` for a group
unless its configuration sets `auth.groups_may_hold_admin`), and changes the
members. A group is created with members, members are
taken off one by one or added by name, and a group is deleted. A group of a
sign-in provider is changed at the provider: the Hub refuses its members with
the reason when the review is prepared.

**Roles.** For a person with `server.roles.manage`, which only the role `admin`
can hold. The list (`#/admin/roles`) shows the server roles, the space roles
and the galaxy roles: name, description, and whether the role came with the Hub ("Seeded") or was made
here ("Yours"). A role's page (`#/admin/roles/space/<name>`) shows its
permissions under Read and Change, each with its description, and for a server
role its reach (the most an account may hold in a space) and its every-space
role, for a galaxy role the space role that it gives in every space of the
galaxy. Both also say who holds each role, in numbers of accounts, groups, rules,
members of galaxies and tokens, and the page names the tokens that follow the role. The Hub gives
that only within 15 minutes of a proof of who the person is; before that the
rest is shown, with **Sign in again**.

*   **Create a space role**, **Create a server role** and **Create a galaxy
    role**, under the list, take a name, a description and the permissions. Every
    space role holds `space.open`, every galaxy role `galaxy.open`, and no custom
    role can hold `server.roles.manage`: these boxes are fixed. A server role
    also takes a reach and an every-space role, which may hold read permissions
    only. A galaxy role also takes the space role that its holders have in every
    space of the galaxy, or none.
*   **Copy**, on a role's page, makes a new role of the same kind that starts
    with what this one has. A locked role has no copy: it holds every permission.
*   **Edit** sends only what differs. A seeded role keeps its name, and a locked
    one (`admin`, `owner`) has no form. If the role changed after its page was
    read, the Hub refuses the review; load the page again.
*   **Delete** is for a role that is not seeded. The role that its holders get
    instead is chosen there; without one the Hub refuses to delete a role that is
    held. The tokens that follow the role are revoked. A space role that a server
    role names, as its reach or as its every-space role, cannot be deleted, not
    even with another role in its place: the page names those server roles, to
    change or delete first. The same holds for a space role that a galaxy role
    gives: the page names those galaxy roles too. No token follows a galaxy
    role.

Each is a review of the Hub's own, which says what the role gains or loses and
whom that reaches; for a delete, what the holders gain and lose by the role that
takes its place, and whether that makes them administrators. A refusal stands
under the button.

Every change is a **strong review** of the Hub's own (see
[reviews.md](reviews.md)): it names no space, the page asks for the password
and the name of the account, group or role, and the Hub makes it as the person. A
one-time password (a new account, a reset) is shown once, on the Hub's page
after the agreement, with a back link; it is in no redirect and no row.
A fresh sign-in made through the dashboard also counts as the Hub's
five-minute proof of the same session, as an ordinary fresh password sign-in
does: the tokens page for a provider's account, and the approval of devices
below administrator, accept it for those minutes.
Changing an email and deleting an account are not on these screens: they are
made with `openseat admin users`.

## The server's parts

Beside **Users**, **Groups** and **Roles**, **Administration** has
these screens. The reads of **Backends**, **Nodes**, **Images**, **Events** and
**Status** need `server.status.read` (**Events**: `server.events.read`) and the
same fresh sign-in as the users do. **Integrations** and **Content types** (and the interpreters on it) are
plain reads of the Hub and need none; their changes are reviews all the same.

*   **Integrations.** The list says for each integration which service it is
    for and whose account it uses (each person's own, or one shared account of
    the Hub). **Add an integration** asks for the service first (GitHub, GitLab,
    or another OAuth 2 or OpenID Connect service with its discovery address),
    then for the name, which gives the redirect address to register, the client
    id and secret, and the scopes. The addresses of an OAuth 2 service, the
    names of its fields and the revocation address are under **Advanced**,
    which opens when one of them has a fault or must be filled in.
    **Edit** shows what cannot change (the service, the client id, the
    addresses) and the redirect address, and takes a display name, scopes or a new
    secret; **Delete** says what goes with it. Each makes a strong review. The
    secret is typed on the dashboard once, sealed in the review, and shown
    nowhere: not in the words, not on the Hub's page, not in a list. **Delete**
    names the spaces whose attachment, grants or Git source go with it, and
    counts those the person cannot open; if that
    set has changed when the review is agreed to, the Hub refuses
    (`review.object_changed`). The
    number of connections is not on the list, because the dashboard's token
    reads integrations as an ordinary read.
*   **Backends.** The list, and, for a person with `server.backends.manage`,
    the state of each, Open, Closed or Stopped, as
    [a state with Save](#a-state-and-save). A change is a
    strong review that says what the backend holds (spaces, instances). The
    default backend cannot be closed: the choice says so, and the Hub refuses
    it. A backend that is stopped has **Stop again**: it stops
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
and is read with `server.status.read` and a fresh sign-in only); why the Hub's machine
    for the backend stood down, if it has; and the sweep of pods without a row.
    All of it is in the answer of `GET /api/v1/admin/backends` (bounded as the
    status is: a part it did not read is named in the entry's `unknown`)
    (`kubernetes`, `api_token`, `sweep`, `established_at`), which the dashboard's
    token reads with `server.status.read` and a fresh sign-in; the namespace,
    relay address and the cluster's words are foreign text and reach the page as
    text. **Status** shows the same for each such backend. Other kinds show
    nothing more than before.
*   **Nodes.** The members of the cluster, with each node's state in words:
    for a node that drains, since when (`drained_at`), its deadline, or that
    it has none, and whether nothing is left on it; and the versions it lists
    and cannot start, with the space and number, and that a newer release wrote
    what this release cannot read (`Version.not_understood`,
    `node.version_unavailable`). For a person with `server.nodes.manage`, an
    active node has a **Drain** button, which prepares a review of the kind `node_drain` with the deadline typed under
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
    hours by default) with a search over what is loaded, and **Load more**. An
    event of a galaxy, of a volume or of a new owner is told in a sentence, and
    **Details** opens what the Hub recorded; the events of a space and of a
    galaxy do the same. A
    client address is never shown in an event's detail, and an event of a space
    that has been deleted says "A space since deleted" (`space_gone`) where the
    Hub's own events show no space. In the same way an event of an account that
    has been deleted says "An account since deleted" (`actor_gone`), and not
    "The Hub".

A space's **Status** lists, for an instance on a `kubernetes` backend, its pod:
the name, the phase, the restarts of its containers, when the cluster made it,
when the Hub saw it, and a **Node** column where the Hub gave a node. The Hub
gives the node to who holds `server.status.read`, with a token whose scope
covers it, or on the dashboard with a sign-in by proof within fifteen minutes
(as for the server's other reads); to anyone else it leaves it out,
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

**Not here.** Clearing the cache of a space's Rust builds stays with the command
line (`openseat cache clear`). Rebuilding images and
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
