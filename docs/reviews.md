# Reviews

A dashboard's token may not change a setting or a secret by itself. It
**prepares a review** of the change instead. The person reads the change in
words the Hub wrote, on a page of the Hub's own, and presses the button. The
Hub then makes the change **as the person, by their sign-in session**. This
page is for operators and for whoever writes a client of the dashboard; people
who use the dashboard need none of it. For the token, see
[dashboard-token.md](dashboard-token.md).

## What a review may hold

Every change below has words, and a strength that says how much it asks of
the person. Any other change still gets `403 auth.review_required` from the
dashboard's token, and no review can be made for it.

| Change (`kind`) | The words say | Strength |
| --- | --- | --- |
| `settings` of the first strength | "The setting *key* changes from *old* to *new*" | Confirm |
| `user_create`, `user_role`, `user_disable`, `user_enable`, `user_reset_password` | "The account *name* is created with the role *role*" (any server role, by its name; and that the Hub shows its one-time password once), "changes from *old* to *new*", "is disabled: it cannot sign in, and its sessions end", "is enabled", "is replaced by a one-time password ... its sessions end and its API tokens are revoked" | Strong |
| `group_create`, `group_members`, `group_delete` | "The group *name* is created with the members ...", "gains *x*", "loses *y*", "is deleted, with its memberships and the access rules of spaces that name it" | Strong |
| `role_create` | "The space role *name* is created." (or "The server role", "The galaxy role"), its description, "It holds *permission*: *what it lets one do*" for each, and for a server role its reach and the role it gives in every space, or that it gives none; for a galaxy role the space role it gives in every space of the galaxy, or that it gives none | Strong |
| `role_update` | "The space role *name* changes.", then only what differs: the name and the description as old and new, "It gains *permission*: ...", "It loses *permission*: ...", the reach and the every-space role as old and new. Then whom it reaches: "It reaches *a* accounts, *g* groups, *r* access rules in *s* spaces.", and "*t* tokens follow it: *label* of *account*, ...". For the space role `viewer` also how many spaces are open to all users or to everyone, which give it, the server roles that name the space role as their reach or as what they give in every space, and the galaxy roles that give it. For a galaxy role: "It reaches *m* members in *n* galaxies.", with no line on tokens, for none follows one | Strong |
| `role_delete` | "The space role *name* is deleted.", the role that takes its place and how many accounts, groups and rules move to it, then what they gain and lose by it ("They gain *permission*: ...", "They lose *permission*: ...", the reach and the every-space role as old and new, and for `admin` that they become administrators), or that nothing holds it, and "These *t* tokens are revoked: ...". For a galaxy role, how many members in how many galaxies move | Strong |
| `group_role` | "The group *name* gets the server role *role*", "changes from *old* to *new*" or "loses the server role *old*", and "Its *m* members hold it at once". For `admin`: "Every member becomes an administrator." | Strong |
| `integration_create`, `integration_update`, `integration_delete` | "The integration *name* is registered (template, kind, scopes; its client secret is sealed and never shown)", "changes: display name from *old* to *new*, scopes ..., the client secret is replaced", "is deleted, with its *n* connection(s), the attachments of spaces to it and the Git sources of spaces through it" | Strong |
| `backend_state` | "The backend *name* changes from *old* to *new*" and what it holds: whether it is the default, and that its instances and runs are stopped | Strong |
| `node_drain` | "The node *name* is drained: it leaves the balancer, its instances end as others take their place, and no new work starts there", how many other nodes are active, the deadline or that there is none, and that there is no way back | Strong |
| `secret_set` | The name of the secret, that its value is sealed and never shown, and that the instances receive it as an environment variable | Strong |
| `secret_delete` | The name of the secret | Confirm |
| `settings` of the launch command, its environment, the network, the identity a space is given, what it passes on, the connect identity | The same words | Strong |
| `self_access` | "The space's access to its own state … is switched on (it is off now)" | Strong |
| `access` | The visibility, and each rule given, replaced or lost, each principal by name, kind and id; and each rule that someone has as a member of the galaxy and that ends | Strong |
| `galaxy_member` | That the account or group becomes a member of the galaxy with a galaxy role, gets another one or is no member any more; what the role gives in the galaxy and in every space of it, or what is gained and lost; how many spaces there are, with the names of those the person may open; the rules that stop counting or count again, and the offers that end | Strong |
| `galaxy_bounds` | Each bound that changes, as old and new, with what the galaxy has now | Strong |
| `space_move` | Where the space goes, what the old and the new owner hold in it afterwards, what ends with the move and what goes along | Strong |
| `volume_create`, `volume_update` | The quota, as old and new, and how it is kept; whether several spaces may write to the volume, with what to beware of then; which spaces mount it | Strong |
| `volume_delete`, `volume_restore` | That no space mounts the volume, and for how long its files stay and it can be restored; or that it comes back, and when its files would be removed without that | Strong |
| `volume_mount` | The volume, the path and whether the space only reads, as old and new; what the space may do with the files; the other spaces that mount the volume; what to beware of (several writers, NFS, a backend that does not keep a program from writing); who may open the space, and so sees what its program shows of the files; that the instances are replaced | Strong |
| `address_add`, `address_remove`, `address_primary` | An alias or custom domain added, taken off, or made the name of the space | Strong |
| `integration_attach`, `integration_detach` | The integration by name, kind and id, and as whom it acts (viewers, the service, the owner); for the owner, what changed in the space since the last approval | Strong |
| `owner_approve` | That the owner approves the whole state, and what changed since the last approval: which part, who changed it, the version's number, the names | Strong |
| `delete_space` | That the space is deleted with its versions, secrets, data and addresses, and cannot be brought back | Strong |
| `rollback` | The version the space goes back to and the one that serves now; what it does by the kind of space (instances replaced; a job or document runs its code; a document rendered first); whether the version's own settings come back (each key that differs, old to new, and the schedule changed, given or removed) or the current ones are kept; that following a Git source stops, when it follows now | Confirm; Strong when a key that comes back is not of the first strength |
| `schedule_set` | The schedule's fields, its time zone and what becomes of missed firings, as old and new (or as given, if there was none), and that it lasts until the next deployment takes the schedule from the project file | Confirm |
| `schedule_clear` | The schedule that goes, and that the space no longer starts runs by itself | Confirm |
| `source_set` | The Git source as old and new (or as given): repository, ref, directory, the integration by name, kind and id, and whether the space follows the ref (the Hub then deploys with the account of the person who agrees) | Strong |
| `source_clear` | The source that goes, and that the space can no longer be deployed from it | Confirm |
| `source_unfollow` | That the space stops following its source, which stays for deployments by hand | Confirm |
| `mail_set` | Whom a run that succeeds and a run that fails are mailed to, each list as old and new | Confirm |
| `notify_clear` | The space and the host its notification posts to (never the address), that the Hub stops telling that host of the ends of the space's runs and deployments, and that the calls waiting are deleted | Confirm |
| `cache_clear` | That what earlier Rust builds of the space compiled is removed, for everybody, that the next build compiles everything again, that what serves goes on, that a build that is running may still go live, and that rolling back brings back what was built with the cache | Confirm |

Settings of the first strength are `capacity.*`, `retention.*`,
`session.session_idle_timeout`, `session.session_confirm_timeout`,
`session.max_sessions_per_user`, `resources.cpu`, `resources.memory`,
`resources.pids`, `job.run_timeout`, `job.concurrency` and `job.retries`.
`launch.command`, `launch.env.*`, `resources.network`, `session.identity`,
`session.pass_authorization` and `compat.connect_identity` are strong. A
job's schedule is changed with `schedule_set` and `schedule_clear`, not as a
setting (`job.schedule`, `job.timezone` and `job.missed` are refused **by
name** in a `settings` change), and a variant's settings have no words: they
are refused by name too. A variant's schedule, and the parameters a variant
has, are in the project file only: no route of the API changes them, so no
review does. A test lists every refused route of the dashboard's
token and every key of the settings, and fails for one that has neither words
and a strength nor a refusal.

### Who may prepare which change

The Hub asks the person for the permission that the change's own route needs,
when the review is prepared and again when it is agreed to. A review with
several changes needs the permission of each. A person who lacks one gets
`auth.forbidden`, which names the permission; in a space they cannot open, the
answer is that there is no such space.

| Changes | Permission |
| --- | --- |
| `settings` | `space.settings.edit` |
| `secret_set`, `secret_delete` | `space.secrets.edit` |
| `schedule_set`, `schedule_clear` | `space.schedule.edit` |
| `rollback`, `source_set`, `source_clear`, `source_unfollow`, `cache_clear` | `space.deploy` |
| `access` | `space.access.manage` |
| `address_add`, `address_remove`, `address_primary` | `space.addresses.manage` |
| `mail_set`, `notify_clear` | `space.notifications.manage` |
| `delete_space` | `space.delete` |
| `self_access`, `owner_approve` | `space.access.manage` to prepare it; the owner in person agrees |
| `integration_attach`, `integration_detach` | `space.deploy` to prepare it; the owner in person agrees where the route asks for the owner |
| `user_create`, `user_role`, `user_disable`, `user_enable`, `user_reset_password` | `server.users.manage` |
| `group_create`, `group_members`, `group_delete`, `group_role` | `server.groups.manage` |
| `role_create`, `role_update`, `role_delete` | `server.roles.manage` (the role `admin` only) |
| `integration_create`, `integration_update`, `integration_delete` | `server.integrations.manage` |
| `backend_state` | `server.backends.manage` |
| `galaxy_member` | `galaxy.members.manage` in the galaxy |
| `galaxy_bounds` | `server.galaxies.manage` |
| `space_move` | into a galaxy: `galaxy.spaces.create` in it, and the space's owner with everything in the space; to an account: `galaxy.spaces.transfer` with everything in the space; `me`: the account the space is offered to |
| `volume_create`, `volume_update`, `volume_delete` | `galaxy.volumes.manage` in the galaxy |
| `volume_restore` | `server.galaxies.manage` |
| `volume_mount` | `galaxy.volumes.manage` in the galaxy, and `space.settings.edit` in the space |
| `node_drain` | `server.nodes.manage` |

The changes that need a server permission also need a sign-in by proof within
the last 15 minutes (`auth.fresh_signin_required`). An account that
holds more by its server roles than its own access is asked for one for every
change of a galaxy, except accepting an offer; any other account for none. What a person may give to
others is asked too: a role, an account, a group or an access rule that holds
more than the person is refused when the review is prepared (`role.not_held`,
`role.target_exceeds`), not after the password.

A review has the strength of its strongest change. The answer to the
dashboard says it (`strength`: `confirm` or `strong`). There is no setting
of "allowed origins" in the Hub, so no review has words for one yet.

Adding or replacing a secret is strong because a secret reaches the instance
as an environment variable, as `launch.env` does (DB-30 (1)); removing one
stays at Confirm.

For the owner's approval (`owner_approve`, and an attachment as the owner's)
the Hub works out when the review is prepared what the approval would cover
and refuses a `state` that is not the space's current one. The page shows the
parts that changed since the last approval, with who changed them, the
version's number and the names (never values). At the agreement the Hub
refuses the review (`review.object_changed`) if the state is no longer the
one noted. An access rule's user or group and an integration are noted by id
when the review is prepared and shown by name, kind and id; at the agreement
a name that now stands for another id refuses the review.

A secret's name is checked, and a name with odd characters is shown with them
made visible. The value of a secret is sealed in the review's row with the
Hub's key, and the row's changes are emptied once the review ends.

### What a review of one kind may be made with

- A Git source is set, cleared or no longer followed once in a review, and
  the mail settings of a space are set once. Neither is stored in the space's
  settings, so they may be made beside any other change. The Hub checks when
  the review is prepared what the route checks: for a source, the
  integration (a GitHub or GitLab one of kind `user`), the parts of the
  source, the person's working connection, and that following is allowed
  (`source.*`, `integration.*`); for mail, a Hub that sends mail, a script or
  document with a type, and valid lists (`mail.*`). It refuses a change that
  is none (the source or the lists the space has, a clear or an unfollow with
  nothing to end). At the agreement it refuses the review
  (`review.object_changed`) if the source or the mail lists are no longer
  what the words gave as old, or if the integration's name stands for another
  one. A source is set by the person's own sign-in, which a strong review's
  proof stands for, as for the command line. A strong `source_set` with
  `follow` records that person's sign-in in person, as the route does, so that
  following does not stop at once with `owner_inactive`; the session and the
  token are not made "recently signed in" (DB-5). A review that holds an
  integration attached as the owner's beside a source that is followed, or is
  followed now, is refused when it is prepared: the attachment is made first. Mail is the owner's to set, a source a
  collaborator's. A variant's own mail settings have no words and are
  changed with the client.

- A schedule is set or cleared once in a review. It is stored in the space's
  settings, so it is made on the revision the review noted, and a review that
  holds one holds no settings, access, address, integration, approval or
  deletion: at most secrets with it. The Hub refuses at once, when the review
  is prepared, what the route would refuse: a space that is a service
  (`schedule.not_job`), a schedule that is not valid or fires too often
  (`schedule.invalid`, `schedule.too_frequent`), a clear when there is none
  (`schedule.not_set`), and a schedule the space already has as it is
  (`request.invalid`, nothing to change). A clear of a stored schedule that no
  longer parses is not refused: the route clears it, and the words show the
  text as stored. Pausing and
  resuming are not reviewed: the dashboard's token does them itself.
- A rollback (`rollback`, the version's number and `keep_settings`) is the
  only change of its review: the deployer makes it, and it moves the settings,
  the schedule and the source. The Hub refuses at once, when the review is
  prepared, what the route would refuse: a number the space does not keep
  (`request.not_found`), a version of another backend (`backend.mismatch`), one
  a newer release wrote and this one cannot read, a backend that does not admit
  the person (`backend.not_allowed`), and the version that serves already
  (`request.invalid`, nothing to change). At the agreement it refuses the
  review (`review.object_changed`) if the number stands for another version or
  another version serves than when the words were written, or if another
  change of the space is not over; the deployer checks both again, under the
  space's gate, as it begins the rollback (by the version's id). A rollback
  that brings the version's settings back is also refused
  (`review.object_changed`) when the space changed since the words were written
  (its revision), since the words show the difference from the settings it had;
  one that keeps the settings is not stopped by a change of them. The words
  name the approval-relevant settings that come back and say whether the
  owner's own rollback approves the state it makes (S2B-13). A rollback
  whose settings come back (`keep_settings` false) is the first strength only
  when every key that differs is (as in a settings review); one that restores a
  strong key, or one the Hub has no review for, takes the password, like a
  change of that key. The rollback is begun, not made, when the review ends: its
  end is a change of the space.
- A space's notification is cleared once in a review (`notify_clear`), beside
  any other change, since it is stored apart from the settings. It is the owner's to clear, as the route is: a
  collaborator or a viewer is refused when they prepare it. The Hub refuses at
  once a space with none (`notify.not_set`); at the agreement it refuses the
  review (`review.object_changed`) if the notification is gone or changed (its
  host, its revision or the time it was set: a notification set again after a
  clear starts again at revision 1) since the words were written, and the
  store compares them again in the transaction that deletes it. It works on a Hub with
  notifications off, as the route does.
- **An administrator who agrees to a review after fifteen minutes.** An
  administrator reaches a space that is not theirs only within fifteen minutes
  of a sign-in by proof (the dashboard's rule). The time may run out between
  preparing a review and agreeing to it, and the Hub makes the changes as the
  person by their session, so it asks again at the agreement: unless the
  administrator gives a fresh proof (the password, or the provider asked
  again, which a strong review asks for anyway), the review is judged by their
  plain account, as if they were no administrator: that account must hold, in
  the space, the permission of every change of the review (the table above).
  Otherwise the review makes nothing and says `auth.fresh_signin_required`
  (403).
- The deletion of a space is the only change of its review.
- `end_bound` in an `access` change names whose rule as a member of the galaxy
  ends (`[{"principal_kind", "principal"}]`), as in the route. A name that has
  no such rule, that is given twice or that has a rule in the same change is
  refused (`request.invalid`). Each is noted by id, as the names of the rules
  are. Such a rule that is not named stays.
- `revision` in an `access` change is the revision that `GET
  /spaces/{name}/access` answered with. If the space has another one now, the
  review is not prepared (`conflict.revision`, 409). Without it, nothing is
  compared.
- The access of a space, and its settings (with `self_access`), are two
  reviews: each is made on the revision the review noted.
- An address, an integration and the owner's approval are named once each.
  Changes are made in this order: settings, access, addresses, integrations,
  the owner's approval, secrets, deletion.
- A strong review refuses at once, when it is prepared, an account that
  cannot prove who it is again (below), with the command that makes the
  change.

### Reviews of integrations and backends

The kinds `integration_create`, `integration_update`, `integration_delete` and
`backend_state` (dashboard piece D4b) are of the same sort as those for
accounts and groups: the only change of their review, no space, a person with
the permission of the change and a fresh sign-in, strong, with the typed name
of the integration or backend. The Hub refuses at preparation what the route refuses
(`integrations::checked_new` and `check_update`, and the backend check
`check_backend_state`, are the route's own), and what changes nothing (the
same display name, the same scopes, the state the backend has). The client
secret of a create or an update is sealed under the review's id and emptied
when the review ends; the words never include it. At the agreement the Hub
refuses `review.object_changed` for an integration that was deleted, made
again or changed (another id or revision) and for a backend whose revision or
state is no longer the one noted. A stop that half-fails after the state is
written is reported as a failed review that says the state was written and the
stop is incomplete; a stop of a backend that is stopped already may be reviewed
again (as the route allows), and the caches of its spaces are forgotten also
when a step failed. The backend's revision and state are checked under its own
lock. A delete of an integration names the spaces that have it attached or a
Git source through it, and is refused when that set has changed. It names only
the spaces that the person can open, and says how many others there are.

### Reviews of accounts, groups and roles

The kinds above for users, groups and roles (dashboard piece D4a) are the only
change of their review, and the review **names no space**: `POST /reviews`
carries no `space`, and the review reads back with `object` (`{kind, name}`)
in place of `space`, also after it ended (one that ended in an older release
may have neither); `kind` is `user`, `group` or `role`. They are prepared by
a person who holds the permission of the change and whose session signed in
afresh within 15 minutes (else `auth.fresh_signin_required`, as for the reads
of an administrator); a person without the permission gets `auth.forbidden`.
The Hub refuses when the review is prepared what the route
refuses: a name that is not valid or is taken (`conflict.name_taken`), a
group named by a provider's `group_map`, a member who is no user, the
demotion or disabling of the last administrator who can sign in, the disabling
or demotion of the person's own account (`409` `user.self_lockout`, also when it
is agreed to), a group of a
provider (its members are the provider's), and what changes nothing (a role
the user has, enabling an enabled user, adding a member who is one, taking
off one who is not). It also refuses a review that adds and removes one user.
Every one is strong: the page asks for the password (or the provider again)
and the **name of the account, group or role**, typed. The review's row keeps the
object's name in `space_name`, the nil id in `space_id`, and the revision of
the object in `space_revision`; the changes hold the object's id and
revision, and each member of a group with its id. The words give each
account and group with its id, and show free text (an email address) with
control and direction characters made visible; an account made again under
a name has another id, so it refuses the review. At the agreement the Hub refuses (`review.object_changed`) a user
or group that is not the one noted (another id, another revision, a name
taken since, members changed since) and makes nothing. The change is made by
the same calls as the route (`openseat-auth`'s `create_user`, `update_user`,
`reset_password`, `create_group`, `update_group`, `delete_group`,
`set_group_role`, `create_role`, `update_role`, `delete_role`), as the person.
A new account's or a reset's one-time password is made when the review is agreed to and shown **once**, on the Hub's page (`Cache-Control:
no-store`), with the link back to the dashboard; it is not stored, not in the
redirect, not in the review's outcome and not in the log. When a
`user_disable` leaves galaxies without an owner, the page says so in place of
the redirect: it names those the person may open and counts the others. Changing an email
and deleting an account have no words: they remain with the command line.

**Roles.** The change in the review is the body of the role's own route:

- `{"kind": "role_create", "role": {"kind", "name", "description",
  "permissions", "reach", "every_space", "space_role"}}`. The kind is `server`,
  `space` or `galaxy`; `reach` and `every_space` are for a server role and
  `space_role` is for a galaxy role.
- `{"kind": "role_update", "role_kind": "space", "name": ..., "revision": ...,
  "update": {...}}`. A field that is absent from `update` is kept, and
  `"every_space": null` or `"space_role": null` clears it. `revision` is the one the person saw: with
  an old one the preparation answers `conflict.revision`. An update that
  changes nothing is refused (`request.invalid`).
- `{"kind": "role_delete", "role_kind": "space", "name": ...,
  "replace_with": ...}`. A role that something holds is refused without
  `replace_with` (`role.in_use`). A space role that a server role names as its
  reach or as what it gives in every space, or that a galaxy role gives, is
  refused with `replace_with` too: change or delete the roles that name it
  first.
- `{"kind": "group_role", "name": ..., "role": ...}`. `null`, or no `role`,
  takes the role away. A group of a sign-in provider may get a role too.

What the route refuses is refused when the review is prepared, with the same
code. The name typed for a change of a role is the name the role has when the
review is prepared, also where the change renames it; for `group_role` it is
the name of the group. A role is noted by its key, as an account is by its id.
At the agreement the Hub refuses the review (`review.object_changed`) and makes
nothing when a role is another one than was noted (it was changed, or deleted
and made again under its name), when the name of a new role is taken, and, for a
delete, when the accounts, groups, rules and members of galaxies that hold the
role, the roles that name it or the tokens that follow it are no longer the ones the page
counted. The same holds for the role that `user_create`, `user_role` and
`group_role` give, for the role that takes the place of a deleted one, and for
the space roles that a server or galaxy role names: each is noted by its key and its
revision. A `group_role` is refused too when the members of the group are other
people than when it was prepared. The page
lists at most 100 tokens and says how many more there are.

### Reviews of galaxies

**A member and the bounds.** `galaxy_member` and `galaxy_bounds` are the only
change of their review and name no space; the review reads back with `object`,
whose `kind` is `galaxy`, and the name to type is the galaxy's.

- `{"kind": "galaxy_member", "galaxy": ..., "principal_kind": "user",
  "principal": ..., "role": ...}`. `principal_kind` is `user` or `group`.
  `null`, or no `role`, takes the member out.
- `{"kind": "galaxy_bounds", "galaxy": ..., "bounds": {"max_spaces": ...,
  "max_volumes": ..., "volume_quota": ...}}`, the body of the route: a bound
  that is absent is kept.

The Hub refuses when the review is prepared what the route refuses, with the
same code: a role that holds more than the person (`role.not_held`), the last
owner (`galaxy.last_owner`), a galaxy the person may not open
(`galaxy.not_found`); and what changes nothing (`request.invalid`). The page
names the spaces of the galaxy that the person may open and counts the others.
At the agreement the Hub refuses the review (`review.object_changed`) and makes
nothing when the galaxy, the account, the group or a role is another one than
was noted, when the member has changed, left or come back, when the members of
the group are other people, and, for the bounds, when the galaxy has changed.
The spaces that the page names are those of the time the review was prepared:
one that is made afterwards does not refuse it, and the page says that the role
reaches it too. The rules that count for the member only while it is one are
named with the role they give, and noted: a rule more or less, or another role,
refuses the review.

The page says how many accounts are in a group, to who may not read the list of
groups too: the words must say whom a change reaches.

**A space gets another owner.** `space_move` is the only change of its review.
The review names the space, and the name to type is the space's:

- `{"space": ..., "changes": [{"kind": "space_move", "to": {"galaxy": ...}}]}`
  moves the space of an account into the galaxy. The page lists each galaxy
  role with what it gives in the space and who holds it: how many accounts, and
  each group by name with how many accounts are in it now.
- `{"to": {"account": ...}}` offers a space of a galaxy to the account. Nothing
  moves until the account accepts.
- `{"to": "me"}` accepts the offer made to the person. They may not open the
  space yet, so the page says what `GET /offers` says: how many secrets,
  attached integrations and access rules come with it, none of their names, and
  neither the kind nor the id of the space.

Each is asked by the check of its route and refused as the route refuses, when
it is prepared, also for a name of a Connect item that the new owner has
already. At the agreement the Hub refuses the review
(`review.object_changed`) when the space changed or belongs to another owner,
when the members of the galaxy it moves into, who is in a group among them or
one of their roles changed, when the account's name
stands for another one, when the space was offered to someone meanwhile, and,
for the person who accepts, when the offer is another one or something else
comes with the space. An offer is withdrawn or declined with the command line.

**Volumes.** Each is the only change of its review. The first four name no
space; the review reads back with `object`, whose `kind` is `volume`, and the
name to type is the volume's:

- `{"kind": "volume_create", "galaxy": ..., "volume": {"name": ..., "kind":
  ..., "backend": ..., "quota": ..., "shared_writers": ...}}`, the body of the
  route. To make the storage can take minutes: the review is `running` until
  then, and is made once however often the person presses the button.
- `{"kind": "volume_update", "galaxy": ..., "volume": ..., "update": {"quota":
  ..., "shared_writers": ...}}`: what is absent is kept.
- `{"kind": "volume_delete", "galaxy": ..., "volume": ...}` and
  `{"kind": "volume_restore", ...}` with the same fields.

A mount is a review of the space, whose name is typed:

- `{"space": ..., "changes": [{"kind": "volume_mount", "galaxy": ...,
  "volume": ..., "mount": {"path": ..., "read_only": ...}}]}`. `null`, or no
  `mount`, ends the mount. Where instances run the review ends `begun`, with
  the change that replaces them in `change_ids`.

What the route refuses is refused when the review is prepared, with the same
code, but for the room on the disk and for what is under way in the space,
which are looked at with the write. At the agreement the Hub refuses the
review (`review.object_changed`) when the volume is another one, or was changed
or deleted, when another space mounts it or mounts it in another way, when the
space of a mount changed, and when a volume to be restored was deleted again
since. When a volume's quota is stored and the change of its writers is then
refused, the review is `failed` with one of two changes made. A review of
`access` that opens a space to more people says which volumes the space
mounts. What the Hub warns of only afterwards, such as a quota that is not in
force yet, stands in the `note` of a review that is `done`.

## The steps

1. The dashboard calls `POST /api/v1/reviews` with its token:
   `{"space": ..., "changes": [...], "return_to": "/..."}`, one to twenty
   changes, made in this order. The Hub answers `{"id": ..., "page": ...}`.
   `return_to` is a path on the dashboard (200 bytes at most); the Hub
   sends the person there when it is done.
2. The dashboard sends the browser to the `page`, `/auth/review/<id>` on the
   Hub's host. The page says what changes, in the Hub's words, and who the
   person is. It is a page of the Hub: the person is signed in by the
   session cookie, and the dashboard has no say in what is written.
3. The person presses the button. (A strong review asks for more first,
   see "The strong kind".) The Hub checks the session, that the review
   is the session's own and still waiting, and that the secrets it touches
   are as it noted them. It then makes the settings as **one** update on the
   revision the review noted, and then each secret, through the handler of
   the ordinary route, as the person.
   A browser that goes away stops neither the changes nor the record of how
   they ended.
4. The Hub redirects to the dashboard (`303`). The dashboard reads
   `GET /api/v1/reviews/{id}` with its token: `state` is `waiting`, `running`
   (used and not finished), `done`, `begun`, `failed` or `expired`, with the
   error and, for a failed review, `changes_made` of `changes_total` (what is
   known to be made, and absent when nobody knows; counted
   in the lines the page showed). `done` means the Hub holds every change.
   `begun` means the deployer took a change that it makes as it replaces the
   instances (a secret, or a setting that restarts): nothing was refused, it
   can still fail, and the space's page shows how it ends. `change_ids` are the
   changes to follow with `GET /changes/{id}`. A change that was
   only begun is not counted as made. With the error `deploy.interrupted` or
   `storage.database_unavailable`, and for a review that stays `running`, the
   Hub or its database stopped in the middle: nobody knows whether the change
   was made, so look before you prepare it again.

## The strong kind

A review of the first strength is agreed to with one button. A strong review
asks two things on its page, and the Hub checks both **before** the review is
used, so a mistake burns nothing:

1. **Who you are, for this review.** The password typed again on the page
   (for an account on a host with PAM, the password of the host account); or,
   for an account that signs in at a provider whose entry sets
   `fresh_sign_in`, a sign-in at that provider again, started from the page
   (`POST /auth/review/<id>/prove`), which the Hub records for **this review,
   this session and this person** for five minutes. A proof for one review is
   of no use for another. An account that can do neither is told when the
   review is prepared (`auth.recent_signin_required`), with the command of
   the CLI that makes the change: `openseat login`, then `openseat access`,
   `addresses` or `integrations`. So is an account that proves itself with a
   host password where that password cannot be checked on the connection of
   the request (plain HTTP) or whose host provider does not work.
2. **The name of the space, typed.** The page's one button is not enough for
   a strong change: the person types the space's name in a field, and the
   Hub compares it with the review's own, as typed (no spaces are trimmed). This is the deliberate act of
   DB-26 (9) for the strong kind. A review of the first strength keeps its one
   button at a fixed place, and the risk that a double click moves the window
   under the pointer stays recorded for it.

Neither proof makes the session or a token "recently signed in" (DB-5): the
handlers that ask for a sign-in in person are called with a copy of the
person that stands for the proof, for that one review, and nothing is
written. The Hub's code makes a strong review only with a value that
checking the proof alone gives.

## The rules

- **One use.** A review is used once; a second press gets `review.used`
  (409).
- **A short life.** A review waits five minutes (`review.expired`, 410). It
  is kept an hour after that, to be read, and then removed.
- **The session's own.** A review belongs to the session of the token that
  prepared it. Another session cannot read or use it; a session that ends
  takes its reviews with it.
- **At most five waiting** for a session (`review.too_many`, 429).
- **What is stored is what is shown.** Only the settings that change are
  stored, with their new values. A key at its current value is not stored,
  and not shown, so it cannot overwrite another person's change. Two changes
  of one setting, or of one secret, in a review are refused when it is
  prepared (400).
- **Keys, not the whole settings (DB-28 (1)).** A change of settings goes to
  the deployer as the keys that change and their new values. Where they are
  stored, at once or after the instances were replaced (minutes), they are
  laid on the settings **as they then stand**, so a key that another person
  set meanwhile stays. This holds for the same change made through the API
  (`PATCH /spaces/{name}`).
- **What a change made (DB-31 (1)).** The owner's approval of a change of
  settings is recorded only when the stored settings are what the change made:
  the settings of the revision it was prepared on with its own keys. A key
  another person stored after the agreement, before the change started or
  while the instances were replaced, is not covered: no approval is recorded
  and the change (`note` of `GET /changes/{id}`, kept with its row, so it
  survives a restart and is read from another member) or, where the settings
  are stored at once, the answer (`note` of the space) says so.
- **A rollback that keeps the settings (DB-31 (2))** does not write back the
  settings read before the rollout: the space is read again where it is
  stored, under the revision check, and the instances follow what is stored.
- **A name and its id (DB-31 (5)).** A name of an access rule or an
  integration that the review noted by id is resolved once, and that id is
  the one compared and the one written.
- **A secret as noted (DB-28 (2)).** What the review noted of a secret, that
  it was there or was not, is checked again in the transaction that stores it,
  so a secret made between the check and the write stops the change
  (`conflict.revision` on the change).
- **One timer per review (DB-28 (3)).** A review that ran out is emptied at its
  end, and only the reviews that have run out; one that waits keeps its
  changes. A review whose changes were emptied cannot be confirmed: the page
  says it ran out. A review that was used and never ended (the Hub stopped)
  is emptied when a Hub starts.
- **The revision.** The review notes the space's revision, and all its
  settings are one update on it: if the space has changed since, the Hub
  makes none of the settings (`review.object_changed`, 409): prepare the
  change again. It notes the secret names the space had too; a difference in
  the names it touches refuses the review before any change. Then the
  secrets follow in order; if one fails, the ones before it stay made, the
  review is `failed`, and the page and `changes_made` say what was made.
- **Sealed values.** A secret's sealed value is emptied when the review
  ends, and when it runs out unused, not at a later sweep.
- **Dashboard off.** With `dashboard.enabled` off no review is shown,
  confirmed or read.
- **As the person.** What the person may not do, the review does not do
  either; a person with no role in the space cannot prepare a review.
- **Not a sign-in.** A review reads the session and never writes it: it does
  not make the session, or any token, "recently signed in" (DB-5). A change
  that needs a fresh sign-in still needs one.
- **Only the dashboard's token** prepares a review.
- **A strong review needs the space as it was shown**: if the space's
  revision is not the one the review noted when it is made, nothing is made
  (`review.object_changed`), and the access and the settings are one update
  on that revision.
- The review's pages carry no script and no cross-origin permission, and
  are not cached.

## What the Hub records

The events are those of the ordinary changes, made by the person. A review
adds one event of its own for a strong review, `review.proved`, whether the
proof was a password, a host password or a sign-in at a provider; no event
holds a secret's value or a password.
