# Galaxies

A **galaxy** is a group of spaces that belongs to a team, not to a person.
The galaxy owns its spaces. Its members manage them, and a person who leaves
takes no space along.

Galaxies are optional. An upgrade makes none and changes no space. A space is
in one galaxy or in none, and a galaxy holds spaces, never another galaxy.
An operator can [turn galaxies off](#turning-galaxies-off).

What works in this release: galaxies, their members and roles, and spaces that
a galaxy owns. The command line makes galaxies and manages their members
([`openseat galaxy`](./cli.md#openseat-galaxy)), makes spaces in them
([`openseat deploy --galaxy`](./cli.md#openseat-deploy)), moves spaces in
and out ([`openseat spaces`](./cli.md#openseat-spaces)) and manages
[volumes](#volumes), the storage that the spaces of a galaxy share
([`openseat galaxy volume`](./cli.md#openseat-galaxy-volume)). The same is
possible over the [HTTP API](./reference/http-routes.md#galaxies). The
[dashboard](./dashboard.md#galaxies) shows galaxies with their volumes, and
changes their members, their limits and the owner of a space.

In a cluster, upgrade every node before you use galaxies: see
[the upgrade guide](./upgrade.md#galaxies-in-a-cluster).

## Making a galaxy

An administrator makes a galaxy and names its first owner:

```bash
openseat login --admin
openseat galaxy create analytics --title "Analytics" --owner alice
```

The permission is `server.galaxies.create`. Of the roles that come with the
Hub only `admin` holds it; you can give it to another server role. Whoever
makes a galaxy for another account is not a member of it.

The name has 3 to 40 lower-case letters, digits and single hyphens, starts
with a letter and does not end with a hyphen. It never changes; the title and
the description do. These names are refused:

*   a name that another galaxy has;
*   a reserved name: those that no space may have either, and those of
    `reserved_names` in [`[galaxies]`](./configuration.md#galaxies);
*   a name such as `analytics` while the name or an alias of a space begins
    with `analytics--` (`conflict.address_taken`).

From then on no space and no alias takes a name that begins with
`analytics--`. A later release uses these names for the addresses of the
galaxy's spaces.

## Members and roles

A member is an account or a group. It has one galaxy role in the galaxy. An
account that is a member itself and through groups holds what all these roles
give together. A galaxy has at most 1,000 members; a group counts as one.

```bash
openseat galaxy members add analytics --group data-team --role publisher
openseat galaxy members role analytics --user bob --role admin
openseat galaxy members remove analytics --user bob
```

Four roles come with the Hub:

| Role | In the galaxy | In each of its spaces |
| --- | --- | --- |
| `member` | See the galaxy, its members and its spaces. | `viewer` |
| `publisher` | Also make a space in it, or move one in. | `viewer`; `collaborator` in a space that the person made or moved in |
| `admin` | Also manage the members, change the title and the description, read the events, and offer a space to an account. | `owner` |
| `owner` | Everything, also delete the galaxy when it is empty. | `owner` |

An administrator can make further roles, and change the permissions of
`member`, `publisher` and `admin`. A role counts in every galaxy, so a change
does too. The role `owner` never changes. `openseat admin roles list --kind
galaxy` lists the roles, and [Permissions](./reference/permissions.md#galaxy)
explains each permission.

**What a person may do in a space of the galaxy** is the sum of three: the
galaxy role, the rules of the space, and its visibility. A rule of the space
adds to the galaxy role and never takes from it. If some members must not see
a space, keep it out of the galaxy.

**Administrators of the Hub** may do everything in every galaxy without being
members. The permission `server.galaxies.manage` alone opens every galaxy and
sets its bounds; it opens no space.

### The server role is the limit

The server role of an account has a
[reach](./cli.md#openseat-admin): the most that the account may do in any
space. A galaxy role does not go beyond it:

*   In the galaxy's spaces the account holds only what its reach covers.
*   In the galaxy, the permissions that change something count only when the
    reach covers everything that the role gives in the spaces. Those that read
    count always.
*   To make a space or move one in, the reach must also cover the role
    `collaborator`.

So an account with the server role `viewer` that is made `admin` of a galaxy
still only looks: it sees the galaxy, its members and its events, and opens
the spaces as a viewer. Give the account the server role `publisher` if it is
to manage the galaxy.

### Who may give a role

You give, change and take away a galaxy role only if you hold all of it in
that galaxy: each of its galaxy permissions, and each permission it gives in
the spaces. What counts for the spaces is what your galaxy roles give you
there and what you hold in every space, not what you hold in one of them.
Otherwise the answer is
[`role.not_held`](./troubleshooting.md#rolenot_held). So only an owner of the
galaxy or an administrator of the Hub makes owners.

The same is asked when somebody becomes a member in another way:

*   An account is added to a group that is a member of a galaxy: this needs
    what giving the group's galaxy role needs.
*   An account becomes a member of a galaxy again, and a rule from before
    names it in a space: whoever adds it must hold what the rule gives.
*   An identity of a sign-in provider is linked to an account: this needs what
    the provider's groups give. See
    [sign-in.md](./sign-in.md#linking-needs-what-the-groups-give).

Only an administrator, signed in with `openseat login --admin`, may make a
galaxy role that gives more than `galaxy.open`, or change one so that its
holders may do more.

### The last owner

A galaxy keeps at least one account that is its owner itself, not through a
group, and that is not disabled. To take the role from the last one is refused
with [`galaxy.last_owner`](./troubleshooting.md#galaxylast_owner): make
another account an owner first.

An administrator may still disable or delete that account. The galaxy and its
spaces go on. The answer names the galaxies that are left without an owner,
the event `galaxy.ownerless` is recorded for each, and `openseat admin status`
lists them until an administrator gives each an owner:

```bash
openseat galaxy members add analytics --user carol --role owner
```

### When a change counts

On the node that made it, a change of a member counts at once. On the other
nodes it counts within `access.cache_ttl` (30 seconds by default). A change of
a role counts on every node within five seconds.

## The spaces of a galaxy

The owner of such a space is shown as `galaxy:analytics`. Its name is unique
on the whole Hub, as that of every space is. `openseat deploy`, `openseat logs`
and the other commands work on it as on any space, for whoever holds the
permission there. The program of the space gets the variables
`OPENSEAT_GALAXY` (the name) and `OPENSEAT_GALAXY_ID`.

`openseat login` gives a token with the words `read`, `deploy` and `run`,
which is enough for everything on this page that names no other token.
`deploy:<space>` and `run` give nothing in a galaxy, and no entry of a token's
scope names a permission of a galaxy.

### Making a space

```bash
openseat deploy --galaxy analytics
```

`--galaxy` says where a space is made that does not exist yet. A space that
is in the galaxy already is deployed to as always. One that is elsewhere is
refused before anything is uploaded: move it in first.

It needs `galaxy.spaces.create`. The maker gets the role `collaborator` in the
space, by a rule that counts only while the maker is a member of the galaxy.
The space is `private`, which still lets the members in by their galaxy role.
Only who will manage its access, such as an `admin` of the galaxy, can make it
with another visibility.

### Moving a space in

```bash
openseat spaces move sales-report --to-galaxy analytics
```

The command says what changes and asks first. The account that owns the space
does this, or an administrator, and needs
`galaxy.spaces.create` in the galaxy and every permission in the space. An
account that is `owner` by a rule cannot do it.

What stays: the name and the addresses, the active version, the secrets, the
rules, the Git source, the integrations and the
[mail settings](./mail.md#a-space-of-a-galaxy). What changes:

*   The galaxy owns the space. The account that owned it gets the role
    `collaborator`, for as long as it is a member of the galaxy.
*   Viewers who let the space use their account at an integration are asked
    again.
*   The space's notification is suspended, and its access to its own state
    (`self_access`) is off. Turn them on again if you want them.
*   Its instances are replaced, because they get the variables of the galaxy.
    The code is not deployed again.

An Elixir application also keeps the `SECRET_KEY_BASE` that the Hub made for
it, which signs its cookies. Who published to the space before may have read
it from the running application. Look at
[When somebody leaves](#when-somebody-leaves).

The move is refused while a deployment or another change of the space is under
way (`deploy.in_progress`), when the galaxy has as many spaces as it may have
(`galaxy.at_limit`), and while an integration uses the owner's own account
(`galaxy.owner_attachment`): detach that first.

### Moving a space out

This takes two steps, because the account that gets the space must agree.

1.  Someone with `galaxy.spaces.transfer` and every permission in the space,
    such as an `admin` of the galaxy, offers it. A space has one offer at a
    time; `offers --galaxy` lists those that still stand, and `withdraw`
    ends one.

    ```bash
    openseat spaces offer sales-report --to bob
    openseat spaces offers --galaxy analytics
    openseat spaces withdraw sales-report
    ```

2.  Bob sees the offer. It says how many secrets, integrations and rules
    stay with the space, and whether there is a Git source. Within seven days
    he accepts it or declines it. To accept it he needs the permission
    `server.spaces.create`. When he has accepted, the command names what
    stayed.

    ```bash
    openseat spaces offers
    openseat spaces accept sales-report
    openseat spaces decline sales-report
    ```

Bob then owns the space. The rules that counted for members of the galaxy end;
the other rules stay, so look at them, and at the mail settings, which the
command does not name. The rest is as when a space is moved
in: also the variables of the galaxy are gone from the program. Its mounts of
the galaxy's volumes end, and what is in the volumes stays in the galaxy. The
offer does not count while the account that made it may not make it any more,
and it ends when that account is removed from the galaxy.

The numbers in the offer are those of the moment when it is read. Until Bob
says yes, the galaxy can still change the space, or withdraw the offer and
make it again; he is not asked again. What the command names after he has
accepted is what he has.

The `SECRET_KEY_BASE` that the Hub made for an Elixir application stays too,
and neither the offer nor the command names it. A former publisher may know
it. Bob replaces it with a value of his own:
`openseat secrets set SECRET_KEY_BASE`.

### When somebody leaves

Remove the account from the galaxy, or from the group that is a member. Its
rights in the galaxy and in all its spaces end, also those of the rule it got
as the maker of a space. The spaces, their versions, schedules, secrets and
integrations stay, and go on without it. Four things need a look:

*   A space that [follows a Git
    source](./deploy-from-git.md#following-a-branch) uses the account that
    turned following on. When this account may not deploy any more, following
    stops, and the version that is active goes on. Somebody else sets the
    source again.
*   A rule that somebody wrote into a space for this account, or for a group
    it is in, does not end with the membership. `openseat access show` lists
    them.
*   The account may know the values of secrets that it set. Replace them if
    that matters.
*   Who could publish to the space of an Elixir application may know the
    `SECRET_KEY_BASE` that the Hub made for it, because the application can
    read it. With it one can sign cookies that the application accepts. It
    stays when the space gets another owner. `openseat secrets set
    SECRET_KEY_BASE` replaces it with a value of your own, of at least 64
    characters, and visitors sign in again. Keep that secret: without it the
    Hub's value [is used again](./content-types.md#elixir).

### What no person can do there

A galaxy is not a person and has no account at a service. So no integration is
attached to its space `as owner`, and the owner's approval does not exist
there ([`space.galaxy_owned`](./troubleshooting.md#spacegalaxy_owned)).

Integrations for viewers are attached by whoever may deploy to the space. A
viewer is asked before the space may use the viewer's account; the page says
who controls the code. The viewer is asked again when a member or a role of
the galaxy changes, but not when only the members of a group change, and not
when the space's own rules change. See
[In a galaxy's space](./hub-socket.md#in-a-galaxys-space).

A run that the space starts itself names no account. The mail entry `owner`
means the accounts that are owners of the galaxy themselves
([mail](./mail.md#a-space-of-a-galaxy)).

## Bounds

Each galaxy has bounds: how many spaces and volumes it may have, and how much
storage its volumes may have together. A new galaxy starts with those of
[`[galaxies.default_bounds]`](./configuration.md#galaxies): 100 spaces, 10
volumes and no storage. `openseat galaxy show` prints them.

Who holds `server.galaxies.manage` changes them:

```bash
openseat login --admin
openseat admin galaxies bounds analytics --max-spaces 200 --volume-quota 200GiB
```

A bound that is not named is kept. A lower bound takes nothing away: it
refuses what would be new
([`galaxy.at_limit`](./troubleshooting.md#galaxyat_limit)).

`galaxies.max` limits how many galaxies the Hub has.

## Volumes

A **volume** is a directory that spaces of one galaxy share. One space writes
to it, and others read. It belongs to the galaxy and stays when a space is
deployed again or deleted.

### What the operator sets first

A galaxy starts with no storage, so the first volume needs its bound:
`openseat admin galaxies bounds analytics --volume-quota 200GiB`. The backend
needs the following:

*   `systemd`: a range of group ids for volumes in
    [`isolation.volume_gids`](./configuration.md#isolation). Nothing else on
    the host may use an id of it. There is no default. It also needs a way to
    keep quotas: [`storage.project_ids`](./configuration.md#storage) on a file
    system with project quotas, or `storage.measured_quotas = true`
    ([Quotas](#quotas)).
*   `podman`: see [podman.md](./podman.md#volumes). A volume belongs to one
    `[[backends]]` entry of this kind, which `create` takes as `--backend`, and
    only spaces on that entry mount it; to any other the mount is refused with
    `volume.backend_mismatch`. The operator sets `storage.volumes_dir` to a
    directory outside the Hub's data directory, and runs the set-up of the
    backend again when the host has version 1 of it. The groups come from
    `volume_gids` of the entry, by default 61000 to 61999.
*   `process`: `storage.measured_quotas = true`, because this kind enforces no
    quota. It is for testing only and separates nothing: a program can write to
    a volume that is mounted read-only, and nothing is at `/mnt`
    ([Making and mounting one](#making-and-mounting-one)).
*   `kubernetes` has no volumes.

Give the volumes a file system of their own and name its directory in
[`storage.volumes_dir`](./configuration.md#storage). Without the key they are
in the Hub's data directory, and volumes that fill the disk then stop the Hub.
The quotas of all volumes together are at most the size of that file system
([`volume.no_room`](./troubleshooting.md#volumeno_room)). In a cluster the
directory is on the shared file system, at the same path on every node; a
node with other settings for volumes does not join.

`openseat-hub check` says under `volumes:` what is wrong and what to change.

### Setting up a host for `systemd`

The numbers are an example. Take ranges that nothing else on the host uses:
look at `getent group`, `/etc/subgid` and `isolation.uid_range`.

1.  Make a file system for the volumes and mount it with project quotas. For
    ext4, `/etc/fstab` then has a line such as

    ```text
    /dev/sdb1  /var/lib/openseat-volumes  ext4  defaults,prjquota  0  2
    ```

    Make an ext4 file system with
    `mkfs.ext4 -O project,quota -E quotatype=prjquota`. XFS needs only the
    option `prjquota`, and takes it when it is mounted, not on a remount.
    Install the package `quota`. For quotas that are only measured, neither
    the option nor `quota` is needed. The package `e2fsprogs` is needed for
    every volume on ext4 or XFS: before a program starts with a volume, the
    helper reads with `lsattr` whether the volume's quota is an enforced one.
    The package of the Hub depends on it.

2.  Give the directory to the Hub's user, with nobody else let in:

    ```bash
    sudo chown openseat:openseat /var/lib/openseat-volumes
    sudo chmod 0700 /var/lib/openseat-volumes
    ```

3.  Set in `/etc/openseat/hub.toml`:

    ```toml
    [isolation]
    volume_gids = [70000, 70999]

    [storage]
    volumes_dir = "/var/lib/openseat-volumes"
    project_ids = [500000, 500999]
    ```

    Each volume takes one group id and, with an enforced quota, one project
    id. With these ranges the host can have 1000 volumes.

4.  The units of the package may write to `/var/lib/openseat` alone, so a
    directory elsewhere needs two drop-ins. With
    `sudo systemctl edit openseat-helper.service`:

    ```ini
    [Unit]
    RequiresMountsFor=/var/lib/openseat-volumes

    [Service]
    ReadWritePaths=/var/lib/openseat-volumes
    ```

    `RequiresMountsFor` keeps the helper from working in the empty directory
    below a file system that is not mounted. With
    `sudo systemctl edit openseat-helper-accounts.service`:

    ```ini
    [Unit]
    ConditionDirectoryNotEmpty=|/var/lib/openseat-volumes/systemd

    [Service]
    ReadWritePaths=-/var/lib/openseat-volumes
    ```

    That unit writes the groups of the volumes again after a reboot, before
    another service can get one of their ids.

5.  Restart `openseat-helper.service` and `openseat-hub.service`, and read
    the lines under `volumes:` of `sudo -u openseat openseat-hub check`.

Do not move or narrow a range once there are volumes in it. A volume keeps
its group, and `check` names one whose group is outside.

### Making and mounting one

```bash
openseat galaxy volume create analytics shared --size 50GiB --kind systemd
openseat galaxy volume mount analytics shared ingest
openseat galaxy volume mount analytics shared board --read-only
openseat galaxy volume show analytics shared
```

For spaces on `podman`, name the backend too: `--kind podman --backend pod`.

Who holds `galaxy.volumes.manage` (`admin` and `owner`) makes a volume. To
mount it in a space, one needs that and `space.settings.edit` in the space.
Who may open the galaxy sees its volumes, and the names of the spaces that
mount them.

The volume is at `/mnt/shared`, or at the path you give below `/mnt`. A
volume whose name the Hub uses for itself there, such as `openseat`, needs a
path. The
variable `OPENSEAT_VOLUME_SHARED` holds the directory (for a volume
`raw-data`, `OPENSEAT_VOLUME_RAW_DATA`); a program that reads it
also works on the `process` kind, where nothing is at `/mnt`. A mount replaces
the instances of the space, which must have been deployed once. A run that
is going keeps the mounts it has. A volume is of one kind of backend, and only
spaces on that kind mount it.

### Files and their modes

On `systemd` each space is a user of its own, and the spaces share a volume by
its group. A new file gets that group and, unless the program says otherwise,
mode `0660`; a new directory gets `2770`. The program decides more:

*   A file with mode `0640` is read by the other spaces and changed by its
    owner alone.
*   A file with mode `0600` stays private. `show` counts such files as
    `unshared`.
*   A program cannot set the set-group-ID bit, which passes the group on to
    what is made in a directory. `chmod 750 <directory>` keeps the bit that is
    there, so it fails with "Operation not permitted" in a volume.
    `chmod 00750 <directory>` works, and so does `os.chmod` of Python, but
    both take the bit away: files made there afterwards have the group of
    their space alone and are `unshared`. Leave the modes of directories as
    they are, and copy trees without their modes (`cp -r`, not `cp -a`).

A space that mounts a volume read-only cannot change what is in it, except on
`process`. This is no barrier for programs that work together: a socket or a
named pipe that the writer makes in the volume lets both talk. Mount a volume
only in spaces that may know of each other.

### Quotas

A quota is kept in one of two ways, and `openseat admin status` says which one
each backend has:

*   **Enforced** by the file system: a write above the quota fails. It needs
    XFS or ext4 mounted with `prjquota`, and
    [`storage.project_ids`](./configuration.md#storage). The program gets
    `EDQUOT` ("Disk quota exceeded") on ext4 and `ENOSPC` ("No space left on
    device") on XFS. The number of files has a limit too: one for each 16 KiB
    of the quota, at least 1024. No program of a space can give its files to
    another project (`chattr -p`): the call is refused in every instance and
    run. A network file system such as NFS keeps no such quota.
*   **Only measured**: the Hub counts what the volume holds, every 10 minutes
    (`galaxies.volume_scan_interval`) and after a change of the quota, where a
    count of the last minute serves until the next. "Measured" names the time
    at which the count began. A program can write more, and can fill the disk.
    Above the quota the volume is `over_quota`: it gets no new mount that
    writes and no lower quota. Such volumes can be made only when the operator
    accepts them with `storage.measured_quotas = true`
    ([`volume.quota_unavailable`](./troubleshooting.md#volumequota_unavailable)).

### One writer, and databases

One space at a time mounts a volume to write
([`volume.writer_taken`](./troubleshooting.md#volumewriter_taken)). With
`--shared-writers on`, at `create` or `resize`, several can. A space that
wrote before counts until nothing of it runs any more, so the next writer may
have to wait
([who may still use a volume](./cluster.md#who-may-still-use-a-volume)).
The Hub offers no lock: the programs must agree among themselves who writes
what. A space that runs more than one instance also has several writers.

SQLite and other databases in a file need one writer, and a file system whose
locks work. Do not keep one on a volume that several processes write to, nor
on NFS. A reader of a database can meet it half written: let the writer
publish a finished copy, written beside the old one and renamed over it.

### When a request fails half way

The `detail` of an error of the API says what was made all the same:

*   `made: false`, from `POST /api/v1/galaxies/{galaxy}/volumes`: the volume
    was not made. What was made of it is removed, and then its name is free.
    An error of a Hub or a database that stopped, without this, leaves it
    open: look for the volume before you ask again.
*   `quota_made: true`, from `PATCH .../volumes/{volume}` with a quota and
    `shared_writers`: the quota is stored, and the writers are as they were,
    or, when the database did not answer, nobody knows. Read the volume again:
    it has a new revision.

### Deleting and restoring

A volume that a space mounts is not deleted; unmount it first. A deleted
volume is kept for 24 hours (`galaxies.volume_hold`), and `delete` says until
when. Until then who holds `server.galaxies.manage` brings it back:

```bash
openseat galaxy volume delete analytics shared
openseat galaxy volume restore analytics shared
```

After that its data is removed for good. A deleted volume counts against the
bounds of the galaxy until it is removed.

### What is not backed up

The Hub makes no backup of volumes. `openseat-hub backup` names their
directory: `<storage.volumes_dir>/<kind>/<id>`, for `podman`
`<storage.volumes_dir>/podman/<backend>/<id>`. Copy it as root with a tool that
keeps owners, groups and modes, while no space writes. Copy a database with
its own tool.

## Deleting a galaxy

`openseat galaxy delete analytics` deletes a galaxy that has no space and no
volume. Delete its spaces or move them out first, and delete its volumes; a
deleted volume counts until its data is removed
([`galaxy.not_empty`](./troubleshooting.md#galaxynot_empty)).

## Turning galaxies off

A Hub whose operator does not want galaxies has none:

```toml
[galaxies]
enabled = false
```

Then everything about galaxies, their volumes and the offers of their spaces
is refused with
[`galaxy.turned_off`](./troubleshooting.md#galaxyturned_off), whatever name is
given and whoever asks; an administrator cannot do it either. `GET
/api/v1/meta` says `"galaxies": false`, the dashboard shows nothing of
galaxies, and `openseat galaxy` says that they are turned off. Spaces of
people, their access and their deployments work as before. What was done with
galaxies earlier stays in the event log, and galaxy roles stay in the database.

A Hub that still has a galaxy refuses to start with `enabled = false`, because
nobody could reach what the galaxy owns. The message names the galaxies, and
the deleted volumes that are still held; `openseat-hub check` says the same
before you restart. To turn galaxies off on such a Hub:

1. Leave `enabled` out, or set it to `true`, and start the Hub.
2. [Move the spaces of each galaxy out](#moving-a-space-out) or delete them,
   and delete its volumes.
3. Wait until the data of the deleted volumes is removed, which the Hub does
   when `galaxies.volume_hold` is over.
4. [Delete each galaxy](#deleting-a-galaxy).
5. Set `enabled = false` and start the Hub again.

In a cluster every node needs the same value, so stop every node before you
change it ([cluster.md](./cluster.md#nodes-must-be-alike)). While a node with
`enabled = false` runs beside one that has galaxies, no galaxy is made
([`galaxy.cluster_mixed`](./troubleshooting.md#galaxycluster_mixed)).

To have galaxies again, take the line out and restart the Hub.

## Events

`GET /api/v1/galaxies/{galaxy}/events` shows what happened in the galaxy, to
who holds `galaxy.events.read` (`admin` and `owner`): `galaxy.created`,
`galaxy.updated`, `galaxy.bounds_changed`, `galaxy.member_changed`,
`galaxy.ownerless`, spaces made in it, spaces moved in and out, and offers.
Those of its volumes are `volume.created`, `volume.create_failed`,
`volume.resized`, `volume.mounted`, `volume.unmounted`, `volume.over_quota`,
`volume.deleted`, `volume.restored`, `volume.removed` and, for one whose
removal waits for more than a day, `volume.removal_delayed`.
In the events of the space, `volume` and `path` of a mount are shown only to
who holds `space.settings.read` there.
When the reason names a directory of the host, only accounts with
`server.status.read` see it.
`galaxy.deleted` is in the event log of the server only, because the galaxy is
gone.
