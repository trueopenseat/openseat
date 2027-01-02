# Security review record

The specification asks that, before a release, the helper and the proxy's
request handling have been read by someone other than their author, and that
the reading is recorded. This is that record.

**Both readings below were made by an automated reviewer, not by a person.**
The reviewer did not write the code it read and worked from the code and a
running system, not from the authors' notes. That is less than a person's
reading. A reading by a person who knows systemd sandboxing and HTTP proxies
is still advised before a release, and nobody has done one.

**Not read by either reading:** the Hub socket of stage 2b, milestone 3
(the socket server, its peer check and limits, the helper's sharing and
binding of each unit's socket directory, the token checks and the consent
pages; see [hub-socket.md](./hub-socket.md)). It was written after them and
is covered only by its own tests.

**Not read by either reading:** sign-in with host accounts (stage 3c,
piece 3c.2): the root program `openseat-pam`, a second program that runs
as root besides the helper, and the Hub's side of it. Host passwords pass
through the Hub's memory: read from the form or the JSON body, passed to
the program over its socket, and wiped from the Hub's own copy when the
request ends; the buffers the request arrived in are not wiped. A reading
of both by a person is advised before a release.

**Not read by either reading:** the refusals of the testing backend
(stage 4, piece 4.2-A). The `process` backend, the testing backend, runs
content as the Hub's own user with no sandbox; nothing like bubblewrap
confines it. Its safety rests on where it is allowed to start, not on a
confinement. A Hub with it refuses to start with user id 0 (real,
effective, saved or file-system) or with any capability in its
inheritable, permitted, effective or ambient set, as `/proc/self/status`
gives them (refused when that cannot be read), and where
`/run/openseat-helper`, the helper's socket, `/run/openseat-pam`,
`openseat-pam`'s socket or a configured `pam` provider's socket is present,
since both root programs trust the Hub's user. It also refuses any `pam`
sign-in provider, with or without `safeguards.allow_unprotected` (stage
4, piece 4.2-C). Presence is anything but
"not found" from `symlink_metadata`, so a link to nothing and a path that
cannot be examined count. The refusal is made in `startup::build`, which
every way of building a Hub passes, and `openseat-hub check` reports it.
The helper refuses to serve with a configuration that has a `process`
backend, whatever socket it is given. These checks are made at start only:
the helper or `openseat-pam` set up afterwards (which needs root) is found
at the Hub's next start. A reader should look at whether any path to root
or to the two programs remains for content of a running testing Hub. The
Hub's tests run as an unprivileged user, so that the in-process tests pass
through the same refusal.

**Not read by either reading:** the safeguards of an unprotected backend
(stage 4, piece 4.1-D, C50 and C67). While a backend of the Hub is
unprotected (its declarations or its probe establish `distinct_identity`
missing or partial, or `fs_isolation` missing) and `[safeguards]
allow_unprotected` is not set, the Hub stores no space secret, no
integration or client secret and no connection, and releases no external
token at a Hub socket; deleting stays allowed. The check is
`App::refuse_unprotected` in `src/safeguards.rs`, decided from each
backend's declarations at the moment of the request, so a probe that
finds a protection missing on a running Hub counts at once. It is called
by `PUT /spaces/{name}/secrets/{secret}` and by the batch `PUT
/spaces/{name}/secrets` (when it sets anything) before anything is
sealed; by `POST /integrations` and by `PATCH /integrations/{name}` with
a client secret, before the secret is sealed; by the account page's
`connect`, `callback` (before the code is exchanged) and `confirm`
(before `put_connection`; the waiting tokens are discarded and revoked);
and at the Hub socket by every token request, right after the space is
read and before the integration is looked up, again for a service's token
just before it is fetched, and again in `hand_out` just before a user's
token leaves the Hub. The places were found by searching every writer of
the tables `secrets`, `integrations` and `connections` (`set_secret`,
`change_secrets`, `insert_integration`, `update_integration`,
`put_connection`, `seal_client_secret`) and every place a token is read
for release (`access_token`, `service_token`, `TokenAnswer`).
`rotate_keys` only reseals what is stored, `replace_connection_tokens`
renews an existing connection, and the Hub's own Git fetches use a token
without releasing it to content; these are left alone. The rule is the
Hub's, not the space's, since content on the unprotected backend can
reach any unit's Hub socket. A space recorded on a backend that the
configuration does not name is refused as if on an unprotected backend. A
`process` Hub also refuses to start while the store holds any of them or
the configuration names a credential file. A reader should look for a
writer or a release that the search missed, and at whether a pending
protection (C51, which never makes a backend unprotected) leaves a window
on a host whose probe cannot run.

The review of this piece found such windows, now closed: a failed probe
turned a decided `Missing` back into `Pending`, also across a restart;
an undecided `distinct_identity` was not probed again when `require`
left it out; and a first deployment's `[access] visibility = "public"`
made a space public past the check. What a probe decided is now kept
until a probe decides it again, and each backend starts from its last
recorded check; the probe is repeated while either protection the
safeguards are decided by is undecided; and the deployer asks the Hub
before a first deployment makes its space public. Left as it is, and
said instead: secrets stored before a backend was found unprotected are
still given to instances. The log, the event, `check` and `admin status`
count them and name their spaces, so that the operator replaces them.
A `process` Hub whose configuration file its own user can change lets
content set `allow_unprotected`; `check` warns of it.

The safeguards leave out one kind of sealed value on purpose: those the Hub
makes for a space itself (`space_generated_values`, such as the
`SECRET_KEY_BASE` of a Phoenix application).
They neither stop the start (`Stored::of` and `safeguard_facts`) nor hold a
space back from a move (`unprotected_refusal` in `moving.rs`), and no warning
counts them. They are not entrusted to the Hub by anyone and open nothing
outside their application, and a `process` Hub that counted them would not
start again after it had made one. What is accepted with this: content on an
unprotected backend can read such a value and forge sessions of that
application. A reader should look at whether a value the Hub makes ever opens
more than that.

**Not read by either reading:** connecting to an instance without
following links (stage 4, piece 4.3-A, C74). Found while designing the
`podman` backend, from the code, not from an exploit. Every kind reaches
an instance through the socket `s` in its runtime directory, and the Hub
connected to it by path. On `systemd` that directory is the Hub's user's
and the instance's group, mode 1770; the instance binds `s` itself, so it
may unlink it and leave a symbolic link in its place. The components
above it (the run directory, `i`, the entry for the instance) are the
Hub's or root's and not writable by the instance. So an instance could
redirect the last component only, but that was enough: the Hub followed
the link and carried users' requests and its readiness checks to any
socket its user may connect to (another space's instance, the Hub's own
sockets, a socket of the host that trusts the Hub's user). On `process`
content is the Hub's user and isolated from nothing anyway.
An independent review confirmed the fix and established the reach of
the old hole. It affected every build with the `systemd` backend since
stage 1. No version was released with it: there is no tag and no
release. Any publisher who could deploy to a space could make the Hub
send requests meant for their own application, with the signed-in
visitor's identity headers, to another space's application, and get the
answers. So they could read and act there as themselves, and, by
switching the link per request from their own pages, as each user who
visits their application. They could also drive any HTTP service on a
Unix socket the Hub's user can reach. The helper, `openseat-pam` and the
units' Hub sockets refuse such requests. Nothing of the Hub's own could
be read. An operator should upgrade. If untrusted publishers deployed
before the change, they should treat what other spaces' applications
show or allow their users as possibly read or done by those publishers,
and replace any secret such an application shows its users. After the
review: the space's user (the data directory's owner) is refused when it
is root, the Hub's user, or has a group other than its own. A link at
`s` is no longer reported running. A missing `/proc` gives its own
error. Now
(`openseat-exec`, `connect.rs`): the runtime directory is opened with
`O_PATH | O_DIRECTORY | O_NOFOLLOW`, `s` relative to it with
`O_PATH | O_NOFOLLOW`; the descriptor must be a socket owned by the uid
the kind gives (the owner of the space's data directory on `systemd`,
the Hub's own on `process`); the connection is made to
`/proc/self/fd/<n>` of that descriptor, so the inode checked is the one
connected to; and the listener's `SO_PEERCRED` uid must be the same.
What remains trusted: the path down to the runtime directory, as the
operator configured it. A reader should look at whether any other path
from the Hub to content is resolved by name in a directory content can
write.

## Reading 1: the running code (2026-12-01)

Read and exercised: the API, sign-in, the proxy, bundles and the CLI.

No critical or high finding. Six medium or low findings. All six are fixed,
each with a regression test:

*   Sign-in throttling could be passed by sending requests in parallel,
    and password hashing was not bounded.
*   The API accepted the browser's session cookie.
*   Tokens stayed valid after a password reset or change.
*   Identity headers spelled with an underscore were not treated like the
    hyphenated ones.
*   A followed log stream outlived the revocation of what had authorised
    it.
*   The Hub's host was allowed under the content domain.

This reading did not exercise the proxy against a deployed application, the
environment build path, or the key handling in depth.

## Reading 2: the helper and the proxy's request handling (2026-12-01 and 2026-12-02)

Read: the root helper, its protocol and its client in the Hub, the network
mechanism of a unit, the build proxy and the relay, and the proxy's request
handling. Hostile requests were sent to a running helper under systemd 255.

No critical or high finding. One low-to-medium finding, now fixed.

### The finding: a directory could be swapped between the check and the mount

systemd mounts a unit's directories by name. The helper checked each
directory through a descriptor it had opened without following a link, but
systemd resolved the name a second time when it made the mounts, and
followed a link there. The Hub's own user owns directories above the
checked ones (`bundles/<space>`, `builds`, `envs`, the runtime directory).
A Hub that was taken over could swap a checked directory for a link after
the check, and the unit then saw another directory of the host. The unit
still ran as the unprivileged user of its space, so file permissions still
applied; that is why the finding is not high.

The fix. Naming the helper's open descriptor to systemd
(`/proc/<helper pid>/fd/<n>`) was tried first and does not close it:
systemd 255 accepts such a source, but reads the link's text and mounts by
that name again. A trace shows `readlinkat` and then `mount` with the text;
a directory removed after it was opened cannot be mounted at all; and a
descriptor held by a process with the hardening of the helper's unit names a
path that systemd, in the host's mount namespace, does not find.

So the mount is checked after it was made, where nobody can change it any
more: inside the unit.

*   The first program of every instance, build command and probe unit is
    the helper's own. The helper passes it the device and inode numbers of
    each directory it checked, as arguments that only the helper sets.
*   Before it does anything else, that program compares the numbers with
    what is mounted in the unit. Where they differ, nothing runs: not the
    application and not a build command. The unit's log says why.
*   The helper keeps the checked directories open from its check until
    systemd has made the mounts: for an instance and a probe until the
    first program runs, for a build until its unit is stopped or its
    directories are handed over or removed. So a checked directory cannot
    be removed and its numbers given to another one in between.

This covers every directory of instance, build and probe units that lies
beneath a directory a user other than root can write to: the bundle, the
environment, the space's data directory, the runtime directory, the build's
directory, the directory of the build proxy's socket, and the probe's
directories. Network units mount no directory. Paths from the operator's
configuration (interpreters, uv, a certificate file) are not checked this
way; their parents are root's.

The two alternatives were larger. A staging directory into which the helper
mounts the checked directories itself needs the right to mount, and mounts
that systemd can see, which the helper's unit hardening forbids. Making
every parent directory root's changes the layout the Hub writes to.

Evidence: a host test swaps the directories for links to a victim's
directory in a loop, as the Hub's user, while the helper starts units
(`crates/openseat-helper/tests/host_systemd.rs`). Without the check, on the
machine where it was written, 40 instance starts printed a victim's file 39
to 44 times and 25 builds 66 times. With the check: never, and the units
whose mounts were wrong ran nothing.

One limit is left: when the helper is restarted while a build runs, the
build's directories are no longer held open, and the later commands of that
build are checked by the numbers alone.

### Examined and found sound

The helper:

*   Request framing: the length is checked before memory is allocated, and
    reading has a deadline.
*   Callers: restricted by the ownership of the socket and by the peer's
    credentials.
*   Operations: validated against the layout and the configuration.
*   Unit users: derived only from the ownership of directories the helper
    created, inside the configured range. Account records are written only
    for such users.
*   Trees: handled without following links; set-id files, extra hard
    links, devices and mount points are refused.
*   Unit properties: values are passed typed over D-Bus, so text cannot
    add a property.

The sandboxes:

*   Build: no network but the relay to the build proxy.
*   Build proxy: an exact list of allowed hosts, port 443 only, a bounded
    request head.
*   Instance: no capabilities, no new privileges, a system-call filter, an
    empty root, private temporary directories, and a network namespace for
    each unit. `pasta` is started with fixed arguments and maps no inbound
    port.

The proxy's request handling:

*   The framing guard.
*   Rewriting of headers and cookies in both directions.
*   The origin rules.
*   Resolution of host and prefix.
*   The state of content sessions and the attributes of their cookie.
*   Release of a slot on every path.

### Not reached

*   The internals of the probe.
*   Live attempts across spaces, and from `pasta` to the host, beyond what
    the automated probe and the host tests do.
*   The frame handling of the WebSocket pump.
*   The pages.
*   Resource limits on that machine, which has no memory, pids or cpu
    controller for units. CI shows them separately.

## Known gap: descriptors the Hub inherits (2026-12-05)

The Hub opens every descriptor close-on-exec, so a child it starts (a
check of a content type, and on the testing backend content and build
steps) gets none of the Hub's own. A descriptor the Hub was itself given
without close-on-exec by whatever started it passes on to those children:
the Hub does not mark them, because setting close-on-exec on a
descriptor known only by its number needs `unsafe`, which the workspace
forbids. Under systemd the Hub is given nothing but its standard streams,
and the systemd backend starts content as units, which inherit nothing
from the Hub. It matters where the Hub is started from a shell, a
container entrypoint or a supervisor that leaks descriptors. The test
`a_child_of_a_running_hub_inherits_nothing_but_its_three_pipes` leaves
such descriptors out and names them; it was found on a CI runner that
leaves pipes open to the programs it starts.

## Not read: the `[database]` table and C39's refusals (stage 5, piece 5.1-C1, 2026-12-05)

**Not read by either reading.** Piece 5.1-C1 adds what a Hub checks before
it opens the database, and refusals of text at the request boundary. A
reader should look at these points.

*   **The password file** (`database.password_file`, and the same checks
    for `database.tls_client_key`). The file is opened, following a
    symbolic link, and the opened file is checked: a regular file, owned by
    the Hub's user or root, with no permission for group or others, at
    most 4096 bytes. One trailing `\n` or `\r\n` is removed. The password
    is held in a type whose `Debug` shows no character of it, and no
    message names more than the key and the path. A test writes a known
    password and reads the output of `serve` and `check` for it.
*   **`PG*` variables.** A Hub configured for PostgreSQL refuses to start
    while one of thirteen variables is set, naming it, never its value. A
    Hub on SQLite ignores them: it never starts the PostgreSQL client.
*   **The `process` backend.** Content there runs as the Hub's user and
    can read the password file and the client key, as it can read
    `hub.db` today. `credential_files` lists both, so the refusals of the
    testing backend count them.
*   **Text refused at the boundary (C39).** U+0000 is refused in every
    JSON body of the API and of the Connect layer, in the project file,
    in a local sign-in name, and in the subject and the email address a
    provider sends; names that land in an indexed column are refused over
    1024 bytes. A provider's groups and user name are not refused: groups
    are only compared with `group_map`, and the user name is turned into
    an account name of at most 64 characters, as before.
    The scan of a JSON body for the escape `\u0000` skips every escape
    whole, and a test compares it with the parser. What the database
    already holds is not checked on reading.
*   **The health addresses** `/.openseat-hub/live` and `/ready` are
    answered before host routing and before the check of the TLS server
    name, on any host, without sign-in, with a fixed short text and no
    log line. They reveal whether the Hub runs and whether its database
    answered recently, nothing else.

## The helper's protocol 4: moving a space (stage 4, piece 4.3-J, 2026-12-05)

**Not read by either reading.** Piece 4.3-J adds three operations to the
root helper (C78, C99): `space_data_empty`, `hand_over_space` and
`take_space`. They run as root and change the owner of every entry of a
space's data. This section is the review of them that the plan asks for;
it was written by the author of the code, not by a second reader, and a
reading by a person is advised before a release.

### What the three operations do as root

*   **`space_data_empty`** opens `spaces/<space>/data` and says whether it
    has an entry. It changes nothing. While what a move left is there (a
    neutral form in `moving/<space>`, or a take that has not ended) it
    does not answer at all: it refuses with "a move of this space is not
    finished".
*   **`hand_over_space`** renames `spaces/<space>/data` to
    `moving/<space>` of the data directory, then gives every entry of the
    tree that belongs to the space's user and group to the Hub's user and
    group. Last, under the helper's lock, it looks once more for a unit or
    a process of the space's user, removes the space's account from the
    helper's `userdb` directory and then gives the top: the id is free
    only once the account is gone and nothing of the id was found. It
    removes the empty, root-owned `spaces/<space>`.
*   **`take_space`** renames `moving/<space>` to `spaces/<space>/data`
    (absent, or empty and then removed first), checks that what it renamed
    is the tree it walked, gives the top to the space's user (the one of
    the empty directory, or a free id of `isolation.uid_range`), then
    every entry of the Hub's user to it. From right before the rename
    until that walk has ended, a root-owned file `spaces/<space>/taking`
    marks the take; while it is there no unit of the space starts and
    `prepare_space` and `space_data_empty` refuse. With nothing to take it
    makes nothing.

The mode bits are not changed, nor any content, nor anything outside the
tree. But the kernel changes two things as an owner changes or an ACL
goes, and both are accepted: `fchown` removes a file's capabilities
(`security.capability`), and removing an ACL leaves the group's
permission bits as the ACL's mask had them (C117(6)). Example: group
`---`, `user:W r--` and mask `r--` become plain mode `g=r`. After a
hand-over the group is the Hub's, after a take the space's own; both
places are inside directories of mode 0700, and the space's group has no
other member.

Each operation is refused while systemd knows any unit whose user is the
space's, whatever its kind (instance, build, run, or a kind added later)
and whatever its state (an exited unit that remains with
`RemainAfterExit`, a failed one), and while any process runs as that user
(C117(1)). The Hub must stop the space's units and have systemd forget
them before a move. The helper refuses to start a unit of a space while
one of the three works on it. It answers `busy`, which the Hub asks
again, for a transient state: a move of a space that another request
works on, a `prepare_space` or `remove_space` of it meanwhile, and a unit
of the space's user that is stopping (`deactivating`, with its stop job)
or was stopped a moment ago and that systemd still lists (`inactive`, no
job queued), with the processes of the user left in that unit's control
group. A process of the user in no unit or in another unit is a refusal.
`busy` is answered only in protocol version 4; the Hub sends
`prepare_space` and `remove_space` in it and asks again in the oldest
version a helper of an earlier release speaks, where the answer is a
refusal (C121(5)). Once a space has been busy for five minutes
(`Policy::busy_report_after`), the answer adds when it began, in UTC,
and for how many seconds, after what holds it (the units, the processes
left, or the move that works on it). Every other refusal is final
(C117(4)).

Once a hand-over or a take has renamed the data (this call, or an
earlier one whose walk did not end), it never answers `refused`: what
stops it afterwards is `failed`, with "the space's data was already
renamed" and the reason, and the same request asked again finishes it
(C121(6)). `busy` stays `busy`. A take whose rename put something other
than the walked tree in place puts it back, and that refusal stays
`refused`: the data is where it was. Two operations of a move on one
space never run at once.

The processes are read from `/proc`, and the helper must see those of
every user. When pid 1 or the helper's own parent is not shown with its
`Uid:` line (`/proc` mounted with `hidepid=` and `gid=` of a group the
helper is not in, or not the host's), every move, every choice of an id,
every start and every `remove_space` refuses and says what to change.
With `hidepid=` and no `gid=`, the group that sees every process is 0,
the helper's own group, and nothing is hidden from it (C124(12); tried
with a separate mount of `/proc`). The capability that would also decide
it, `CAP_SYS_PTRACE`, is not in the helper's bounding set and is not
added.

The files of `/proc` are read as bytes: a process may give itself a name
that is not text (`prctl(PR_SET_NAME)`), and it is still listed. A listed
process whose `status` or `stat` cannot be read for a reason other than
that it has gone (`ENOENT`, `ESRCH`) is not skipped: the check refuses
and names it (C128(9)). This fits with the rule above. Where `hidepid=`
hides other users, pid 1 is hidden too, so the check refuses before any
single process and gives the `hidepid=` advice. A single process that
cannot be read while pid 1 can points at something else, such as a
security module, and the message names the process and the error. A
process is live while any of its threads is: when its first thread has
ended (state `Z` in `/proc/<pid>/stat`) the threads of `/proc/<pid>/task/`
are read, and the control group is read from a live one (C128(8)). Only
a process with no live thread counts for nothing. Linux keeps the ids of
each thread apart, and `/proc/<pid>/status` shows those of the first
thread only: a thread can change its own ids with the raw system call.
So when a process has more than one thread, or its first thread has
ended, the ids of every thread (`/proc/<pid>/task/<tid>/status`) count
too, with the same rules for a thread that is gone or cannot be read
(C130(3)).

### Why the walk cannot be turned against root

The trees are hostile: the space's user wrote the data, and the Hub's user
wrote the neutral form. The walk is the shim's (`openseat_shim::walk`,
`give_between`), the one set of tree rules both kinds use, with what a
move allows beyond them (`Allow::MOVE`, C117(5)):

*   Every directory is opened relative to its open parent with
    `O_DIRECTORY | O_NOFOLLOW`, and compared by device and inode with
    what `statat(AT_SYMLINK_NOFOLLOW)` saw. No path string is resolved
    twice.
*   Every entry that is changed is checked with `fstat` on the descriptor
    that is then changed: a regular file opened with `O_NOFOLLOW |
    O_NONBLOCK | O_NOCTTY`, a directory through its own descriptor, a link
    or a socket through an `O_PATH | O_NOFOLLOW` descriptor of the entry
    itself (`fchownat(AT_EMPTY_PATH)`). The check is the owner (exactly
    the giving user and group, or already the receiving ones), the set-id
    bits and, for a file with several hard links, that the tree holds all
    of its names. A name swapped after the look cannot redirect a change:
    the change goes to the inode that was checked.
*   A link is changed as a link. What it points to is never opened or
    looked at. A socket is given like any other entry; it is never
    opened for use.
*   A file with more than one hard link is given when every one of its
    names lies in the tree: a first pass counts the names of each such
    file against its link count, and the count is checked again on the
    open file before it is given. A file with a name outside the tree is
    refused before anything changes, so root never gives away a file it
    was not meant to. The first pass keeps no paths, only, for each such
    file, its device and inode, its link count and the names seen: about
    32 bytes. It keeps at most 1,000,000 files (`walk::MAX_LINKED_FILES`,
    about 32 MB, under 80 MB with the map's overhead); a tree with more
    is refused before anything changes, with what to do (replace the hard
    links with copies).
*   A link or a socket with more than one name is refused for every
    caller (C118(3)): when the walk sees it, and again on the descriptor
    that is changed, so a second name made in between is seen too.
*   A pipe or a device, a set-user-id or set-group-id bit (on a file or a
    directory), a mount point (device, or statx `MOUNT_ROOT`), a name
    with a control character, more than 128 levels, an extended attribute
    of the `user` or `trusted` namespace, and an entry of any other owner
    stop the walk.
*   POSIX ACLs of what is given are removed, so that no other user keeps
    a right that the old owner granted.
*   Before the rename, the whole tree is checked once without changing
    anything. A tree that breaks a rule is refused where it is, unchanged.
*   The walk stops at the next entry when the Hub's call has ended (the
    connection is closed). What was given stays given, and the same
    request asked again finishes the walk.

The rename uses `RENAME_NOREPLACE` between two open directories:
`spaces/<space>` is root's, `moving` is the Hub's, mode 0700. The Hub's
user can rename inside `moving` at any time, so after the rename of a
take the helper compares what is now `spaces/<space>/data` with the tree
it walked: device and inode, read with `lstat`, without opening it, so
that a link or a file put there is compared too. When they differ it puts
the object back with the same kind of rename, whatever it is, and
refuses (C117(2)).

What a tree can still do, accepted: the Hub's user owns `moving` and the
Hub-owned directories of a neutral form, and can change them while a take
walks them. It can only change its own files, and the walk then gives the
space's user only inodes that were the Hub's user's when they were
checked. A hard link it adds to one of its own files after the check of
that file is caught by the second count on the open file; one it adds
in the moment between that count and the change makes a file of its own
the space's: it gives away its own file, which it could copy to the space
anyway (below). During a hand-over no process of the space's user runs,
so the space's side cannot do the same.

A neutral form whose top is still the space's user's (a hand-over that
stopped part way) holds that id until it is finished or until the space
is removed: `remove_space` removes it with the space, and the account
with it (C117(3)).

**Accepted within K-2, and not changed (J5).** The count of a file's
names compares numbers, not names, and the Hub's user owns every
directory of a neutral form until the take gives it. During a take it
can therefore fool the count in two ways: between the counting pass and
the change, unlink one inside name of a file with two names and link it
outside (the count stays 2), or, during the counting pass, rename a
directory it has counted into a part not yet read, so that its files are
counted twice. Either way a file of its own is given to the space's user
with a name in the Hub's area. The Hub's user gains nothing it could not
do through a unit of the space (K-2); what it loses is that this file
still holds the space's id after the space is gone. The check holds
against the space's content, which owns nothing during a take. No code
prevents it.

**The last look before an id is freed (J8).** The marker that keeps a
start out while a move works on a space is kept in memory, by space id.
The Hub's user owns `spaces/` and can rename the root-owned
`spaces/<space>` within it. Since this change the mark of a take lies in
that directory and moves with a rename, so a start under the new name is
refused too. A hand-over looks once more for a unit or a process of the
space's user under the lock, right before it removes the account and
frees the id. That is the only code added for J8; everything else the
Hub's user can do to the order of its own calls stays within K-2.

### The ids the helper gives

The default `isolation.uid_range`, 61184–65519, is also the range from
which systemd gives ids to services with `DynamicUser=`. An id of the
range is in use, and never chosen, when:

*   the helper's own data holds it (a space's data, a build, an
    environment, a tree in `moving`, a probe), or systemd lists a unit
    that runs as it, in any state;
*   systemd has given it to a dynamic user: its name, as a number or as
    `direct:` and a number, is in `/run/systemd/dynamic-uid/`. Only the
    names are read; nothing there is opened or followed, and a name of
    any other form counts for nothing;
*   a live process holds it as its real, effective, saved or file-system
    user or group (one pass over `/proc`, which fails closed, above);
*   the name service resolves it to a user or a group the helper did not
    make (`getent passwd` and `getent group`, so that every module of
    `/etc/nsswitch.conf`, `nss-systemd` among them, answers; an account
    named `openseat-u<id>` is the helper's own).

The helper's accounts are JSON records in `/run/userdb`
(`openseat-u<id>.user` and `.group`, with links by id), which
`nss-systemd` serves to the name service. systemd gives an id to a
dynamic user by first making `/run/systemd/dynamic-uid/<id>` (its lock)
and then asking the name service whether the id has an account. The
helper does the reverse: when it chooses an id it writes the account
first and then reads that directory again, and takes another id when
the chosen one appears there. Either systemd sees the account and takes
another id, or the helper sees systemd's entry. The accounts are in
`/run` and a reboot removes them. The package's
`openseat-helper-accounts.service` (C121(1)) writes the account of every
id the data holds early in the boot: a oneshot without default
dependencies, after the local file systems and
`systemd-tmpfiles-setup.service`, before and wanted by `sysinit.target`,
so before any service with the default dependencies, one with a dynamic
user among them. It runs `openseat-helper restore-accounts`, which reads
the configuration, `/etc/passwd`, `/etc/group` and the data directory,
needs neither the bus nor the network, and exits. The helper does the
same again when it starts. An id that systemd gave to a dynamic user
before that is named in the log, and every space whose data holds it is
marked with a root-owned file `spaces/<space>/held`: nothing of the
space starts until the operator has freed the id and removed the mark
(`docs/troubleshooting.md`, "A space's id is a dynamic user's").

Before it starts any unit of a space, the helper looks at the space's id
again (C121(2)): when it is in `/run/systemd/dynamic-uid/`, or a process
whose control group is not one of the units systemd lists for that id
runs as it, the start is refused with the id and what holds it.

The name service is asked through `getent` with a time limit of 10 s:
the program runs in a process group of its own, which is killed at the
limit, so a child that keeps the pipe open does not hold the helper. At
most 1 MiB of answer is read. An exit status other than 0 (found) or 2
(not found) refuses the choice of an id (C121(4)). The helper's unit has
no network, so a module that asks a server itself (`ldap`, `nis`) cannot
answer; such an account is not seen. The `systemd` kind's note, shown by
`openseat-hub check`, warns when
`/etc/nsswitch.conf` names a `passwd` or `group` source other than
`files`, `systemd`, `sss`, `compat`, `db`, `altfiles`, `mymachines` and
`myhostname`. For a new installation the documentation recommends a range
outside systemd's.

### Why this does not widen K-2

K-2 is that a Hub that has been taken over can already run commands of
its choosing as any space (the systemd kind starts its units as the
space's user). Such a Hub can read and change every space's data today.
The three operations give it nothing beyond that:

*   A hand-over gives the Hub's user a space's data: the Hub could read it
    through a unit of the space.
*   A take gives a space's user files that were the Hub's user's: the Hub
    could write the same files into the space through a unit of the space.
*   The space's user, the less trusted side, gains nothing: no unit of it
    is known to systemd and no process of it runs during a move, its id
    is never given to another space while a unit or a tree of it is
    left, and the files it receives were given to it on purpose.
*   Root never changes an entry of any other owner, never follows a link,
    never crosses a mount point and never sets a mode. No file outside
    `spaces/<space>/data` and `moving/<space>` is touched, but the
    space's account in `userdb`, which the helper writes anyway, and the
    root-owned `spaces/<space>` and its mark `taking` that a take makes
    and a hand-over removes.

So the new operations do not widen what root does for the Hub's user.

### Tests

`crates/openseat-helper/tests/hostile.rs`, as root with a recording
systemd whose `list` and `every_unit` answer exactly what the real
systemd is asked for:

*   a round trip that keeps modes 0600 and 0755, links and an empty
    directory, and one with hard links inside the tree and a socket;
*   a link leading out changed as a link, with its target untouched;
*   a fifo, a device, a set-user-id file, a set-group-id directory, a hard
    link to a file outside the tree, a name with a newline, a `user.`
    attribute and an entry of root or of another user each stop the walk,
    with nothing changed;
*   an ACL stripped;
*   an interrupted hand-over and an interrupted take finished by a second
    call, and a walk stopped because the caller left, finished when asked
    again;
*   refusals while a run, a unit of an unknown name, an instance that
    exited and remains, a failed build or a bare process of the space's
    user is there, and no id of such a unit given to another space;
*   a neutral form swapped right before the rename of a take, put back;
*   the account removed before the id is freed, under the lock;
*   a half-given neutral form removed with its space, and a take of
    nothing that makes nothing;
*   `busy` for a second move of a space, apart from a refusal;
*   no id chosen that a dynamic user, a foreign user or group, or a live
    process holds; the account written when an id is chosen; an id that
    systemd takes while it is chosen left to systemd; hostile names in
    systemd's directory counting for nothing more; the accounts written
    again at the helper's start;
*   a `/proc` that hides pid 1 or the helper's parent stopping moves,
    choices of an id and removals, with nothing changed;
*   a link or a file put in place of the neutral form right before a take
    renames it, put back;
*   a unit that comes during a hand-over's walk keeping the id from being
    freed;
*   a hand-over or a take that stopped half way not answered "empty", not
    prepared again and starting nothing; a half-taken space handed over;
*   `busy` for a removal or a preparation during a move in protocol
    version 4 and `refused` in version 1, `busy` for a unit stopped a
    moment ago and for a stopping unit with a process left in it,
    `refused` for a failed unit, for a start queued, and for a process in
    no unit or in another unit; since when after the policy's time;
*   `failed`, never `refused`, once a hand-over or a take has renamed the
    data, also when asked again half way;
*   a start refused while the space's id is a dynamic user's or a process
    outside the space's units holds it, and allowed for a process in one
    of its own; a collision found when the accounts are written again
    holding the space back until the mark is removed;
*   an account of the helper's own not holding its id while a foreign one
    does.

In `crates/openseat-shim/tests/hostile.rs`: a link or a socket with a
second name inside or outside the tree, or with one made during the
walk, refused by a move; a tree with more hard-linked files than the
bound refused with nothing changed. The scan of the host's real `/proc`
runs as root in CI (`ids::tests`).

The fake systemd refuses to start a unit that `every_unit` would not see,
so a unit of a new kind named otherwise fails every test that starts it.
The shim's own walk is tested in `crates/openseat-shim/tests/hostile.rs`.
The systemd host job runs the round trip through the real helper
(`lifecycle::moves_data_unchanged`); `Bus::every_unit` is not run against
a real systemd by any test of this piece.

Only a host with systemd can show: that `Bus::every_unit` lists what the
fake does, including a stopped unit that is still loaded; that systemd's
choice of an id for a dynamic user sees the helper's accounts in
`/run/userdb` through `nss-systemd`
(`systemd_never_gives_a_dynamic_user_an_id_the_helper_chose` in
`crates/openseat-helper/tests/host_systemd.rs` asks systemd for dynamic
users 49 times after the helper chose an id, once with the name whose id
it was, and `getent passwd` from the test's process answers the helper's
account); that the packaged early unit loads, is ordered before
`sysinit.target`, where a service with a dynamic user is ordered after,
and writes the accounts
(`the_early_unit_writes_the_accounts_before_a_dynamic_user_can_start`;
a real boot is not tried); that the second `SystemCallFilter`
assignment takes the keyring calls out of `@system-service` with
`EPERM` (`a_run_cannot_reach_the_kernel_keyrings`, and the systemd host
job's sandbox line); and that the helper's `/proc` shows pid 1 and its
parent under its own unit.

## Known gap: the `podman` mount check is lexical (stage 4, piece 4.3-C, 2026-12-05)

`spec::check` and `spec::place_of` (in `crates/openseat-exec`) decide
which host directories a container may mount by reading the paths as
text. They open nothing. Podman and crun follow symbolic links: on the
host along a bind's source, and inside the image's root along a target.
The check is therefore only as strong as the directories it admits.

*   **On the host.** Every admitted source is a place of the mount table
    in the kind's trees (C89), made by the set-up or by maintenance. What
    lies below a place is content's, so no source may reach below one.
    Since the second review of 4.3-C, the deeper trees under `data` are
    limited to `data/bundles/<space>` and `data/runs/<run>`, for
    maintenance only; a category directory itself (`data/bundles`,
    `data/spaces`, ...) and anything deeper are refused. This holds only
    if `bundles/<space>` and `runs/<run>` are the runtime user's, with
    only `work` and `output` writable by the space: if `runs/<run>` were
    the space's, content could replace `work` with a link before a later
    mount of it. Piece 4.3-M makes them so (`trees::prepare_bundles`,
    `trees::prepare_run`). The category directories themselves are
    refused but for maintenance (below).
*   **Category directories (piece 4.3-M, C116(2)).** Making a first entry
    of a category (a space's data directory, its bundle directory, a run's
    directory, an environment's directory) needs the category's directory
    mounted. `spec::category_of` names `data` and its four categories;
    `spec::check` admits one only for a maintenance container, which runs
    the shim's own operations and no content, and counts it as that
    container's one tree. `place_of` still gives `None` for each, so no
    other role can mount one.
*   **In the container.** A target equals its source, so it lies under
    `/var/lib/openseat-podman` or `/run/openseat-ctr` in the image's root.
    An image may hold a link at such a path, and crun follows it within
    the root, so a bind may land elsewhere inside that container. Podman
    orders mounts by the depth of the target as written, so such a bind is
    made after the shim's mount and can hide `/usr/lib/openseat`: the
    container would then run, at the shim's path, a file of content's.
    Nothing outside that container is reached, and its sandbox
    (namespaces, no capability, the seccomp filter, the limits) is
    unchanged; what is lost is the shim's own work. Only an image the
    operator configured can hold such a link (C81: nothing is pulled).
    `inspect` reports targets as written, so the check after the create
    (`podman::drift`) cannot see it. Not tried on a host.
*   **What closes the second point (C116(1)).** Fresh memory-backed
    mounts at `/var/lib/openseat-podman` and `/run/openseat-ctr` before
    the binds: the binds' targets then lie in directories the image cannot
    hold links in. Since piece 4.3-M a maintenance container's body has
    them (`spec::root_mask`: read-only, `notmpcopyup` so that Podman
    copies nothing of the image into them, `nosuid`, `nodev`, `noexec`),
    right after the shim. Instances, runs, builds, probes and the
    self-test get them with piece 4.3-F. Since the review of 4.3-M
    (C120(1)) each maintenance container is inspected before it starts
    and compared by `drift`, masks included; a difference deletes it
    unstarted. Since its second review (C123(1)) the comparison happens
    after `init`: the recording of Podman 4.9.3 shows that `init` adds
    Podman's two annotations and `HOME` and `HOSTNAME`, and that nothing
    but the state changes after it, so a container only created is never
    taken as compared. Since its third review (C127(6)) every create body
    names `HOME` itself (the working directory, `/root` for maintenance),
    so the image's user database never gives it, and `drift` expects the
    body's value. The recorded maintenance answers
    (`inspect-maint-*.json`) show the masks as `drift` expects them. A
    mount that `mounts.conf` or a hook adds is in no inspect answer, in
    any state (recorded); the set-up's empty mounts file and 4.3-F's
    checks cover it (`drift::UNSEEN`). A link the image holds at a parent
    of a root (`/var`, `/var/lib`, `/run`) is not covered. Research
    section F8 (F8-15) tries the masks on a real Podman.

## The `podman` kind's transfer directory (stage 4, pieces 4.3-E and 4.3-M, 2026-12-05)

**Not read by either reading.** Planned by 4.3-E, built by 4.3-M (below
the plan's text). The set-up of the
`podman` kind makes `/var/lib/openseat-podman/transfer`, the Hub's user's
and the runtime user's group, mode 3730 (C115(6)): the runtime user may
create entries there but may not remove or rename the Hub's, and cannot
list it. The runtime user is content's side: anything it can reach, a
container that escapes may reach. Piece 4.3-M, which puts files there,
must open each operation's directory with `O_NOFOLLOW | O_DIRECTORY`,
relative to a descriptor of `transfer` the Hub holds open, never by a
path, and must give each operation a name content cannot guess, so that
a link or directory the runtime user planted there in advance is refused
instead of followed. The same holds for every entry inside an
operation's directory: that directory is group-writable by the runtime
user, so it can swap or plant entries there too. Each entry is opened
relative to the descriptor of its operation's directory, with
`O_NOFOLLOW` (or `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`),
never by a path. A reader of 4.3-M should check exactly this.

What piece 4.3-M built (`crates/openseat-exec/src/podman/transfer.rs`):

*   `Transfer::open` opens `transfer` once, with `openat2` and
    `RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS` (one component at a
    time with `O_NOFOLLOW` on a kernel without `openat2`), and refuses it
    unless it is the Hub's user's, sticky and closed to others. This is
    the only path under the kind's data tree the Hub opens.
*   `OpDir::make` names each operation directory `op-` and 32 hexadecimal
    digits from `getrandom` (128 bits), makes it with `mkdirat` relative
    to the held descriptor (an entry already there is a refusal, never
    reused), opens it with `openat2(RESOLVE_BENEATH |
    RESOLVE_NO_SYMLINKS)` (else `O_NOFOLLOW | O_DIRECTORY`), checks that it
    is a directory of the Hub's user, of `transfer`'s group, and empty,
    and only then gives it mode 0770.
*   The archive in it is opened relative to that descriptor without
    following a link and without blocking, and read only when it is a
    regular file with one link, owned by the runtime user, and no larger
    than the limits allow (`transfer::archive_bound`). Its entries are
    unpacked by `openseat_shim::archive`'s rules into an empty directory
    of the Hub's; a refusal names the entry and leaves that directory
    empty. The archive is removed whatever the outcome.
*   An operation directory is removed with what it holds through the
    held descriptor, after its operation and, for what a stopped Hub
    left, at the next start. Since the review (C120(3)) the Hub first
    gives it mode 0700 through its descriptor, so the runtime user can no
    longer add a name to it, even through a descriptor it holds, then
    removes it within bounds (`walk::remove_within`): since the second
    review (C122(6)) a number of passes over each directory, a number of
    directories and a time, all per operation directory. The runtime user
    can still add inside a subdirectory it made there during the
    operation (its own, perhaps 0700), which the Hub cannot empty. Then
    the Hub gives up, keeps the directory, counts it and says so
    (`MaintError::OpDirKept`). The housekeeping (and the next start)
    cleans `transfer` again and hands each directory the Hub still cannot
    empty to a maintenance container: the Hub opens it to the runtime's
    group again (0770), and a `shim maint clear` with only that directory
    mounted, bounded like every operation, empties it; the Hub then
    removes it. `Transfer::clean` reads in batches within a time limit and
    counts any other entry without keeping its name. Since the third
    review (C127(4)) it skips the operation directories of crossings
    under way in the same process, and it changes the count of kept
    directories by what it found instead of overwriting it. Dropping an `OpDir`
    does constant work only; a directory it keeps is counted and named
    for the housekeeping's report (C122(5)).
*   `to_hub` unpacks only into an empty directory; after a refusal it
    opens what it unpacked to the Hub's user and empties it, and says so
    when it cannot.
*   The paths of an operation directory appear only in a maintenance
    container's create body, as its mount; the Hub never opens them.

## The dashboard's address and the second guard (dashboard, piece D3a1, 2026-12-09)

Decisions DB-19 to DB-22. Not yet read by a second person.

*   **Why two guards.** The dashboard and the Hub are sibling names of one
    site. The Hub's session cookie is `SameSite=Lax`, so a browser sends it
    with a simple request that a script of the dashboard makes. The script
    can read no answer, but it could change something. The first guard is
    the `Origin` rule (`origin.rs`), which refuses a change whose origin is
    not the Hub's. The second is `Sec-Fetch-Site`, which the browser sets
    and a script cannot change: a change that carries any value but
    `same-origin` is refused. Both are in the one function `origin::check`.
    A request without the header is judged by `Origin` alone, so clients
    that are not browsers keep working.
*   **Exemptions, unchanged.** A token with no cookie (the dashboard's own
    calls and the CLI's), and `POST` to a SAML response address, which a
    provider's page posts from its own site. A request from the dashboard's
    origin to the SAML address changes nothing without a signed response and
    the flow's own cookie; a test checks that it signs nobody in.
*   **`GET` of the Hub's pages.** Read in `web/mod.rs`. `/auth/authorize`
    stores a one-time code and redirects; `/auth/signin/<id>` starts a
    sign-in flow and sets its cookie; `/auth/callback/<id>` ends one, bound
    to that cookie and a state value; the callback of an integration stores
    a pending connection that only the `POST` of the confirm button makes
    real. All are steps of a redirect protocol, need `GET`, and are bound to
    a secret that another origin does not hold. No `GET` changes a setting,
    password, token, access rule or grant. `Sec-Fetch-Site: none` (a typed
    address) therefore needs no rule.
*   **Cross-origin permission.** Only `/api/` answers carry it, only for the
    dashboard's exact origin, never `*`, never with credentials; a
    preflight from another origin is refused. It is off with the dashboard.
*   **The dashboard's host.** It serves the page, hashed files and
    `/csp-report` only, with no cookie. The report endpoint takes bodies up
    to 16 KiB from anyone: anyone can send these reports, so the count is
    only a hint. It keeps at most eight blocked origins for each of the
    fixed list of rules and counts the rest of that rule under `other`, so
    a flood of made-up origins cannot grow memory or hide another rule's
    count.
    Nothing is written to the event log. The host cannot be the Hub's, the
    content domain's, a space's address or a custom domain, at start and
    when a domain is attached.
*   **Tests.** `tests/dashboard_serving.rs`: a request with the cookie from
    the dashboard's origin against every page that takes `POST` is refused
    and the session stays; the same with each `Sec-Fetch-Site` value but
    `same-origin`; preflights; the headers of the page; nothing served with
    the dashboard off. Firefox and WebKit have not run the policy; that is
    owed before the dashboard's code is released (DB-21).

## The dashboard's token (dashboard, piece D3a2, 2026-12-10)

Decisions DB-17 to DB-24, design `dashboard.md` §4 and §8. Not yet read by a
second person. The document that says what the token is and does:
[dashboard-token.md](./dashboard-token.md).

*   **What the token can reach.** One table, the route table in `api/route_table.rs`, lists
    every route of the API; its dashboard column gives a rule: open, read,
    act (with the one permission it takes) or review (refused, with
    `auth.review_required`). A server permission other than
    `server.spaces.create`, and an every-space role, count only after a fresh
    sign-in. The router's layer looks the
    request up (method and the path template the router matched; a `HEAD`
    as the `GET` of its route) before a handler runs, and `Caller` gives the
    request the scopes of its rule alone. A
    route that is not in the table is refused, so a route added later and
    forgotten is out of reach. A test reads the router's source and fails
    for a mounted route with no row, and for a row with no route; further
    tests fix the five actions the table allows and that nothing that is
    not a `GET` is a read.
*   **A route answered without its check.** A route that needs a permission
    and answers with success without the check of its row having been made
    answers `500 access.unchecked` instead, and the Hub logs it. The rows of
    a space, an owner's act and a case are marked by the check the handler
    makes. The rows of an account and of the server are checked and marked
    by the `Caller` extractor before the handler runs, so the answer is not
    withheld for a handler that forgets a *case* of such a row (the token of
    another account, for one); that case is decided by `openseat-auth`, which
    refuses a caller who is no administrator.
*   **Defence in depth, apart from the table.** `Auth::make_token` refuses a
    dashboard principal (`auth.review_required`), whatever route led there;
    the password route refuses one; `insert_token_of` never makes the form;
    the lookup for API extensions refuses its value with or without the
    extension's mark; the principal has no `session`, `signed_in_at` or
    `session_signed_in_at`, so every rule that asks for a sign-in in person
    or a fresh proof fails for it.
*   **The exchange.** The code is 43 characters of base64url from the
    system's random source, stored as a hash, good for one minute and one
    use; the use is one statement that decides who gets it. It is bound to
    a digest of a secret that never left the dashboard's page; the secret is
    checked in constant time against the stored hash of the digest. A
    wrong secret uses the code up. The redirect goes to the configured
    dashboard origin only: no parameter names a place. The code travels in
    the fragment, with `no-referrer` and `no-store`. The page makes a row
    on `GET`; a stranger can make rows (a minute each) but cannot read the
    code, which goes to the dashboard's address; this is the same shape as
    `/auth/authorize` (D3a1's review of `GET` pages).
*   **The exchange on the origin rule.** The dashboard's call for a token
    carries `Sec-Fetch-Site: same-site` and no cookie, which `origin::check`
    would refuse; `POST /api/v1/auth/dashboard-token` is exempt, like the
    SAML response address. It changes nothing without a code and its
    secret, and takes no cookie into account. A test sends it from a
    stranger's origin: the answer carries no permission for that origin, and
    the code is used up.
*   **Binding to the session.** Every use looks the binding up and the
    session with it, so the end of a session ends its tokens at once,
    without waiting for the cache: deleting a session (sign-out, "sign out
    the others", the idle and total limits, a changed password, the
    sweep) deletes its codes, its bindings and their tokens in the same
    transaction on both databases. A disabled user, and one who must change
    the password, stop at the next look-up of the user (the access cache's
    delay, as for any token) and at once for a renewal. The token's life is
    cut to its session's end. Renewal reads the session without touching
    it.
*   **A copy.** A replaced token stays in the database, marked, until it
    expires, and is accepted for 30 seconds after its replacement (a second
    tab, a call in flight). A second renewal of one token, within the 30
    seconds or as the loser of a race, is use of a replaced token (DB-27
    (3)); so is any use after the 30 seconds. It ends every dashboard token
    of the session and records `dashboard.token_reused` (the user, the
    address, a count; never a value). The sweep leaves a dashboard token's
    row while its session lives (DB-27 (1)), and a stream opened with a
    token already replaced ends with that token's 30 seconds and ends
    nothing else (DB-27 (2)). Making a code takes the session's row too (DB-27
    (4)), after the lock order of `delete_user`: a deadlock there is retried
    (`40P01`). The replacement is one statement that decides, so two
    renewals of one token make one successor. On PostgreSQL making a token
    and ending the tokens take the session's row first (kind O), so a
    renewal cannot leave a live successor of an ended session. A followed
    stream keeps the token it was opened with while the session lives and
    the user is enabled. `GET /auth/dashboard` makes a row (at most ten
    unused codes a session, the oldest goes) and is no use of the session.
    With the dashboard off nothing is made, renewed or accepted. The
    exchange is exempt from the origin rule only without a cookie. The
    password exchange does not take a dashboard token as its known browser.
*   **Administrators.** The administrator's reads need `signed_in_at` of
    the bound session within fifteen minutes: the password checked at
    sign-in, or a provider asked again. A session from an ordinary
    provider sign-in has none, so such an administrator reads nothing of
    the server until the browser signs in afresh (Q50, `fresh_sign_in`).
    The scope `admin` is given only for the request of such a read; the
    table refuses every administrator's write.
    An administrator who reaches a space only by the role, not as owner or by
    a grant, needs the same fresh sign-in for its reads and its changes; the
    list leaves such spaces out without it.
*   **What is left.** The dashboard's pages, which hold the token in memory
    (D3b); the review pages (D3a3). Firefox and WebKit have not run the exchange (DB-21).
*   **Tests.** `tests/dashboard_token.rs` (the exchange through the pages
    and the API, the table over every row, the never-list, administrators'
    reads, the copy and its event, the end with the session by sign-out,
    "sign out the others", a disabled user and a changed password), the
    unit tests of `openseat-auth` (`dashboard_tests.rs`: the code, the
    secret, a renewal that is no activity, the end with the session) and
    the store's conformance for both databases (`dashboard_tokens`).

## The password and tokens pages (dashboard D2a, 2026-12-09)

The piece was written and tested by its author. This section records what
it promises, what it leaves open and what no test covers, so that a reader
can check it. See [account-pages.md](./account-pages.md).

What the threat is: a stolen session cookie of an administrator could make
a token with the `admin` scope that lives a year, and a stolen cookie of
anyone could change the password or make a token. The decisions DB-17,
DB-18, DB-23 and DB-24 close this: a token is made, and the password
changed, only with a fresh proof, and one setting says which providers can
give it.

### Which pages make tokens, and what each asks for

There are five ways to get a token. Each is listed with what it asks for.

| Way | What it asks for |
| --- | --- |
| The tokens page, `/auth/account/tokens` | The fresh proof, for every scope. |
| The page for Posit Connect's tokens, `/auth/account/connect-tokens` | The same fresh proof (`prove_fresh` and `create_connect_token_proved`). The 15-minute window it had before is gone: there is one mechanism. |
| The approval page of `openseat login` (the device flow) | Without `--admin` or `--fresh`: the password typed again, or a browser session whose sign-in is at most five minutes old. An older session gets a page that says to sign out and sign in again, with a button, and keeps the user code. With `--fresh`: the fresh proof. With `--admin`: the fresh proof, and a session that is only recent is not enough. |
| `POST /api/v1/auth/token` | The user name and password in the request, as before. |
| `POST /api/v1/tokens` (`openseat tokens create`) | A token with the scopes asked for, as before. A browser session is refused if its sign-in is more than five minutes old, for every scope; the API reads no cookie today, so a session cannot reach it. |

The password page also asks for a proof: the current password. Revoking a
token, "Sign out everywhere else" and the sessions page (`/auth/account/sessions`:
end one session, end all the others; DB-32) ask for none. The sessions page
needs the browser session and a form value signed for that session alone
(`SignPurpose::State`, tag `openseat.sessions.form.v1`); a session of another
person is answered as not found. Ending sessions also deletes the user's
approved device codes that no poll has taken (the row does not say which
session approved), and leaves every API and Connect token.

### The fresh proof

*   **What counts.** The account's password typed again (a local account),
    the password of the host account (a `pam` account), or, for an
    account linked to an `oidc` or `saml` provider the operator set
    `fresh_sign_in = true` on, a session made by a forced sign-in
    (`prompt=login` and `max_age=0`, or `ForceAuthn`) at most five minutes
    old. The password is checked by the same call as a sign-in, so a wrong
    one is throttled as a failed sign-in is.
*   **One rule for the Hub.** `fresh_sign_in` is the only rule for which
    provider may give a proof: it is used by `--fresh`, `--admin`, the
    Connect page, and the two new pages. Before DB-24 the first three
    trusted any linked `oidc` or `saml` provider. Every linked provider
    is looked at, not only the first one. An account with no provider that
    is set, no usable password and no host account cannot give a proof; it
    is told so and pointed to the command line.
*   **The type.** `FreshProof` can be made only by `Auth::prove_fresh`,
    names one user, and is taken by value by the call that makes the token
    (`create_token_proved`, `create_connect_token_proved`), so one proof
    makes one token; both refuse a proof of another user. When the provider
    answers a device approval that needed a forced sign-in, the Hub looks
    at the provider's `fresh_sign_in` again before it grants anything.
*   **No password where the Hub does not accept one.** With
    `auth.local = "admin_only"`, an account that is not an administrator
    has no password for the Hub, whatever hash is stored. No page shows a
    password form for it, and no failed sign-in is counted for it by these
    pages.
*   **No loop.** No `GET` starts a sign-in at a provider. The page shows a
    button; the button posts, and the answer is a page with a link, since
    a browser applies a form's policy to the redirects that follow a form.
*   **A provider that returns another account.** A forced sign-in for a
    page or for a device approval can come back from the provider as
    another account than the session's. For an `oidc` provider the Hub
    compares the two before it makes any session: on a difference, or when
    there is no session, it ends the flow with a page (`auth.forbidden`,
    "you signed in as someone else"), makes no new session, and gives no
    proof. The browser keeps its old session. A SAML answer is a post from
    the provider's site and carries no session cookie, so the Hub cannot
    compare there: the answer signs in the account the provider named, as
    any SAML sign-in, and the old session gets no proof. This is tested for
    `oidc` and not for `saml`.
*   **The API.** `Auth::create_token`, which the API's handler calls,
    refuses a session caller whose sign-in is more than five minutes old.
    A caller that is a token is not asked for it. A session made by an
    ordinary provider sign-in has no sign-in time, so a recent *session*
    (used only for an ordinary device approval) is told apart from a
    recent *sign-in* (used for tokens).
*   **The code of a request through a sign-out.** An account with no
    usable password and an old session approves a plain `openseat login`
    only after it signs out and in again. The approval page then sets a
    cookie with the code (`HttpOnly`, `SameSite=Lax` like the other flow
    cookies of the Hub, since the sign-in comes back from the provider's
    site; ten minutes). The page for codes shows it once and clears it. A
    `user_code` in the address is ignored, so a link from elsewhere cannot
    fill the form. The cookie is set only for the code the person typed
    themselves.
*   **The password change** is the existing `Auth::change_password`: it
    checks the current password, ends the user's other sessions, keeps the
    session of the request, and revokes every API token of the user.
*   **Forms.** Every form is a `POST` on the Hub's host, so the rule that
    refuses a `POST` whose `Origin` is not the Hub's applies. The second
    guard of DB-22 (`Sec-Fetch-Site`) is another piece's work. Nothing is
    changed by a `GET`. The pages send the Hub's usual policy, with no
    script, every value is escaped, and the page that shows a new token is
    sent with `Cache-Control: no-store` (tested for the tokens page and the Connect page).

### What it leaves open

*   A session cookie that is **used on the page** by someone who also knows
    the password makes a token. That is the proof working as designed.
*   The proof for a provider account is the **session's** sign-in time, so
    any request within the five minutes after the sign-in again makes a
    token, not only the one that follows it. A form is not tied to one
    proof.
*   "Sign out everywhere else" and revoking a token need no proof: a
    stolen cookie can end the owner's other sessions or revoke their
    tokens (a loss of service, not a gain of access).
*   Whether a provider honours a forced sign-in is not checked by the Hub.
    The operator's setting says that it was tested; a provider that
    ignores it but reports the time of its answer would pass.
*   A browser session that is five minutes old or less can approve an
    ordinary `openseat login` without the password. That is the rule of
    DB-23: someone who holds such a cookie can get a token with the
    ordinary scopes for a short time.

### Not tested

*   The `pam` path of the new pages (the host password on the tokens and
    Connect pages) has no test of its own; the library's proof is tested
    with a local password and a provider only.
*   No browser was used. The forms and the sign-out button were driven by
    an HTTP client, so what a real browser does with the `Origin` header,
    redirects and the button page is not shown.
*   A failed list of tokens before a revoke gives an error page instead of
    doing nothing; no test can make the list fail, so this is read, not run.
*   The Keycloak test (`sign_in_keycloak.rs`) and its browser script
    (`saml_keycloak.cjs`) were changed for the button and link of the
    Connect page and have not been run: they skip on the machine they were
    written on. They were checked by reading and `node --check`.
*   The "someone else signed in" check is tested for `oidc` only.
*   A provider that really honours `prompt=login`, `max_age=0` and
    `ForceAuthn` was not run; the tests use a stand-in provider.

## Reviews (dashboard, piece D3a3, 2026-12-10)

The dashboard's token cannot change a setting or a secret (the dashboard column of the
route table, `route_table.rs`). A review lets a person agree to such a change in a
page the dashboard does not write; the Hub then makes it as the person.

*   **Who prepares.** Only the dashboard's token, and only for a person who
    holds the permission of the change itself (`need_of` in `api/reviews.rs`,
    which names one for each kind); anyone else gets the refusal the ordinary
    route gives. No kind asks for the role `admin`: who holds
    `server.users.manage` prepares changes of accounts, and of nothing else. A
    change that needs a server permission needs a fresh sign-in too. The
    permission is asked for again at the agreement. The change is data
    (names and values), and is checked as the ordinary route checks it
    when it is prepared and again when it is made.
*   **What has words.** Settings of the first strength (a fixed list in
    `key_strength`) and secrets. A setting of the higher strengths, and
    any other kind of change, gets `auth.review_required` and no review: a
    test walks the table. A new setting is not on the list until someone
    puts it there.
*   **The page.** `GET /auth/review/<id>` shows the Hub's words, never a
    string of the dashboard's (the space name and a secret's name are
    checked, and odd characters are made visible). `POST` decides. Both read
    the session cookie; the page is of the Hub's own host, with the Hub's
    policy, no script, `no-store`. It is a changing page: it is in
    `WEB_ROUTES` and `changing_pages`, so the origin and marking tests run
    over it. `return_to` is a short path under the dashboard's origin, which
    the Hub puts after the configured origin and nothing else.
*   **The session.** A review belongs to the session of the token that
    prepared it, and another session's cookie gets `not_found`. It is
    deleted with the session in the same transaction (both databases).
*   **One use.** The use is one statement that decides who gets the review
    and marks it, so two presses make the changes once; the other gets
    `review.used`.
*   **A short life.** Five minutes to agree; the row is kept an hour more
    and the sweep removes it. A press after the five minutes makes nothing.
*   **What is stored is what is shown (DB-26 (1)).** A review stores only the
    keys that change, with their new values: a key sent at its current
    value (a strong one too, such as `launch.command`) is neither shown nor
    stored, so it cannot put a value back over another person's change.
*   **The revision (DB-26 (2)).** All the settings of a review are **one**
    update, made on the revision the review noted; the update's own
    transaction is the check, so a space that another person changed meanwhile
    refuses the review (`review.object_changed`) and nothing of the settings
    is made. Two changes of one setting or one secret in a review are
    refused when it is prepared (DB-26 (4)).
*   **Secrets (DB-26 (3)).** A review notes whether the space had each
    secret it touches; at Confirm a difference refuses the whole review
    before any change. The secrets are then made in order, each as an
    ordinary change with its own event. `done` means the Hub holds the
    change; an instance takes a secret as the deployer replaces it.
*   **Part way (DB-26 (5)).** If a change is refused after others were made,
    the review is `failed`, and the page and the answer say how many of how
    many were made (`changes_made`, `changes_total`) and which.
*   **Secrets sealed (DB-26 (6)).** A secret's value is sealed in the row with
    the Hub's key at prepare time. The row's changes are emptied when the
    review ends with whatever outcome, and when it runs out unused: a timer
    at its end, every read of it after its time, and the sweep. A review
    that was used and not finished is `running`, a state of its own.
*   **Dashboard off (DB-26 (7)).** No review is shown, confirmed or read. The
    page names the space by name, kind and id (DB-26 (8)). That a
    double-click can move the window under the pointer is a standing risk
    (DB-26 (9)).
*   **Sealed values.** `Debug` of a change shows no value; no
    event, log line or answer has it.
*   **Strong secrets, the owner's approval, names and ids (DB-30).** Adding
    or replacing a secret is a strong review (a secret reaches the instance
    as an environment variable, as `launch.env` does); removing one is not.
    The owner's approval is worked out when the review is prepared (a state
    that is not the current one is refused), shown in words (the parts that
    changed since the last approval, by whom, the version's number, the
    names) and refused at the agreement if the state moved. Access rules and
    integrations are noted by id and shown by name, kind and id; a name that
    stands for another id at the agreement refuses the review. A proof by
    password is recorded as `review.proved` as a proof at a provider is. An
    account whose proof cannot be checked on the request's transport is
    refused when the review is prepared. The typed name of the space is
    compared as typed.
*   **Settings are stored as keys everywhere (DB-29).** No path of the
    deployer writes whole settings. The merged settings are checked against
    the plan in the write and refused as a conflict when they are not valid;
    a rollout that stored a key another person set meanwhile brings the
    instances to the stored settings; the owner's approval is recorded only
    for settings that hold what the change made and nothing more.
*   **No sign-in.** A review reads the session and writes nothing to it, and
    makes no token: no `signed_in_at` is set, so a change that needs a
    fresh sign-in still needs one. A test shows it (DB-5).
*   **At most five** reviews wait for a session, decided under an advisory
    lock on PostgreSQL.
*   **What is left.** The strong kind (D3a4), the words for other changes,
    the dashboard's own pages (D3b). Firefox and WebKit have not run the
    page. A review that is half made (one change failed) is not undone.
*   **Tests.** `tests/reviews.rs`, the unit tests of `api/reviews.rs`, the
    store's conformance (`crud::reviews`), `hub_marking`, `dashboard_serving`
    and `dashboard_token`.

## Reviews, the strong kind (dashboard, piece D3a4, 2026-12-10)

Written by the author of the code, not reviewed: the reviewer of D3a4 reads
this section against the code.

*   **What has words (DB-26).** `key_strength` and the table test of
    `api/reviews.rs`: every route of the dashboard's token that the table
    refuses has a row (words and strength, or the reason it has none), and
    every key of the settings is first-strength, strong, or refused by name.
    A kind added to `ReviewChange` stops the test compiling.
*   **The proof.** `Auth::prove_for_review` gives a `ReviewProof` and
    nothing else gives one. `perform` takes `Option<&ReviewProof>` and makes
    a strong review only with it; the handlers that ask for a sign-in in
    person (`require_recent_sign_in`) are called with a copy of the
    principal (`with_review_proof`) whose sign-in counts as now. The session
    row and the tokens are never written (DB-5); a test reads the session
    before and after, and asks for a change that needs a sign-in in person
    with the person's own token afterwards.
*   **Password.** Checked on the page with the same checks as the other
    pages (rate limit, host password only over a safe transport). The proof
    is checked before the review is used.
*   **Provider.** The sign-in again reuses `Reauthentication`: its `device`
    string is `review:<id>`, so a waiting SAML row needs no new column. At
    the callback the Hub requires the same checks as the device approval
    (the provider asks again, signed in just now, the same account, the same
    person in the browser), and then writes one row of `review_proofs`
    (migration 28: review, session, user, time) if the review is the
    session's own, unused and unexpired. The page reads it within five
    minutes. Rows go with the review, the session and the sweep.
*   **The deliberate act.** The person types the space's name; compared
    exactly with the review's. It stops a press the person did not mean; it
    is not a defence against a person who is being deceived about the words,
    which are the Hub's own.
*   **The space as shown.** A strong review is made only if the space's
    revision is the one noted; settings and access are made with `If-Match` on
    it, and a review holds only one of the two.
*   **Not tested here.** A provider that really asks again was not run (a
    stand-in does); Firefox and WebKit have not run the page; an integration
    attached through a review was tried by its words and its table row, not
    against a running integration.
### Fixes of the reading of order 038 (DB-28)

*   **Settings by keys.** `SettingsPatch` (types) is the set of keys that
    differ and their new values; the deployer's `Work::Settings` carries it,
    and `store_patch` lays it on the space as read in the write's
    transaction, repeating on a conflict. A test changes other keys during
    the rollout of a launch setting on the path with an active version.
*   **Secrets.** `change_secret_if` checks, after the space's row is locked,
    that the secret is there or not as noted; a mismatch is `Conflict` and the
    transaction (revisions included) is undone. Both databases; a conformance
    test.
*   **The timer.** `empty_when_over` empties the reviews that have run out at
    that time, none other. `empty_running_reviews` at start empties a used,
    unended review; a Hub that is making one holds its changes in memory.
*   **Begun.** A change the deployer accepted (`202`) is `begun`, not made; the
    review ends `begun` and the page says so.

## The helper's request `set_deadline` (stage 5, piece 5.2d2, 2026-12-10)

The helper has a new request, `set_deadline`, and a new program mode,
`deadline`. Both are read, tested with a stand-in for systemd, and (where
a host is available) tested on a booted host; the host tests were not
run when this was written.

### What the request does as root

*   It names a unit and a time on the boot clock. The helper refuses the
    request unless the unit is a run, a build or an instance of the Hub, by the
    same rule the protocol uses for every unit (`is_hub_unit`), unless
    the unit is going now (active or activating, not ending), and unless
    the time is no further than the grace from the helper's own reading
    of the boot clock. A unit that is not going is answered `not found`,
    which is also how the Hub learns that the helper knows the request.
*   It makes a transient timer of systemd bound to the unit, for what is
    left by the helper's own clock, and stops the timers it made for the
    unit before. The timer's name has a counter that never repeats, also
    for two requests in one instant. One deadline is armed at a time, and
    a request stops only the timers with a lower counter than its own, so
    that two requests at once leave one timer.
*   The timer starts the helper itself (the path of the helper's unit,
    not the running binary) as `deadline <unit> <result>`, in a transient
    unit that systemd makes, as root and without the settings of the
    helper's own unit. That program
    makes the file `deadline` beside the result by exclusive create, so
    that a mark is made once and a result that exists is not changed, and
    then stops the unit. The end is `deadline` only with the mark and a
    unit that did not end by itself.

*   Every command the helper runs to arm a timer (`systemd-run`, the
    `systemctl` calls) has a time limit of 20 seconds. A command that
    does not answer is killed and the request fails; the timer armed
    before stands. The lock that keeps two armings of a unit apart is
    per unit, so a slow unit does not delay another. The `systemctl stop`
    of the timer's own program, which waits for the run to stop, has no
    limit of its own.

### Why this does not widen what the helper can do

*   The caller is the Hub's user, as for every request. The request can
    only end a unit of the Hub's own, sooner than its own limit; it
    starts nothing and takes no path from the caller: the result's
    directory is made by the helper from the unit's name.
*   The helper's unit file is unchanged: the four capabilities and the
    other settings are as before (see `packaging/README.md`).
*   A run cannot move its own deadline. On podman the deadline file is in
    the run's directory on the host, which the container mounts
    read-only, so the workload can neither write nor remove it.

### Not tested

*   The tests on a booted host (`host_systemd.rs`, `e2e_systemd.rs`) are
    written and compile. They run in the scheduled jobs on hosted
    machines; they were not run here, where there is no systemd as the
    first process.

## Roles an administrator makes (roles, AC5)

What was read: the rules that stop an account from giving more than it
holds, the rule that keeps the administrators, and the lock on writes that
name a role. It was read by its author, not by someone else; the
specification's request for a second reader is not met here.

*   An account that gives a server role, a group's role or a rule must hold
    every permission of the role, its reach and its every-space role
    (`may_give_server`, `may_give_space`). The refusal names what is missing
    (`role.not_held`). A role is read from the in-memory copy of the
    actor's request, so a role changed a moment before is judged by the
    copy the request began with.
*   An act on another account needs that the account holds nothing the
    actor does not (`role.target_exceeds`). Identity acts (reset a
    password, link or unlink an identity, make a token) count every space;
    the other acts count the server permissions, the reach and the
    every-space role. The refusal names the permissions, and not the space
    where the account holds them. So a role with `server.groups.manage` and
    without `server.users.read` or `server.groups.read` learns, from a
    refused change of a group, which server permissions a named account holds
    beyond its own. The design allows it.
*   A group's role is checked as the actor's own gift, for the old role
    and the new. A change of a group's members is checked for each member
    added or removed, for the group's role and for each rule that names the
    group. `admin` held by a group counts only while
    `auth.groups_may_hold_admin` is `true`. It is `false` by default: giving
    `admin` to a group is then refused (`role.invalid`), and a group that
    holds it from before gives nothing by it.
*   Whom a role reaches (the counts of its holders, for
    `server.users.read`; the tokens that follow it, for
    `server.tokens.manage`) is shown on the dashboard only after a fresh
    sign-in. The routes answer without it otherwise.
*   An account that holds `admin` cannot take it from itself through its
    own role, by leaving a group or by a change of a group's role. A
    provider's sign-in changes a member's groups without this check, as
    before.
*   Every write that names a role (an account, a rule) takes a shared lock
    on PostgreSQL, and every change of a role takes the same lock
    exclusively, as the first statement. Two writes that name roles do not
    wait for each other; a role change waits for them. On SQLite one writer
    at a time gives the same order.
*   The refusals are recorded as `role.denied`, once a minute for each
    actor, so a refused actor cannot fill the event log. The refusals held
    back are counted in a `role.denied_suppressed` event when the window ends.

Two administrators who each remove the other's `admin` at the same moment
leave one: the store counts and writes in one step. Its conformance tests
`two_administrators_cannot_take_each_other_away` and
`two_administrators_cannot_delete_each_other_away` run on SQLite and on
PostgreSQL. A provider's sign-in may take `admin` away from the only
administrator by a group; the administrator who holds the role directly is
left (`a_provider_that_drops_the_only_administrator_by_a_group_leaves_the_direct_one`).

## Token scopes (roles, AC6)

*   **A token's power** is what its scope covers and what its account holds
    at the time of use, never more than either. A role in a scope is stored
    by its key and read at each request.
*   **Making a token.** The maker's own scope must cover the new one
    (`token.scope_not_held`), and every permission of a new entry must be
    one the token's account holds. A refusal says the same for a space that
    is hidden and for one that does not exist.
*   **What it gives to others** is bounded by its scope as well as by its
    account: a new account, a role edit, a rule in a space, a password reset
    or a token for another account. Widening a reach, of a role or of an
    account that exists, takes a scope that covers the widened permissions
    in every space; a new account, which has no rules yet, takes its role's
    reach without this bound. A scope that does not cover both
    `space.access.manage` and what the role `viewer` holds cannot open a
    space to more people, whether by `PUT /access`, by a project file or by
    following a branch before the first deployment.
*   **A rebuild** deploys only where the scope covers `space.deploy`, and
    skips the other spaces it opens with that reason.
*   **A role that grows** makes every token that names it grow with it. The
    event `role.updated` names them, and the command line shows them before
    it asks. The API names the tokens of a role, also in the answer of a
    delete, only to who holds `server.tokens.manage`; anyone else sees a
    count. The events name them to who may read events.
*   **A deleted role** revokes the tokens that name it, in the same
    transaction, each with `token.revoked`. Another node learns it with the
    roles, within five seconds, and then reads those tokens again.
*   **A narrow read** shows what its permissions name and no more; a shown
    token names only spaces the asking credential may open.

## Uploaded programs (RS6)

What was read: who may put a finished program into service, what the Hub
checks of its file, and what is recorded. It was read by its author and by a
separate automated review, and not yet by a person; the specification's request
for a second reader is not met here.

**What this is not.** The Hub cannot know what an uploaded program contains or
does, and cannot tie it to any source. A program built from source is no safer
to run, but its source is in the bundle and the build can be repeated. The
sandbox protects the Hub, the host and other spaces in the same way in both
cases. It does not protect the space's own secrets and data from its own
program. The switch is no promise that the Hub runs no uploaded program: it is
about the setting `[runtime] binary` of `rust` and `script-rust`, and about an
operator's content type whose plan brings a program with `prebuilt_binary`. A
compiled file of the bundle can also be started, in the same sandbox, by a
script of another type, by a `rust` or `script-rust` program that the Hub built
from source, and by the command of an operator's type that does not use
`prebuilt_binary`. No check of this section sees that file, and no event names
it.

*   **One gate** is asked before anything of the program is read:
    `may_put_in_service`. It asks the operator's switch
    `rust.allow_binary`, then the credential of the request, then the account,
    whose roles must give it `space.deploy` and `space.deploy_binary` in the
    space at that moment. An answer that cannot be had refuses. The refusal is
    `binary.not_allowed` and says which of them it is.
*   **Who is asked** depends on the act:

    | Act | The account | The credential |
    | --- | --- | --- |
    | A deployment by request | Who asks, at the request and again when the plan is made | The one of the request |
    | A rollback | Who asks, at the request and again when it is carried out | The one of the request |
    | A rebuild, a move to another backend | Who started it, not the owner: at the start, at the turn of the space and in the plan | The one that started it, asked at the start only, because it is not kept |
    | Following a branch | Who set the source, at every push | None: there is no request |

*   **What goes on.** A restart, a new instance and a change of settings or
    secrets do not put a program into service and are not asked about. So a
    space goes on when the switch is turned off or its owner loses the
    permission. `openseat admin binaries` lists these spaces.
*   **What is checked.** The Hub reads the headers of the file, with bounds,
    and never runs it: a whole ELF program of 64 bits for the architecture of
    the server, the loader of glibc or none, the glibc version it needs, and
    that each library it names is there. What the loader would read from
    another place than the one the headers name is refused. The test
    `a_real_program_is_shown_with_all_its_loader_loads_or_refused` starts such
    files under the machine's own kernel and loader.
*   **What runs is what was checked.** The SHA-256 is stored with the version.
    The file is hashed again while it is copied into the environment, and the
    copy, which only the Hub can change, is checked once more. The first word
    of the command must be that copy, `{env}/bin/<name>`. A version whose plan
    has no result of the check is not started.
*   **What is not checked.** Only the program's own file is. Libraries or
    other files that it loads from its bundle, for example through
    `LD_PRELOAD` in `[launch] env`, are not. Nor is another program that it
    starts, from its bundle or downloaded while it runs. So the recorded
    SHA-256 names the program that was started, not everything that runs. All
    of it runs with the same rights as the program, so it gives its publisher
    nothing more.
*   **What is recorded.** `binary.deployed` and `binary.activated` (a rollback)
    name the version, the SHA-256, the size, the architecture, the linking, the
    glibc version, the account and the address of the request. Following and a
    rebuild have no address. `binary.refused` has the code, at most once a
    minute for each account.
*   **In a cluster** no uploaded program is deployed or rolled back to, and no
    role or token entry with `space.deploy_binary` is made, while a node is
    alive whose release does not know them. The table `[rust]` must be alike on
    every node, unless it is the default.

The tests on the `systemd` backend (`host_rust.rs`, `e2e_systemd_rust.rs`) run
in CI on Ubuntu 24.04, and in containers of Debian 13 and Rocky Linux 9.

## A Rust build: what it may reach

A build runs code of the publisher and of every crate: build scripts and
procedural macros. On a `systemd` backend a build is two units of the
helper's, one after the other. The commands are the helper's.

| | Fetch | Compile |
| --- | --- | --- |
| Command | `cargo fetch --locked` | `cargo build --frozen`, then a copy of the program into the environment |
| Code of the project or of a crate | None | Yes |
| Network | The build's proxy only, which allows the hosts of `repositories.allowed_hosts` | None: an empty namespace, no relay, no proxy variable |
| Token of a private registry | Yes, as a systemd credential | None |

*   **The compile may read** the copied source, the crates, the toolchain and
    `/usr`, and may write its own scratch directory and environment, within
    `[builds.rust]`. It finds nothing of the Hub's directories, of `/etc/openseat`,
    of the space's secrets and data, or of another build.
*   **Cargo's configuration is the Hub's.** A `.cargo/` directory of the bundle
    is not copied, and the variables that change what Cargo or the compiler runs
    are removed from both units.
*   **This protects the server, not the program.** What a hostile crate puts
    into the program runs later, with the secrets and the data of the space.
*   **On the `process` backend none of this holds.** Both steps run as the
    Hub's user with the network of the host. The compile is only told
    `--frozen`, so that Cargo itself fetches nothing.

The test `rust_hostile_finds_nothing_of_the_hub_and_reaches_nothing` tries
these from a build script and from a macro.

## Galaxies: who may give what (galaxies, GX1)

What was read: the rules of [galaxies](./galaxies.md) that stop an account
from getting, or giving, more than it holds. They were read by their author
and by automated reviews, not by a person who did not write them; the
specification's request for a second reader is not met here.

*   **What the giver holds is counted from the galaxy itself.** Whoever gives,
    changes or takes a galaxy role must hold each galaxy permission of the
    role, and each permission it gives in the spaces. The second part is
    compared with what the giver's own galaxy roles give within the giver's
    reach and what the giver holds in every space, not with the spaces that
    exist. Otherwise an empty galaxy would refuse nobody, and the role would
    count for the spaces made later. Tests:
    `an_empty_galaxy_gives_no_more_power_than_a_full_one`,
    `what_a_galaxy_role_is_given_by`, `only_an_owner_makes_owners`.
*   **A galaxy role is widened by an administrator only.** A role counts in
    every galaxy of the Hub, so a change of it reaches galaxies that the
    account changing it is no member of. Making a role that gives more than
    `galaxy.open`, or changing one so that somebody who has it may hold more,
    needs the server role `admin` in full. `server.roles.manage` alone makes
    a role that gives `galaxy.open`, narrows one and deletes one. Tests:
    `widening_a_galaxy_role_needs_admin`,
    `a_smaller_space_role_of_a_galaxy_role_needs_admin`,
    `a_wider_reach_wakes_nothing_the_token_does_not_cover`.
*   **A group is no way around it.** Adding an account to a group, or removing
    one, needs what giving the galaxy role of the group needs, in each galaxy
    the group is a member of. Tests: `a_member_group_is_a_way_into_the_galaxy`,
    `a_member_group_is_changed_by_who_holds_its_role`.
*   **A rule that sleeps counts when it wakes.** A rule that is bound to a
    galaxy gives nothing to who is no member. Whoever makes an account a member
    again must hold what such rules give it. Test:
    `becoming_a_member_wakes_no_rule_the_actor_does_not_hold`.
*   **The reach of the server role is the limit.** A server `viewer` with the
    galaxy role `admin` reads the galaxy and changes nothing. Whoever takes
    over the sign-in of such an account must also hold what its reach holds
    back now. Tests: `what_each_galaxy_role_gives`,
    `what_a_targets_reach_holds_back_in_a_galaxy_counts`.
*   **Linking an identity.** A sign-in puts the account into the groups of the
    provider's `group_map`, and only the provider knows which. So whoever links
    must be able to give what each of them gives, for the own account too.
    Before, an account with `server.users.manage` could get a role it did not
    hold in this way. What a group is given after the link is not checked
    against it: the provider hands that out. Tests:
    `linking_an_identity_is_no_way_up_through_the_providers_groups`,
    `an_unlinked_account_leaves_the_providers_groups`.
*   **The last owner.** The store counts the enabled accounts that hold `owner`
    directly and writes in one step, so two changes at one moment do not remove
    both. An administrator may disable or delete the last one; the galaxy is
    then listed until it has an owner. Tests: `the_last_direct_owner_stays`,
    `a_galaxy_that_loses_its_last_owner_is_named`.
*   **Names.** Who may not open a galaxy is told that there is none. One answer
    tells otherwise, by design: a name for a space that begins with a galaxy's
    name and `--` is refused, which says that the galaxy exists.
*   **An older node.** A node of the release before galaxies knows none of these
    rules. The Hub makes no galaxy while one is in the cluster, but does not
    keep one from starting later. The guard is the
    [upgrade guide](./upgrade.md#galaxies-in-a-cluster).

## Galaxies: spaces that a galaxy owns (galaxies, GX2)

What was read: who gets power over a space that has no person as its owner,
what a move takes along and ends, and whose accounts the code may use. It was
read by its author and by automated reviews, not by a person who did not
write it.

*   **A person who leaves takes nothing along.** The rule that the maker of a
    space gets counts only while the account is a member of the galaxy, and
    saving the access list keeps it so. The application goes on serving and
    the schedule goes on firing. Tests:
    `a_team_keeps_its_spaces_when_people_leave`,
    `a_bound_rule_counts_only_for_a_member`,
    `saving_the_access_list_keeps_a_rule_bound`.
*   **A rule does not make an owner.** Only the account that owns a space, or
    a full administrator, moves it into a galaxy. Whoever moves or offers a
    space must hold every permission in it, for the next owner gets them all.
    Tests: `who_may_move_a_space`, `a_move_gives_no_more_than_its_actor_holds`.
*   **An offer is as good as its maker.** When it is read and when it is
    accepted, the Hub asks whether the account that made it may still make it.
    It ends when the account is removed from the galaxy. To anyone but the
    account it is made to, there is no offer. Tests:
    `an_offer_stands_while_its_maker_may_make_it`,
    `an_offer_is_seen_by_its_account_alone`,
    `the_maker_is_removed_while_the_offer_is_stored_or_accepted`.
*   **A move ends what was given to the former owner.** In one transaction:
    the viewers' agreements, the owner's approval, the sessions at the space,
    the notification, and the space's access to its own state. A deployment
    that was allowed before the move does not count after it. Tests:
    `a_space_that_moved_asks_its_viewers_again`,
    `a_space_moves_into_a_galaxy`,
    `a_deployment_allowed_under_the_former_owner_ends_before_it_begins`,
    `the_proxy_decides_on_the_new_owner_after_a_move`.
*   **No owner's token.** A galaxy has no account at a service. No integration
    is attached as the owner's, a space with one cannot move in, and a job of
    a galaxy is told `integration.not_attached`, also when it moves while the
    service makes the token. Tests: `a_galaxys_space_gets_no_owners_token`,
    `the_owners_personal_acts_on_a_galaxys_space`.
*   **A viewer agrees to those who control the code.** The consent page names
    the galaxy and lists who may deploy or change the settings or the secrets:
    by galaxy role, by group and by rule, and how many administrators the Hub
    has. A change of the members, of a role that is held there, or of the space
    role that it gives ends the agreement. It is compared when the viewer
    agrees, when a token is asked for, and once more before the token leaves
    the Hub. Tests: `a_grant_ends_when_the_galaxys_control_changes`,
    `a_grant_ends_when_a_space_role_gives_more_in_the_galaxy`,
    `what_ends_a_grant_while_its_token_is_made_keeps_the_token`,
    `a_form_without_the_controllers_is_no_agreement`.

Known limits:

*   **The members of a group** (DL-11). When only the members of a group
    change, no viewer is asked again, also when the group is a member of the
    galaxy. So a person whom the viewer never heard of can control code that
    uses the viewer's account. The page names the groups and says this.
    Whoever adds the account must hold what the group's galaxy role gives, and
    the event log has it. The members that a sign-in provider sets are its own
    decision. Give accounts, not groups, a role in a galaxy whose viewers must
    know everyone.
*   **The rules of the space.** A new rule does not ask the viewers again, on a
    galaxy's space as on a person's. Whoever adds it holds what it gives.
*   **An older node.** A node of the release before galaxies gives no token to a
    galaxy's space and does not serve it. But it does not check who may change a
    group that is a member of a galaxy, nor keep a galaxy's names. The Hub makes
    no galaxy and moves no space into one while such a node is alive; it does
    not keep one from starting later. The guard is the
    [upgrade guide](./upgrade.md#galaxies-in-a-cluster).
*   **An offer made again between the question and the yes.** `openseat spaces
    accept` shows how much comes with the space and asks. The yes names the
    space and not the offer that was shown. So the galaxy can add a secret, a
    rule or an integration in between, or withdraw the offer and make another.
    The account gets what is there when it accepts, and is told the names
    then. Nothing of the account's own is given to the galaxy by this, but a
    rule that stays lets its holder into the space: look at the rules first.
*   **What the galaxy's people know stays known.** After a move, the values of
    secrets that a former member set are the same as before.

## Galaxies: volumes (galaxies, GX3)

What was read: who reaches the files of a volume, what the helper does as root
for it, and what a program can do to its quota. It was read by its author and
by automated reviews, not by a person who did not write it. This is about the
`systemd` kind; `process` separates nothing.

*   **The group is the only key.** A volume is a directory of root's with mode
    2770 and a group of its own. Only a unit that mounts it gets that group,
    and only that unit has it below `/mnt`. A space's user without the group
    does not open it from outside its unit either, also with the directories
    above open. Tests: `another_space_cannot_reach_the_volume`,
    `no_user_of_a_space_opens_a_volume_outside_its_unit`,
    `the_systemd_backend_passes_the_conformance_suite`.
*   **The directory that was checked is the one that is mounted.** The helper
    follows no link on the way, and the first program of the unit compares the
    directory it finds with the one the helper opened. Tests:
    `a_volume_bind_swapped_before_the_start_is_refused`,
    `no_link_on_the_way_to_the_volumes_is_followed`.
*   **Read-only is the mount's.** The unit cannot mount again or unmount.
    Test: `a_read_only_volume_is_read_only`. A socket or a named pipe in the
    volume still joins a reader and a writer.
*   **The writer is one.** A space that lost its mount counts as a writer until
    nothing of it runs. Tests: `a_run_keeps_its_mount_while_the_mounts_change`,
    `one_space_writes_and_another_reads`.
*   **A program cannot leave its quota.** The quota counts by the project of a
    file, which its owner may change. A filter refuses the calls in every unit
    and in what it starts. A unit of a helper before the filter holds a start
    with an enforced quota of the same space back, and is named in the log.
    Tests: `a_program_cannot_change_the_project_of_its_files`,
    `an_application_cannot_change_the_project_of_its_files`,
    `a_starting_unit_cannot_be_taken_over_by_a_program_of_its_space`,
    `a_unit_of_an_earlier_helper_holds_a_hard_quota_back`.
*   **The groups come back before a dynamic user can have them.** Tests:
    `the_early_unit_writes_the_accounts_before_a_dynamic_user_can_start`,
    `the_volume_is_there_after_a_reboot`.

Not run: a real reboot; a write past an enforced quota on ext4 and XFS, whose
tests fail on a kernel without project quotas; an upgrade from a package
before the filter with instances running.

## Opening files of a tree somebody else wrote, without `openat2` (2026-12-28)

The hand-over of a run's output (the helper, as root), the output served to
viewers and the look for a sandbox's C library (both the Hub) opened files
with `openat2` and its resolve flags. systemd answers that call with ENOSYS
in every unit with `RestrictSUIDSGID=yes`, which all packaged services have,
so none of the three worked in an installed Hub. They failed closed: nothing
was handed over or served that should not have been. The host tests did not
show it, because `scripts/host-tests.sh` starts the helper as a plain root
unit and the Hub as a plain process, and `tests/e2e/install.sh`, which starts
the packaged units, deployed no space with an output.

The setting stays. The code now has one way, `openseat_shim::beneath`, which
runs everywhere, so that what the tests run is what an installed Hub runs:

| Flag of `openat2` | Now |
|---|---|
| `RESOLVE_BENEATH` | One plain name at a time (no `/`, `.`, `..`, empty name) in a directory that is held open. |
| `RESOLVE_NO_SYMLINKS`, `RESOLVE_NO_MAGICLINKS` | The entry is held with `O_PATH \| O_NOFOLLOW` and refused when it is a link. |
| `RESOLVE_NO_XDEV` | The mount id of the held entry (`statx`, `STATX_MNT_ID`) must be its directory's; a bind mount of the same file system differs too. A kernel that does not say the id is an error. |
| `RESOLVE_IN_ROOT` (the C library) | Links are followed in the program, name by name, at most 40 and at most 128 directories deep. `..` is the directory before, held open, and is never asked of the kernel. No link in a `/proc` is followed. Mounts are entered, as before. |

The held entry is then opened through `/proc/self/fd/<n>`, and only if it is
a regular file or a directory. This is what to check in it:

*   **Swapped names.** The run's user can change its tree at any moment.
    After the hold no name is asked for again: what was judged is what is
    opened. The type of a file does not change, and a held descriptor pins
    its mount, so the id is not used again for another.
*   **Pipes and devices.** They are never opened, not even with
    `O_NONBLOCK`. `openat2` opened them, and the caller refused them after.
*   **Rights.** `O_PATH` gives no right to read. The opening through `/proc`
    checks the file's rights at that moment.
*   **A lease** of the run's user on its own file makes the opening fail at
    once (`O_NONBLOCK`), and the output is refused.
*   The owner, the number of links and the set-id bits are checked by the
    helper on the open file, as before.

The new files of a copy are made with `openat` and `O_CREAT | O_EXCL |
O_NOFOLLOW` in a directory of root's that no other user can enter.

A refusal of the system (no `/proc`, too many open files, no permission) is
an error with its cause in the log, not "not found". Two places still ask for
`openat2` first and have another way: `podman/transfer.rs`, whose other way
an installed Hub always takes, and the shim's probe. A test of
`crates/openseat-helper/tests/packaging.rs` fails when a further file calls it.

Not run: the host test in the packaged helper's sandbox (`host_systemd.rs`)
and the published page of `tests/e2e/install.sh`, which need a booted
systemd. The other tests give `openat2` the same answer with a seccomp filter.

## The helper and the cache of Rust builds (protocol 11, 2027-01-02)

A Rust build with a cache uses crates and a `target/` directory that the Hub
kept. Without a cache the requests and the units are as before, and a test pins
them.

### What a request can choose

Three operations are new: `collect_crates`, `take_target` and `keep_target`. They
carry a build's id, a space's id and a slot, which is 64 lower-case hexadecimal
characters and nothing else. `start_build` has a new word for a Rust build that
says which of the two fixed places below the unit has. No request carries a
path. The helper makes each path from its own configuration.

### Two fixed places in the unit

Cargo compiles everything again when the path of a directory changed. So the
unit of a cached build sees its scratch directory at `/openseat-build/scratch`,
in place of its path on the host, and the crates that the Hub unpacked for it at
`/openseat-build/crates`, read-only. They are two binds, and the rest of the
sandbox is the same, which a test compares.

*   The source of each is opened first without following a link. The crates'
    directory, and each one above it in the cache, must belong to the Hub's user,
    with no mount on the way. systemd mounts by name later, so the first program
    of every command compares what it finds at both places with the numbers the
    helper read, as it does for the other directories.
*   Nothing else of the data directory is shown: the cache's own directories are
    the Hub's user's alone (mode 0700).
*   A unit is refused when another of its directories is in or around
    `/openseat-build`.
*   As before, `/proc/self/mountinfo` names where a mount comes from. That now
    includes the crates' directory, whose name holds the build's own id.

### Crates

`collect_crates` copies the archives that the fetch phase downloaded to a
directory of the Hub's user. It runs while no unit of the build does. It opens
directories by handle, and takes a file only when it is a regular one of the
build's user with one name. It copies 5,000 files, 200 MiB each and 2 GiB in all
at most, and gives each a number for a name. A file that is mostly holes is left
out. The helper does not judge what is in
them: the Hub compares their checksums with the lockfile.

It does so twice: before an archive goes into the store, and again at every use,
while it unpacks the archive for a build. One that changed on the disk in between
is removed and fetched again. So an archive that a build of one space brought is
safe for another: it is what the registry serves for that checksum, or it is not
used.

### `target/`

What a build leaves in `target/` is the output of hostile code, and a later build
runs it. The helper never does, and neither does the Hub. It is kept for a slot
below its space's directory, and a later build gets it only through that space's
id and that slot, which the Hub derives.

*   `take_target` works before the build's directory is given to a build. It
    renames the kept directory, which must be the Hub's user's, over the empty one
    in the scratch directory. So one build has it, never two.
*   `keep_target` works after the unit has ended. Everything must belong to the
    build's user. A file with a set-user-id bit, a socket, a pipe, a device or a
    mount is refused, as is a tree that is larger than `[builds.rust] disk` or has
    more than 500,000 entries. Cargo gives the program a second name by a hard
    link. Changing the owner of such a file would change one outside the tree, so
    it is copied, and the other name keeps the file.
*   A copy cannot fill the disk. A file to be copied is refused when it is mostly
    holes, and a copy leaves free what the watch of a build keeps free.
*   A tree may be 127 directories deep, one less than `prepare_build` accepts, so
    what is kept can always be given to the next build. Of one directory no more
    names are read than the tree may still have entries. `prepare_build` accepts
    2,000,000.
*   A directory that is refused stays in the scratch directory and is removed with
    it. It is renamed to its slot only when all of it is the Hub's user's.

Requests about one build wait for each other. A copy of a large directory holds
no lock of the other builds, and neither does `prepare_build` while it gives the
files to the build's user. The user is chosen under the lock, and the directory of
the environment, which is made in the same step, keeps the id from everyone else.
The build's own directory stays the Hub's until the end, so the user cannot reach
what is his already. Then, under the lock again, the helper looks whether that
environment is still the one it made, and gives the directory only then.
`finish_build` and `remove_build` hold the lock for as long as before.

The helper ends the work on a build's files after five minutes, and the Hub waits
ten. A directory that could not be kept fails no build.

A taken-over Hub can hand a `target/` to a build of another space. It owns the
bundles and the kept directories and could do so without the helper.

### Which build gets which `target/`

What a build leaves in `target/` cannot be checked like an archive. Hostile code
in a project or in one of its crates can change it, so that a later build makes
another program than its source says. What that reaches:

*   the later builds of the same person in the same space, and the program that
    the space then serves. Who can put code into a build there can deploy any
    program there already; the difference is that it stays after the code is gone
    from the source, until the cache is cleared;
*   no other person, also in the same space, no other space, and nothing of the
    Hub or the helper, which run nothing of it;
*   no deployment that runs without a person: following a Git source, a token
    made for a program and a rebuild have no `target/`, because nobody looks at
    what they build. `openseat deploy --clean-build` has none either.

The Hub names the slot: the generation of the space's cache in 16 digits, and 48
digits of a SHA-256 over the strategy, the scope (the person), the same
generation, the toolchain with all that `rustc -vV` says,
the platform with its C library, the profile, the features and the digest of the
vendored crates. The space is the one that the build is for, and nothing of a
bundle names it. A build of nobody in particular has no slot.

*   A `target/` is kept after a compile with the crates it was asked to use that
    Cargo ended itself: with success, or with an error (status 101) when every
    crate that the log names as failed is one that the project itself holds, so
    that a typing error does not cost everything that was compiled. Any other
    build loses the one it took.
*   Another crate that fails may fail for the directory: a build script that
    writes into its own source is not run again, and the next build has that
    source anew. A build that took a directory and ends so is made once more
    without the cache.
*   The log is written by hostile code too. A line forged there can cost the
    directory or one more build, or keep a directory that makes the later
    builds of the same person in the same space fail, until the cache is cleared.
    Nobody else gets it.
*   Right before it is kept, the Hub asks whether the generation is still the
    space's. So a clearing during a build wins. No answer within ten seconds, and
    nobody to ask, are "no".
*   A clearing between that question and the move can leave a directory of an old
    generation. No build asks for it again, and the hourly clean-up removes it.
*   A build that may have failed for its cache is made once more without it. The
    reasons are the disk limit, a full disk, a failed fetch for the store, a
    taken directory that could not be given to the build, the case above, and a
    compile whose log says that a file system is read-only or a permission was
    denied. A hostile project can cause that second try, in the time that one
    build has.

### The program is the build's own

Cargo takes a crate of the project as compiled when its files are not newer than
what `target/` notes. A build copies its project before it takes the directory. If
another one compiled in between, or on a node whose clock is ahead, Cargo would
give that one's program for this build's. So after a directory was taken, and
before anything is given to the build's user, the Hub looks at the time of
everything in it, by handles and following no link. It gives every file and
directory of the project one time that is later than all of them and than now.

*   A directory with a time more than a day ahead is not used. The same holds when
    a time cannot be read or set. The build then starts with an empty one.
*   For a crate with a build script that names no files, Cargo asks whether the
    newest time is the same as at the last build, not whether it is later. Such a
    script runs again in any case: `build.rs` is newer than what was compiled of it.
*   Crates in the project by a path, and the files a build script names
    (`rerun-if-changed`), are files of the project and get the time too.
*   Vendored crates keep their one fixed time: their digest is in the slot. The
    crates of a registry are known by their checksums, and a git source by its
    commit, which is in the path of its files.
*   Not covered: a build script that names a file of the host, such as a library
    in `/usr`. Cargo sees a change of it only when its time is later.

### Whose builds, clearing, and what is removed

*   The person is the account of a request with a session or with a token of
    `openseat login`, also one that a browser approved whose own sign-in proved no
    time. That mark of a token (`interactive`) gives no right: what needs a fresh
    sign-in asks for its time, which such a token has not. A token made for a program, following a Git source and a rebuild are
    nobody, and so is `--clean-build`. A member of a space never gets what
    another member compiled, whatever their roles, also in a galaxy.
*   Clearing (`POST /api/v1/spaces/{name}/cache/clear`) needs `space.deploy` in the
    space. It raises the generation first and removes the directories after that;
    when the first fails, nothing is removed. A build that runs is not stopped, and
    its version may go live: the answer, the command and the review say so. The event `cache.cleared` has the
    generation and the bytes, and no path.
*   The way out of a `target/` that fails every build is the same. A build that
    had taken one and failed says so in its log and in its error, with the two
    commands.
*   The hourly clean-up removes what builds left that no longer run, on any node:
    a build is running while a note names it and the database has the note's tree
    as claimed. Only directories that are an hour old are looked at. When such a
    note cannot be read, no build's directory is removed in that hour. It also
    removes what an earlier generation or a deleted space left.
*   What is removed is renamed into a directory of its own first, so a build
    takes a whole directory or none. Nothing that is measured or removed follows a
    link.

### What was seen on a booted systemd

The host tests in `crates/openseat-exec/tests/host_rust.rs` ran with systemd 255
in namespaces of a machine without the controllers `memory`, `pids` and `cpu`:
the second build compiled the project alone, also with a `target/` whose times were
ahead, a file left in `target/` was found
by the same person in the same space and generation and by nobody else, and the
token of a registry reached the fetch and not the compile. In the unit `/`,
`/openseat-build` and the crates could not be written. Not seen: a limit of the
disk or of memory on a cached build.

## The helper's units of an Elixir build (protocol 10, 2026-12-31)

An Elixir build is two requests `start_build` with the procedure
`elixir_mix`, one for each phase. The commands are the helper's; a request
adds a release and a task at most.

### What a request can choose

*   **The toolchain**, among those the helper's own configuration lists.
    Elixir's directory, Erlang's and `mix_home` must together be one entry of
    `[[interpreters.elixir]]`. The request names real places and an entry may
    be a link, so the helper opens the entry, following links, reads its real
    place from the open handle, and compares that. It then opens the
    directory without following a link and checks that `bin/elixir` and
    `bin/erl` there are the very files it opened. Each directory is refused
    near the root of the host and where it meets the data directory, the
    runtime directory, the volumes or the keys, by its path and by its device
    and inode. systemd mounts by name, later. So the first program of
    every command compares the mounted directories with the numbers the
    helper read, as for every other directory of a unit: a name that changes
    in between ends the unit before anything of the build runs.
*   **`release`** (`[a-z][a-z0-9_]{0,63}`) and **`assets`**
    (`[a-z][a-z0-9_.]{0,63}`). The helper checks both itself. Neither can be
    an option, a path or a second task.
*   **No variable.** The request has no field for one.

### The two units

| | Fetch | Compile |
| --- | --- | --- |
| Commands | The relay, and in it `openseat-mix fetch` | `mix deps.compile`, `mix compile`, the assets if asked for, `mix release`, `openseat-mix finish` |
| Code of the project or of a package | None | Yes |
| Toolchain | Not mounted | Read-only |
| Network | A namespace of its own; the relay leads to the build's proxy | A namespace of its own with its loopback; no relay, no proxy variable, no proxy directory |
| Socket families | Every build's | `AF_UNIX`, `AF_INET` |

Mix opens TCP sockets on `127.0.0.1` and does not compile without them. That
is why this compile unit has `AF_INET` and `IPAddressAllow=127.0.0.0/8`,
which Rust's has not. Rust's unit is unchanged, and a test pins it.

A toolchain in `/usr`, from a distribution's packages, can be read in the
fetch phase too, because every unit sees `/usr`. Nothing starts it there.

### Variables

A unit's variables come from the helper's list and from systemd's manager
(`DefaultEnvironment=`, `systemctl set-environment`). Both units remove, with
`UnsetEnvironment=`, the names that could change what a command starts or
reads: those of the loader, of `erl` (`ERL_FLAGS` and its relatives,
`ERL_LIBS`), of Elixir and Mix (`ELIXIR_ERL_OPTIONS`, `MIX_EXS`,
`MIX_ARCHIVES`, `MIX_PATH`), of Hex and of Rebar. `ERL_OTP<number>_FLAGS`
is removed for the releases 24 to 40, since systemd takes no pattern.

The compile unit sets `MIX_ENV`, `MIX_HOME`, `HEX_HOME`, `HEX_OFFLINE` and
`PATH`, and no other variable of Mix or Erlang. The project's code runs there
and can set what it likes for programs it starts itself. The next command
begins with the unit's variables again.

The one value from outside is `SSL_CERT_FILE` (with `UV_NATIVE_TLS` and
`UV_SYSTEM_CERTS`, which nothing here reads): the operator sets it for the
helper, and every build unit gets it.

### Processes a command leaves behind

systemd starts the next command of a unit when the first process of the one
before has ended. It does not end what that one left running: tried with
systemd 255, a process that `mix compile` had started in a session of its own
still wrote files during the assets command. It could have changed the
release while `openseat-mix finish` looked at it.

So `watch-disk`, which runs each command, is the reaper of all its
descendants for an Elixir build. When the command has ended it kills
whatever is left and waits until it has no child, and only then ends itself.
In the same trial the process was gone. If the children cannot be listed the
command fails.

What was left can write until it is ended, and a program that starts others
faster than they are killed can put that off. So the watch goes on measuring
meanwhile, every 15 seconds, and once more when nothing is left. Over the
limit of `[builds.elixir] disk`, or with too little free space, it ends with
the status that says so, as while a command runs, and no later command starts.
Before that it kills for one more second what it still finds. The end of the
unit does the rest: systemd ends every process of the control group
(`KillMode=control-group`), those that ignore `SIGTERM` after two seconds.
That was tried with systemd 255 and the unit's properties, with a process in a
session of its own that ignores `SIGTERM`, under a watch that kills nothing:
the process was gone and the next command had not run.

The limit stays a soft one: between two measures, and in the seconds of the
stop, a build can write more than it may.

While the command runs, the watch also takes the end of every process that
lost its parent. As zombies they would count against the unit's process limit.

The project's code runs as the same user, as a descendant of the watch, but it
cannot trace the watch or write into its memory:

*   The first statement of the watch, before it starts the command, makes it
    not dumpable (`project_filter::out_of_reach`). The kernel then gives its
    files in `/proc`, `mem` among them, to root, and refuses `ptrace` and
    `process_vm_writev` to its own user.
*   Before that statement no process of the project is alive to try it: the
    watch of the command before has ended them all. The mode of the installed
    program, root's 0711, protects it too: the kernel makes a process not
    dumpable when its user may not read the program it runs. The helper
    insists on that mode only for a volume with a hard quota
    (`project_filter::readable_by_others`), not for a build.

A test tries `/proc/$PPID/mem` and `/proc/$PPID/environ` from a command under
`watch-disk elixir-1`.

What the project's code can do is signal the watch. That ends the unit as
failed, with `SIGTERM` as with `SIGKILL` (both tried), and no later command
starts.

Builds of the other kinds have no such reaper. Rust's second command,
the copy of the program, can therefore still run beside a process that a
build script left.

### Not tested

*   The trial ran the packaged paths, the helper as a plain root unit and both
    units under systemd 255 booted in namespaces, with Elixir 1.18 and Erlang
    27 and a project with nine packages. CPU, memory and process limits are
    not enforced there, and the packaged unit file of the helper was not used.

### Tested through the Hub

`host_elixir.rs` of `openseat-exec` builds through the real helper. A hostile
project tries, in three commands of the compile, listeners of the host on TCP
and on Unix sockets, the helper's socket, the place of the build's proxy, an
address outside, and files of the Hub, of another space and of another build.
The test reaches each itself (but the address outside and the ended proxy),
the project reaches none, and it does reach a listener of its own. Another
project leaves a process that has written more than the limit, in a command
that ends well: the build ends with `restore.disk_limit`.

The status of the compile unit names the command that failed. The project's
code can end the unit with another command's status, for example by leaving the
wrong files for the last one: this chooses the words of a message and nothing
else. A status that is no command's gives a message that blames none.

### The migration of a database

The function that `migrate` names is the publisher's code, and the Hub starts
it as a run of the space: with the user, the sandbox, the network rule, the
variables, the secrets and the data directory of an instance, and without
`OPENSEAT_SOCKET`. It can do what an instance of the space can. Its output goes
to the deployment's log, so what it prints of a secret stands there.

## An Elixir build on the `process` backend (2026-12-31)

`process` has no sandbox: a build runs as the Hub's user and can read what the
Hub reads. This part adds no protection to that. What to check:

*   **Two phases.** `openseat-mix fetch` is the only command while the build's
    proxy is open. The `PATH` of that phase has neither Elixir nor Erlang. The
    proxy has stopped before the first `mix` starts; the test
    `no_project_code_runs_before_the_network_is_closed` looks at both.
*   **No proxy is not no network.** On `process` the project's code can open
    connections of its own in the compile phase. Only the sandbox of a
    `systemd` backend prevents that.
*   **Variables.** Nothing is inherited. Of the operator's variables, those
    that would change what Mix, Erlang, `git` or a shell runs are left out
    (`extra_env_allowed` in `env/elixir_mix.rs`).
*   **What the log says is not trusted.** The project's code writes to it. A
    line of `openseat-mix` is read as an error in its own two steps alone, and
    its code must be one of a fixed list. The other messages choose words, and
    never an error code.
*   **What is left running.** Erlang starts each program in a session of its
    own, so the end of the process group does not reach it. The Hub also ends
    every process of its user that was started with the `HOME` of this build.
    A process that changes its `HOME` escapes this: it keeps things tidy and
    stops no hostile build.
*   **The asset tools** are compared with their planned SHA-256 while they are
    copied.
