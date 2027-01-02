# The `podman` backend: setting up the host

The `podman` backend runs each app in a rootless Podman container. Podman
runs as a user of its own, `openseat-runtime`, not as root and not as the
Hub's user. This page says how to prepare a host for it, how to undo that,
and what to do when something goes wrong.

**Status.** The host set-up exists, and `hub.toml` can describe the
backend: a `[[backends]]` entry of kind `podman` with its
`[backends.podman]` table and `[[images]]` (see
[configuration.md](./configuration.md#backendspodman)). The set-up takes
the socket, the runtime user and `accept_version` from the entry, and the
defaults below without one. Since piece 4.3-F the backend itself exists:
it checks the host, establishes its protections and runs instances (see
"The backend at work" below). Since piece 4.3-G a deployment chooses one
of its images and builds Python environments in it (see "Images" and
"Environments" below). Since piece 4.3-H it runs runs (jobs) too (see
"Runs" below). R environments are refused on this backend for now.

An installation without a `podman` backend does not need any of this.
The package is the same with or without it: the set-up is a separate,
optional step, and it changes nothing the package installed.

## What this page rests on

Two kinds of statements are on this page. Each says which it is.

*   **Tried.** The research runs of 2026-12-05 ("Step 0" and "Step 0b"),
    on GitHub's hosted runners with Ubuntu 24.04 on x86_64 and aarch64,
    Podman 4.9.3, crun 1.14.1, passt of 2024-02-20 and systemd 255. The
    records are in the design repository
    (`docs/research/experiments-containers.md`); the script is
    `tests/research/podman-step0b.sh` here. The labels in brackets, such
    as (A8), are the names of those experiments.
*   **Planned.** What the design (`stage-4-containers.md`) decides, where
    no experiment has shown it yet.

The set-up script itself, as the Hub prints it, has not yet been run on a
real host. Until it has, every step below is a step that was tried by hand
in the research runs, written down as a script. In a systemd in namespaces
the printed script ran up to the check of the controllers and stopped there,
as it must on a machine without them. With that check taken out it ran to
its end, and a second time.

## Supported platforms

*   **Ubuntu 24.04, x86_64 and aarch64**, with the distribution's own
    `podman` (4.9.3), `crun`, `conmon`, `passt` and `uidmap`. Tried.
*   systemd as the service manager. Lingering and delegation are
    systemd's: a host without systemd cannot run this backend.
*   Control groups version 2 alone. On a host with version 1 or a hybrid,
    rootless Podman ignored every limit and started containers anyway
    (C-E9). The set-up refuses such a host.
*   The control group controllers `cpu`, `memory` and `pids` delegated to
    the runtime user, and swap accounting on (the kernel must not be
    started with `swapaccount=0`). Without them Podman warns that it set
    a memory limit without a swap limit, or drops a limit; the Hub then
    refuses to start the container. The set-up checks the three
    controllers and swap accounting after it has started the runtime
    user's manager. The hosted runners had all of them (planned: the
    Hub's refusal of a warning is part of a later piece).
*   Podman 4.9.x. Any other version is refused, unless the configuration
    names that exact version with `accept_version` in
    `[backends.podman]`. Debian 13 (Podman 5.4) is not supported yet: it could not be
    tried. Hosts of the RHEL family are not promised. Every container
    (probes, instances, runs, build steps and maintenance containers) is
    compared with its plan the same way on every version (C143): a time
    zone, sysctl list or init that `inspect` leaves out counts as empty,
    since the plan asks for none, and one present with a value is refused.
    Of the annotations Podman 5.7 adds at `init`,
    `org.systemd.property.KillSignal` and
    `org.systemd.property.TimeoutStopUSec` are accepted only when they say
    the plan's stop signal (15) and stop timeout (`uint64` and the
    microseconds); any other annotation is refused as before. A test host
    with another Podman names it in `OPENSEAT_TEST_PODMAN_ACCEPT_VERSION`
    for the real-host scripts and tests.
*   **SELinux enforcing is refused.** It was not tried. The bind mounts of
    the kind's directories would need SELinux labels, and the design does
    not let Podman change labels. Permissive or disabled is accepted and
    promises nothing.
*   **AppArmor.** On Ubuntu the containers run under crun's profile
    `crun (unconfined)` (H1). Nothing here relies on AppArmor confining a
    container. Ubuntu's restriction of user namespaces does not stop the
    packaged Podman, crun and pasta (AA1, AA2). It does not stop content
    inside a container either, so the Hub uses a system-call filter of its
    own that refuses user namespaces (see below). Use the distribution's
    Podman and crun at their packaged paths: the AppArmor profiles that
    let them work are for those paths.

## The set-up, step by step

Install the package `openseat-hub` first. The set-up reads
`isolation.uid_range`, `isolation.volume_gids`, `server.data_dir`,
`server.keys_dir`, `storage.volumes_dir` and the `podman` entry from
`/etc/openseat/hub.toml`; the rest of that file need not be finished yet.
Then, as root:

```bash
openseat-hub containers setup --print > podman-setup.sh
less podman-setup.sh
bash podman-setup.sh
```

The Hub only prints the script. Without `--print` it refuses and says so.
Read the script before you run it: its top holds every value it uses, in
quotes, and the rest is fixed text.

The script stops at the first step that fails, with a message that says
what to change. It is safe to run again: a step that is already done is
checked and left as it is. Running it again after a change of the host is
the way to repair a step.

| Step | What it does | What it is for | Rests on |
| --- | --- | --- | --- |
| Before | Checks systemd, control groups version 2, SELinux, the Podman version, `newuidmap`, and that the package is installed | Refuses a host it cannot make work | C68, C100 |
| 1 | Makes the group `openseat-runtime` and the system user `openseat-runtime` in it, with the home `/var/lib/openseat-runtime` (0700) and no login shell. Refuses a user that has another home, another primary group, a login shell or any group besides its own; a group with other members or that is another user's primary group; and a home that exists while the user does not (an old user's files: remove or move them first) | A user of its own for Podman. In the Hub's group it could read the Hub's files | Tried (U1) |
| 11 | Refuses a crontab or a waiting at job of the runtime user (in `/var/spool/cron/crontabs`, `/var/spool/cron`, `/var/spool/cron/atjobs` or `/var/spool/at`), naming it, and the user named in `cron.allow` or `at.allow`. Then, for cron and for at, adds the runtime user to the deny file where that file already exists (one line, under a comment of the set-up's; no other line changes), and makes a deny file only where its absence lets every user in (see "Cron and at" below) | A cron or at job would run outside the user's manager and slice, so without the address rules. A deny file is never made where its absence refuses everyone but root: that would let other users in | C115(5). Planned; the research script tries it (N6-cron, N6-at, N6-jobs-refused) |
| 2 | Gives that user 65,536 subordinate user and group ids, with `usermod --add-subuids --add-subgids` | Each space and each build gets a host id of its own inside that range | Tried (U1, I1) |
| 3 | `loginctl enable-linger openseat-runtime`, then checks that the user's manager runs with the controllers `cpu`, `memory` and `pids`, and swap accounting | The user gets a manager, and so a control group with limits, without logging in | Tried (U2) |
| 4 | A drop-in `/etc/systemd/system/user@<uid>.service.d/openseat.conf` with `RequiresMountsFor=/run/openseat-ctr` and `Delegate=cpu memory pids` | Limits on memory, CPU and processes. The runtime user's manager, and so Podman and every container, does not start while the runtime root is not mounted | Tried (U2, C-E9); the mount's requirement is planned |
| 5 | A drop-in `user@<uid>.service.d/openseat-network.conf`, and the same rules in `/etc/systemd/system/user-<uid>.slice.d/openseat-network.conf`: `IPAddressDeny=` the link-local ranges of both families, the known metadata addresses outside them (below), and every address of this host but loopback; `IPAddressAllow=169.254.1.1/32`. Then `systemctl daemon-reload`, a check that every entry is in force on both units, and a check of the `IPAddressAllow=` lists of the manager's unit, its template's drop-ins and every slice above it up to `-.slice`: one that holds a denied address, or a range that contains one, is refused, naming the unit and the entry | A container with network access reaches no address of this host and no known cloud metadata service, as on the `systemd` backend. The slice also covers the user's processes outside its manager (a session, `su`). An allow list on a slice above overrides the deny lists below it (systemd.resource-control(5)) | Tried for IPv4 on the manager (N6); the slice and the allow lists are planned (N6-session, N6-allow-refused) |
| 12 | A tmpfs of its own at `/run/openseat-ctr`: the unit `/etc/systemd/system/run-openseat\x2dctr.mount`, enabled (at every boot) and started. Size 512 MiB, 1,048,576 inodes, `nosuid,nodev,noexec`, mode 0710; where the kernel's tmpfs takes user quotas, also 96 MiB and 196,608 inodes per user. Without quotas it says so (a WARNING). Before any step installs anything, the script refuses a drop-in of the mount unit, a runtime root that is mounted otherwise than it would mount it (the unit file, and the options as the kernel shows them), and a directory there that is no mount point and holds anything but the empty `i`, `h` and `b`. After the start it reads the mount again and prints the options as mounted | What containers write at run time cannot fill the host's `/run` | C115(2). Planned; the research script tries it (RQ) |
| 6 | A drop-in for the user's own `podman.socket`: the socket at `/run/openseat-podman/podman.sock`, mode 0666, no group. Written as that user, in its home | The Hub's user connects to Podman's API. Its directory is the runtime user's and the group `openseat`'s, mode 0750: **every member of the group `openseat` can use Podman's API**, and so start containers as the runtime user. Add no one to that group | Tried (A7, A8) |
| 7 | Checks the socket's directory: its name starts with `openseat-` and it lies directly under `/run`, and it does not exist yet or is the one this set-up made (named by the set-up's `tmpfiles.d` file). Then writes `/etc/tmpfiles.d/openseat-podman.conf` with the kind's directories (below), and runs `systemd-tmpfiles --create` of that file | The directories exist at every boot, with owners and modes that keep everyone else out. tmpfiles would hand any directory it names to the runtime user, so it may name no one else's | Tried (Z1, F8, A9); the check is C115(3) |
| 8 | Clears `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS` from the user manager's environment when they belong to another user, and names the file that set them | On the runners `/etc/environment` set them, and Podman's service then failed | Tried (U0) |
| 9 | Writes `/etc/openseat/podman-containers.conf` (root's, 0644) with `base_hosts_file = "none"`, the one value of Ubuntu's own file (`default_sysctls`), `http_proxy = false`, `hooks_dir = []` and the annotation `io.openseat.containers-conf` (`1`, the version of what this file holds), and an empty `/etc/openseat/podman-mounts.conf` (root's, 0644). A drop-in for the runtime user's `podman.service` sets `Environment=CONTAINERS_CONF=/etc/openseat/podman-containers.conf` and replaces `ExecStart` with `/usr/bin/podman --log-level=info --default-mounts-file=/etc/openseat/podman-mounts.conf system service`. Then checks the files' owners and modes, that the mounts file is empty, the service's environment (only `CONTAINERS_CONF` and Ubuntu's `LOGGING`), its command, that it has no environment file, and that the manager's environment has no `CONTAINERS_` variable. An API service that runs with another file, another command or another `CONTAINERS_` environment, or that ran before the file changed, is stopped (the socket starts it again; no container stops) | Podman's API reads this file and no other `containers.conf`, so no other file can add limits, annotations, volumes or devices to a container, or switch a protection off. Nothing of the host's `/etc/hosts` is copied into containers | C113. Planned; the research script tries it (CF) but has not been run since |
| 13 | Makes the directory of the backend's volumes, `<storage.volumes_dir>/podman/<name of the entry>`: `openseat-runtime:openseat-runtime`, 0700, in a directory `podman` that is `root:root`, 0711. It makes neither when the configuration has no place for volumes, and says why in a WARNING ([below](#volumes)). A `storage.volumes_dir` that is not there, that a link leads to, or that is in the Hub's own directories is refused before any step installs anything | The volumes of galaxies on this backend | Planned |
| 10 | Writes the set-up's version, `2`, to `/etc/openseat/podman-setup` | The Hub knows what the host has, and tests the protections again when the set-up changes | Planned |

The steps run in the order 1, 11, 2, 4, 5, 12, 7, 3, 8, 9, 6, 13, 10: the
drop-ins must be in place before the manager starts, the runtime root's
tmpfs before the directories in it, and the socket's directory before the
socket.

**The order at boot.** The mount unit has no default dependencies and is
ordered `Before=local-fs.target systemd-tmpfiles-setup.service`; it is
wanted by `local-fs.target`. `systemd-tmpfiles-setup.service`, which
applies `/etc/tmpfiles.d/openseat-podman.conf` at boot, runs after
`local-fs.target`. So when the mount succeeds, the directories `i`, `h`
and `b` are made on the tmpfs.

When the mount fails at boot, boot goes on (the unit is only wanted), and
tmpfiles makes `/run/openseat-ctr` with `i`, `h` and `b` on the host's
`/run`. The runtime user's manager then does not start: its drop-in has
`RequiresMountsFor=/run/openseat-ctr`, so neither Podman nor any container
uses the plain directory. The Hub's start check (planned, 4.3-F) reads
the mount too and refuses a runtime root that is not a tmpfs of its own.
The likeliest cause is a kernel without tmpfs user quotas, for example
an older kernel picked at boot: the set-up decides once whether to write
the quota options, from the kernel it ran on. Run the set-up again on the
kernel you boot, after removing the plain directories (`rmdir
/run/openseat-ctr/i /run/openseat-ctr/h /run/openseat-ctr/b`); the set-up
refuses to mount over a directory that holds anything else.
`openseat-hub containers check-run-root` prints what the Hub reads of the
mount.

**A runtime root that is already mounted.** The set-up never remounts it.
When it is mounted otherwise than the set-up would mount it (an older
set-up, a kernel that now takes or no longer takes quotas, a `mount -o
remount` done by hand), the script stops before it changes anything,
names the options as the kernel shows them, and says what to do: stop
the Hub, then `systemctl stop 'run-openseat\x2dctr.mount'` (which stops
every container that uses it), and run the set-up again. It compares
the unit file with the one it writes and the live mount's flags, limits,
mode and user quotas with the ones it wants. A drop-in of the mount unit
(`run-openseat\x2dctr.mount.d/`) is refused, mounted or not: it could
change what the unit mounts.

**The subordinate range.** The range starts at 1,000,000, or 1,000,000
plus a multiple of 65,536: the lowest such start where it overlaps no
other user's range in `/etc/subuid` or `/etc/subgid`, no id of the helper
(`isolation.uid_range`), no group the helper gives to volumes
(`isolation.volume_gids`), and no user or group id of the host. When the
user already has a range, the script keeps it if it is one range of
65,536 ids, the same for users and groups, and overlaps none of those. Any
other range is refused; remove it with `usermod --del-subuids
--del-subgids` and run the script again.

**The metadata addresses** denied besides the link-local ranges
(`169.254.0.0/16`, `fe80::/10`), each from its provider's documentation
as read on 2026-12-05:

| Address | Whose | Source |
| --- | --- | --- |
| `fd00:ec2::254` | AWS EC2, the instance metadata service over IPv6 | AWS EC2 user guide, "Instance metadata service" (IPv6 endpoint) |
| `fd00:ec2::23` | AWS EKS, the Pod Identity Agent, which hands out credentials (its IPv4 address, `169.254.170.23`, is link-local) | Amazon EKS user guide, "Set up the Amazon EKS Pod Identity Agent" |
| `fd00:a9fe:a9fe::1` | Akamai (Linode), the Metadata service, with a token endpoint and user data (its other IPv6 address, `fe80::a9fe:a9fe`, is link-local) | Akamai TechDocs, "Use the Metadata service API" |
| `fd20:ce::254` | Google Compute Engine, the metadata server on IPv6-only instances | Google Cloud, "About VM metadata" |
| `fd00:c1::a9fe:a9fe` | Oracle Cloud, the instance metadata service on IPv6-only VNICs | Oracle Cloud Infrastructure, "Getting Instance Metadata" |
| `100.100.100.200` | Alibaba Cloud ECS, the metadata service | Alibaba Cloud ECS, "Instance metadata" |
| `168.63.129.16` | Azure, the WireServer (VM agent, health probes and Azure's DNS) | Microsoft Learn, "What is IP address 168.63.129.16?" |
| `fd00:42::42` (**not denied**) | Scaleway, the instance metadata service | Seen in a third party's documentation only (cloud-init's Scaleway datasource); no Scaleway page could be read that names it. Its service answers only clients on a privileged source port. Add it yourself on Scaleway (below) |

This is a list of the endpoints known on that date, not a guarantee: a
provider can add one, and a provider not listed may have its own. Check
yours, and add an address the list lacks to a drop-in of your own with
`IPAddressDeny=` on `user-<uid>.slice`. Addresses the list could not
confirm from a provider's documentation are left out.

On Azure, `168.63.129.16` is also the DNS server. Containers reach DNS
through pasta, which forwards to the host's resolver. On Ubuntu that is
systemd-resolved at `127.0.0.53`, and DNS works. On a host whose
`/etc/resolv.conf` names `168.63.129.16` itself (a host without
systemd-resolved, such as the RHEL family on Azure), every process of the
runtime user loses name resolution: containers have no DNS, and Podman's
own API service cannot resolve a registry either, so image pulls fail.
Point the host at a local resolver. The host's own services (the VM
agent, DHCP, the resolver) are not the runtime user's and are not
touched.

**Allow lists.** systemd lets an `IPAddressAllow=` entry on a slice
override the `IPAddressDeny=` entries of every unit below it. An allow
list on the manager's own unit opens nothing while the same rules are
on its slice, whose own filter still denies; the set-up refuses it
anyway, which is stricter than needed. The set-up and the address-rules
script read the `IPAddressAllow=` lists of
`user@<uid>.service`, of `user-<uid>.slice`, `user.slice` and `-.slice`
(with the template's drop-ins, as systemd shows them), and refuse to
finish while one of them allows a denied address. A list that cannot be
read (its check fails) is refused too. The set-up's own
`169.254.1.1/32` (pasta's DNS address inside the container's namespace) is
the one exception. Planned (4.3-F): the Hub reads the same lists before
it starts a container with network access.

**Loopback is open to the runtime user.** The rules do not deny
`127.0.0.0/8` or `::1` (the design's decision, C92), and this round does
not change it. Containers do not reach the host's loopback: pasta runs
with `--no-map-gw` and forwards no port. But a process of the runtime
user itself, which is where an escape from a container lands, reaches
every listener on the host's loopback. On such a host, a service that
listens on loopback without authentication (a Redis, a memcached, a
PostgreSQL with `trust` for local TCP, a cloud agent, the Hub's API if it
listens there) is open to whoever escapes a container. Put such a service
behind a password, a Unix socket with a mode that keeps `openseat-runtime`
out, or a host other than this one.

**The directories.** The set-up's own `tmpfiles.d` file makes these. None
of them is a path of the package.

| Path | Owner:group | Mode |
| --- | --- | --- |
| `/run/openseat-podman` | `openseat-runtime:openseat` | 0750 |
| `/var/lib/openseat-podman` | `root:root` | 0711 |
| `/var/lib/openseat-podman/data` | `openseat-runtime:openseat-runtime` | 0700 |
| `/var/lib/openseat-podman/transfer` | `openseat:openseat-runtime` | 3730 |
| `/var/lib/openseat-podman/logs` | `openseat:openseat-runtime` | 0710 |
| `/run/openseat-ctr` (its own tmpfs, step 12) and its `i`, `h`, `b` | `openseat:openseat-runtime` | 0710 |

Step 13 makes these two, only where they are not there:

| Path | Owner:group | Mode |
| --- | --- | --- |
| `<storage.volumes_dir>/podman` | `root:root` | 0711 |
| `<storage.volumes_dir>/podman/<name of the entry>` | `openseat-runtime:openseat-runtime` | 0700 |

The Hub's own directories (`/var/lib/openseat`, `/run/openseat`,
`/etc/openseat` and the rest) are not opened to the runtime user in any
way. A host test checks that every path of the package keeps the owner and
mode it had (`scripts/host-tests.sh`); in the research runs the set-up
changed none of them (Z1).

**Podman's configuration file.** Podman's API service reads
`/etc/openseat/podman-containers.conf` and no other `containers.conf`:
the set-up's drop-in sets `CONTAINERS_CONF` to it, and with that variable
set Podman ignores the system's files under `/usr/share/containers` and
`/etc/containers` and the runtime user's own (containers.conf(5)). Do not
edit that file, and do not set `CONTAINERS_CONF` or
`CONTAINERS_CONF_OVERRIDE` anywhere for `openseat-runtime`: what that
file sets applies to every container the Hub starts, beside what the Hub
sets. Running the set-up again puts the file back as it prints it. The system's
`mounts.conf` is not read either: the service is started with
`--default-mounts-file` naming the empty file of the set-up. No OCI hook
runs (`hooks_dir = []`), and no proxy variable of the host is passed into
a container (`http_proxy = false`). Every container made through the API
carries the annotation `io.openseat.containers-conf` with the value `1`;
one without it was not made under this file. The value changes only when
what the file holds changes: version 2 of the set-up writes the same file
as version 1, so containers that run stay as they are. Still read:
`storage.conf` and `registries.conf` (the system's and the runtime
user's), and `policy.json`. Do not add to them for `openseat-runtime`. A
later piece compares each container with what the Hub asked for and
refuses it if something was added.

Whom this guards against: configuration of the host, of the operator or
left by accident (a package's hook, a proxy set for the whole host, a
line in `/etc/containers`). It does not guard against the runtime user
itself, once compromised: that user can start its own Podman with any
configuration, and the files of its home are its own. Against that, the
Hub's checks of each container (planned, 4.3-F) and the bounds of the
kernel (the user's ids, its control group, the address rules) hold.

**What the annotation proves.** The annotation `io.openseat.containers-conf`
shows that the set-up's file was read when the container was made. It
does not show that no other file was read: `CONTAINERS_CONF_OVERRIDE`, set
for example through the runtime user's `environment.d` after the set-up
ran, can add keys such as `hooks_dir` and leave the annotation in place.
The set-up checks the manager's environment once; nothing checks it at
every start. The guard that holds is the Hub's own comparison of each
container with what it asked for (planned, 4.3-F, C113(3)); added hooks
and mounts that `inspect` does not show stay unproven.

**Cron and at.** Whether a user may use cron or at when neither the allow
nor the deny file exists depends on the implementation:

| Implementation | Neither file exists | What the set-up does then |
| --- | --- | --- |
| Debian's and Ubuntu's `cron` | every user may use crontab | makes `/etc/cron.deny` with the runtime user alone, and records that it made it |
| `at` (Debian's, Ubuntu's, Rocky's) | root alone may use at | nothing |
| cronie (the RHEL family) | depends on how it was built | nothing; a WARNING says what to check |
| not installed, or a package the script does not know | unknown | nothing; a WARNING says what to check |

Where the deny file exists, the runtime user is added to it, whatever
the implementation. Where an allow file exists, the user must not be in
it, and nothing is added. The set-up records the files it made in
`/etc/openseat/podman-setup.state`.

A crontab or an at job that already waits for the runtime user runs
whatever the deny files say afterwards. The set-up refuses one and names
it: remove it (`crontab -r -u openseat-runtime`, `atrm`) and run the
set-up again.

**`/transfer` is sticky (3730).** The runtime user may create entries
there, but may neither remove nor rename the Hub's, and cannot list it.

## Volumes

Volumes are the persistent directories of galaxies. The backend makes them,
mounts them into instances and runs, measures and removes them. What was
tried on a real Podman, and what was not, is [below](#what-was-not-tried).

**What they need.** Version 2 of the set-up, and three settings that fit:

*   `storage.volumes_dir` names a directory outside the Hub's data
    directory, its key directory and the kind's own directories. The
    default, `volumes` in the data directory, does not do for this
    backend: Podman's user cannot enter the Hub's data directory, and
    must not. A file system of its own is best, so that a full volume does
    not stop the Hub. Make the directory before you run the set-up, for
    example:

    ```bash
    install -d -m 0711 -o openseat -g openseat /var/lib/openseat-volumes
    ```

    ```toml
    [storage]
    volumes_dir = "/var/lib/openseat-volumes"
    ```

    Name the directory itself: no part of its path may be a link. Every
    directory on the way must let `openseat-runtime` pass (`o+x`).
*   `volume_gids` in `[backends.podman]`, by default `[61000, 61999]`: the
    group ids of volumes inside the containers, one for each volume. No
    container runs as one of them, so the range meets neither
    `space_uids` nor `build_uids`, nor the two ids the Hub's probe
    containers run as (65532 and 65533 with the default ranges). An entry
    whose `space_uids` or `build_uids` hold ids of the default has no
    volumes until it sets `volume_gids`; everything else works.
*   `isolation.volume_gids`, when it is set for a `systemd` backend, does
    not meet the subordinate range of `openseat-runtime`.

The Hub says when a host has no volumes, and what to change: in the note
of the backend, which stands in the log at start, in `openseat-hub check`
and in `openseat admin status`. A deployment that asks for a volume is
refused with `volume.unsupported`. Its message names no path of the host and
sends the owner to an administrator. Nothing else of the backend depends on
it.

**From version 1 to version 2.** A host with version 1 of the set-up goes
on as before after the upgrade of the Hub, without volumes. To get them:

1.  Set `storage.volumes_dir` in `/etc/openseat/hub.toml` as above, and
    make that directory.
2.  Print the set-up again, read it, and run it as root:

    ```bash
    openseat-hub containers setup --print > podman-setup.sh
    less podman-setup.sh
    bash podman-setup.sh
    ```

3.  Restart the Hub, so that it reads the changed configuration.

Apps that run go on. Over version 1 the set-up makes the two directories
of step 13 and writes `2` into its record; every other step finds what it
would write and leaves it. The next start of the Hub tests the protections
once more, as after every change of the set-up. Run the set-up again also
when you change `storage.volumes_dir` or the name of the entry later; it
moves no volumes.

A release of the Hub from before volumes refuses a host with version 2.
To go back to such a release, take the keys it does not know
(`volume_gids`, `storage.volumes_dir`) out of the configuration, install
the old package, print its set-up and run it: it writes `1` again and
leaves the volumes where they are. Stop the apps that have volumes first:
that release does not know their containers.

**On the host.** A volume is the directory
`<storage.volumes_dir>/podman/<name of the entry>/<id>`, of
`openseat-runtime` and of a group of its own from `volume_gids`, with mode
2770. The Hub's user cannot read it: maintenance containers do all the work,
and each mounts that one directory and nothing else of the host's but the
Hub's shim. A file `<id>.unconfirmed` beside a volume says that its hard
quota is not set yet, and a file `<id>.removing` that its removal has begun.
Leave these names to the Hub.

**In a container.** An instance or a run gets the volumes that its
deployment names, at most eight, each at a path of one to four parts under
`/mnt`. No part is `shim` or begins with `openseat`, as the names of the
Hub's own directories in a container do:

*   The container gets the group of each volume, and those groups only. The
    container's own group stays the space's id.
*   An app starts with the umask `0007`, with volumes or without. So the
    other apps of the galaxy can read and change the files that it makes in a
    volume. Outside volumes its files are for its own group, which no other
    space has.
*   A volume that is mounted read-only cannot be written, whatever the modes
    of its files say. The app can still open the pipes and connect to the
    sockets that others make in it, and lock its files.
*   `/mnt` is a small read-only file system of the Hub's in a container with
    volumes, so what the image holds under `/mnt` is not seen there. An
    image that has its tools under `/mnt` does not work with volumes. Nor
    does an image that has a link in place of `/mnt`: Podman mounts at the
    place that the link names, the Hub sees another mount than it asked for,
    and the start is refused with `backend.runtime_refused`. Without volumes
    such an image works.
*   The image's `/etc/group` can give a container no other group. Podman
    looks up a group by its name first, also when the name is a number: an
    image with a group *named* `61001` could turn the volume's group into
    another. The shim therefore compares the groups of the process with
    those that the Hub planned before it starts the app, and its user and own
    group too, and ends with the code 126 and a line in the log when they differ. Remove such a group
    from the image.
*   Builds, the self-tests of images and the Hub's probes get no volume.
*   A container keeps the volumes it was started with. The label
    `openseat.volumes` names their ids. A container without volumes is made
    as before, so the upgrade replaces no app that runs.

**Who can do what in a volume.** Whoever may write to a volume may delete,
move and replace every file in it, also a private one of another space: that
is the right of whoever may write to the directory. Only what is *read* is
kept private by a file's mode. The private files of a space belong to its
number (`uid_range`). When the space is deleted and its number is given to a
new space of the same galaxy, they are the new space's.

A start whose volume is not there, was half made or half removed, or waits
for its quota is refused before anything is made for it, and does not count
as a crash of the app.

**Quotas.** A quota is measured or hard. A measured one is a number that the
Hub compares with what the volume holds; it stops no program that writes. A
hard one is enforced by the file system. `openseat-helper` sets it, also for
this backend, so it must be installed and running, of the Hub's release, and
`storage.project_ids` must be set ([configuration.md](./configuration.md)).
Where a hard quota was asked for and cannot be set, no volume is made
(`volume.quota_unavailable`). A Hub that ends between the making and the
quota leaves a volume that is never mounted: set its quota again, or remove
it.

No part of the way from `storage.volumes_dir` to a volume may be a mount of
its own; the helper sets no quota there. It also changes no quota while the
volumes of another `podman` backend cannot all be read, or when the limit of
the volume was changed by somebody else. The Hub's log says which of these it
is; the person who asked is told to ask an administrator. The volume then
keeps the limit it has.

A hard quota holds for every app, whose container cannot change to which
volume a file is counted. It does not hold for `openseat-runtime` itself on
the host. That user should own nothing else on the file system of the
volumes, and `user_allow_other` stays off in `/etc/fuse.conf`.

**Measuring and removing.** Both walk the volume while apps may write to it.
They follow no link and enter no other file system that is mounted in it. Each
has 300 seconds, and a backend measures or removes one volume at a time: the
others wait for their turn, a removal for up to 330 seconds and a measure for
up to 10, and are then answered with "try again later". A measure refuses a
volume with directories more than 512 levels deep in one another or with more
than 1,048,576 files that have several names. It counts a file with several
names once, and names up to 20 entries that the volume's group cannot read and
write. A volume is not removed while an instance or a run that has it still
runs. A removal that was cut off leaves no volume that can be mounted, and the
next one goes on with it. A directory that cannot be moved while the volume is
over its quota is left for last, and the others are removed first. When a
removal fails all the same, the Hub lifts a hard quota of the volume through
`openseat-helper` and tries once more. If that fails too, the volume stays
without a limit; nothing mounts it, and it can still be removed.

**When its disk is not mounted.** The Hub looks for the directory
`<storage.volumes_dir>/podman/<name of the entry>` before each operation and
never makes it. When it is not there, or does not answer in time as on a
network file system whose server is gone, the operation is refused with
`volume.unsupported`, and nothing is written to the disk below it. A look has
five seconds and threads of its own, so everything without a volume goes on.

The look is asked of the server itself and not of what the kernel remembers.
A start looks again right before its container is made. A server that is lost
after that is not noticed: Podman then waits for it, and may hold a lock of that container for
which the list of all containers waits too. The backend answers again when
the server does. Where the server of a network file system can be gone for
long, mount it with `softerr` or `soft`, so that waiting ends with an error,
or keep the volumes on a disk of the host.

## The runtime root's limits

`/run/openseat-ctr` holds per container a few small files (the
environment file, the socket's directory, the hosts and resolver files
Podman reads). Its limits are derived from the largest counts of the
kind's configuration (piece 4.3-D): 50,001 space instances and 1,000
builds at once, at most 8 KiB each, are 399 MiB, plus up to 64 env files
of 1 MiB being written at once: 463 MiB, rounded up to **512 MiB**. Nine
inodes per container are 459,009, rounded up to **1,048,576**. Pages of a
tmpfs are charged to the control group of the writer.

Where the kernel's tmpfs takes user quotas (Linux 6.6 and later; the
set-up tries a small mount instead of reading the version), every user
is held to **96 MiB and 196,608 inodes** there. The Hub's user owns the
three directories of every container and its own files there: 153,067
inodes at the largest counts, plus a quarter for what the counts do not
see, rounded up to 196,608. One space's ids can then use less than a
fifth of the blocks and 19% of the inodes. Without user quotas, or with
other limits than these, the Hub's check (`openseat-hub containers
check-run-root`, and at start in 4.3-F) says so. Without user quotas the set-up prints a
WARNING. Then only the total bound holds: one space can fill the runtime
root, and other spaces' instances and builds then fail to start until
it is emptied. The host's own `/run` is not touched either way. Nothing
can be forged by filling it: every file there that the Hub reads is made
by the Hub in a directory of its own (C115(1)).

## The system-call filter

The package installs `/usr/lib/openseat/seccomp.json`, root's, mode 0644.
Every container is made with it. It is Podman 4.9's own default filter
with one change: no user namespaces. `unshare` fails with `EPERM`, `clone`
is allowed only without `CLONE_NEWUSER`, and `clone3` fails with `ENOSYS`,
so that the C library falls back to `clone`. Under Podman's own filter,
content in a container could create user namespaces (UNS). Under this one
it could not, and threads, child processes, a process pool and a shell
pipeline still worked (UNS3). Tried on both architectures.

`scripts/seccomp.sh` makes the file from the Ubuntu 24.04 package
`golang-github-containers-common` 0.57.4+ds1-2ubuntu0.2, pinned by its
SHA-256, which is where Podman 4.9.3 on Ubuntu takes its filter from. CI
checks that the file in the package is what the script makes, and the
file's own SHA-256 is pinned in `scripts/verify-release.sh`, which
`build-release.sh` and `verify-release.sh` compare with what they
package. The filter holds rules for **x86_64 and aarch64 only**: the
packaged Podman supports others, but they were not tried, and
`seccomp.sh --check` refuses a file that names another architecture.

What the pin proves: that the packaged file is byte for byte
`packaging/seccomp.json` of the tree the release was built from, and, in
CI, that this file is what the script makes from the pinned Ubuntu
package. It proves nothing about a tree that never passed CI: the pin
lives in the same tree, and the script's write mode rewrites both. So
`seccomp.sh --check` and `verify-release.sh` also check what the filter
means, without the download: the default action is `SCMP_ACT_ERRNO`; the
architectures are exactly x86_64 and aarch64; `unshare` has exactly one
rule, `EPERM`; `clone3` exactly one, `ENOSYS`; and `clone` exactly the one
rule that allows it with `CLONE_NEWUSER` clear. `verify-release.sh` says
when it skips this check (no `dpkg-deb` or no `jq`).

## When the host's addresses change

The address rules of step 5 hold the addresses the host had when the
script was printed. When an address is added or changed (a new network
interface, a container network of another program, a new address from
the provider), print and run that step again:

```bash
openseat-hub containers setup --print --network-rules > podman-rules.sh
bash podman-rules.sh
```

It applies at once to new connections; nothing restarts (tried: N6-b).
Before it starts a container with network access, the Hub reads the
rules in force (`systemctl show`, no privilege needed) and compares them
with the host's addresses and the metadata addresses; it refuses the
start while one is missing, or while an allow list on the way opens what
the rules deny, naming the address or the entry and this command
(`backend.runtime_refused`). Containers that run keep running.

The rules for IPv6 addresses were not tried: the runners had no IPv6
route. On a host with IPv6, the establishment's probe of the allowed
network decides: it tries each address of the host, IPv6 ones included.

On a host whose kernel has no IPv6 (`/proc/net/if_inet6` is not there), no
program can make a connection over IPv6, and the probes of the allowed
network and of the builds get `EAFNOSUPPORT` for the metadata addresses of
IPv6. The Hub counts them as not reached there, and `allow` works. On a host
that has IPv6, and for any IPv4 address, the same answer proves nothing: the
protection stays pending and `allow` is refused.

**A limit: addresses that change by themselves.** IPv6 temporary
addresses (privacy extensions) rotate, often daily, and an address from
a provider's DHCP may change. The rules hold the addresses at the time
they were printed, so a new address is reachable from containers until
the rules are printed and run again. The Hub cannot change the host's
rules itself. The Hub compares the rules in force with the host's
addresses before each start of a container with network access. On a
host with rotating addresses, switch temporary addresses
off for this purpose (`net.ipv6.conf.*.use_tempaddr = 0`) or expect such
refusals.

**What the rules cover.** They are on the runtime user's manager and on
its slice: everything it starts, and its sessions. Its cron and at jobs
are refused (step 11). A system unit that root starts as that user
(`systemd-run --uid`, a unit file with `User=`) lies in `system.slice`,
outside both, and is not covered by them: only root can make one.

The units the scripts themselves start as the runtime user (the undo's
Podman calls, the set-up's writes in that user's home, and the recovery
command below) carry rules of their own: `IPAddressDeny=any`, since
none of them needs an address, and `RuntimeMaxSec=600`, since that
user can hold Podman's lock and would otherwise make root's script wait
for ever. Such a process can still read and write what the runtime user
can: its home with Podman's storage and its configuration, its runtime
directory `/run/user/<uid>` with its bus, the kind's trees as that user,
and what the host lets every user read. It can reach Unix sockets that
user may open. It reaches no address, loopback included.

## The backend at work

What the backend does on a host with the set-up (piece 4.3-F). Planned:
none of it has run on a real host yet. The tests run it against a fake
Podman (`crates/openseat-exec/tests/podman_fake.rs`); the checks that
need a real one are in `scripts/podman-tests.sh`.

**At the Hub's start and in `openseat-hub check`**, in this order. Any
refusal is `backend.runtime_refused`, and a socket that does not answer
`backend.runtime_unavailable`; either way every protection stays
`Pending` and the backend starts nothing.

1.  The socket's directory (named `openseat-…`, the runtime user's and the
    Hub's group, nothing for others, no access-control list), the socket
    and the user that serves it: the runtime user, never root and never
    the Hub's own user.
2.  The runtime root, the kind's trees and their modes, the set-up's
    files and version (1 or 2; with 1 there are no
    [volumes](#volumes)), the runtime user's groups.
3.  Podman's answers: rootless, cgroup v2 with the systemd manager, the
    `cpu`, `memory` and `pids` controllers, an id mapping that covers 1 to
    65,536, no enforcing SELinux, and Podman 4.9.x (another version only
    when `accept_version` names it exactly, with a warning).
4.  The seccomp filter; the stored container-side ids against
    `space_uids` and `build_uids`.
5.  The protections, each tried from inside a probe container: no user
    namespace and the Hub's filter, the Hub's paths not there, the image
    read-only, the container's own id, another space's runtime directory
    closed, the CPU quota, memory and process limits, only `lo` without a
    network. With an allowed network the probe tries a listener the Hub
    opens on the host (its addresses and loopback, through the container's
    loopback and the gateway) and the metadata addresses: if anything is
    reached, `allow` is refused on this backend until the address rules
    are in force, and the note says so. Each target must answer: a host
    address or a metadata address counts as not reached when the
    connection is refused by the filter (`EPERM`, `EACCES`), gets no
    answer (`ETIMEDOUT`) or has no route. Through pasta the filter refuses
    pasta's own connection, and the container sees no answer at all, never
    `EPERM` (Podman 4.9.3, both architectures). A reset
    (`ECONNREFUSED`) or a failure without an error number is not judged:
    the protection stays pending and `allow` refused. Without a listener
    of the Hub (the host's addresses cannot be read, or none can be
    bound) nothing is judged either: the metadata addresses alone do not
    show that the host is closed. The memory probe's first process
    allocates nothing: a child takes the memory and reports each MiB it
    holds, and the probe counts as limited when that child was killed
    after it held at least half the limit and the `oom_kill` count of the
    probe's own cgroup rose meanwhile. Podman 4.9.3 did not set
    `OOMKilled` for a probe killed at its limit; it is taken only when the
    whole probe was killed (exit 137, no answer). Any other end leaves the
    protection pending, and its reason carries the probe's answer and
    Podman's state of the probe.
    The fs probes and the conformance suite's placed paths show that
    another space's files are not mounted in a container, not that the
    kernel would refuse them; the refusal is shown only by the probe
    that tries to write into another space's runtime directory.

**The record.** At a Hub start the backend compares the record of its
last establishment with the host. Its key is
`podman <version>; setup <version>; inputs <digest>`, where the digest
covers what could change an answer: the set-up's record, Podman's
configuration and mounts file, the seccomp filter, the entry's
configuration and images, the host's addresses, the start of the
runtime user's manager and the boot. An answer that was not tested is
never taken from the record: it is tried again at every start. The same Hub version and the same key take the
record's protections, and no probe container is started (one is made,
inspected and deleted to read the service's limits). Any part of the
key changed alone probes again. `openseat-hub check` takes the record
too; `openseat-hub check --again` probes again and stores nothing, so
the Hub's next start still compares with the record it made itself.

**Sources of liveness.** The backend decides that an instance's
processes are gone from three sources: `/proc` (the conmon process and
its start time), a signal 0 to that process, and the instance's cgroup
scope below the runtime user's manager. Each source is tried before it
is used: against a probe that sleeps, or a running instance. When the
Hub took its stored record and nothing of it runs, the sources are tried
at the next start of an instance or a run, on that container, only while
Podman reports it running: a run that has already ended (Podman then
names neither its conmon process nor its cgroup) proves nothing and
leaves them untried for the start after it, and a container whose
conmon process or cgroup Podman does not name yet is asked again for up
to 5 seconds; a look at it that fails then decides nothing, and the
start after it tries them. A source that does not see the probe is not used. With no source left the kind is
refused, and the note names the unit settings that hide them
(`ProtectProc=`, `PrivatePIDs=`, `ProtectControlGroups=`).

**A refusal of the runtime after the start (C146(4), C148, C149, C150, C151, C152, C153).**
A refusal that a start found stands until a source of liveness sees a
container of this Hub's that runs, or until the Hub is started again.
Nothing else ends it: not an establishment that tested nothing (one from
the record, with no instance running), and not a try that found nothing
to test.

The sources are **untried** when a Hub starts from its record with no
instance running. They stay untried while only runs are started whose
containers end before they can be tested. While they are untried, the
kind starts one container at a time, and tests the sources on it. The
gate is narrow: it is taken just before a container is started, and
given back at the verdict on it. What comes before (the working copy,
the image, the directories, the making of the container) is done beside
other starts. A start that comes to the gate while another is being
tested waits there, and then goes on by what the first found. When a
source saw the first, every start is like any other from then on. When
none saw it, the refusal begins: the first start's container is
stopped, and the starts that waited are refused with nothing started.
When the first decided nothing (its container ended before it could be
tested), the sources stay untried and the next start tests them. So
while only containers that end at once are started, their containers
are started one after the other; the rest of each start is not held.
The first start is treated as the test of a refusal: its run waits
again with its attempt unused, and an instance's container is removed
and its start is no crash.

The wait at the gate is at most 15 seconds. A start that waited that
long is refused with `backend.runtime_refused`, as a start under a
standing refusal is: the container it had made, which never started,
is deleted, and nothing is left. No refusal stands for it. A run so
refused waits again with its attempt unused. It is chosen again after
15 seconds, not at once, so that its working copy and its container
are not made anew in a loop while the other start is tested. An
instance's start so refused is no crash. The candidate of a deployment
is asked for once more; when that start waits out the bound too, the
deployment fails with this code, and can be made again. Those who wait
for a page keep waiting while the candidate is asked for once more;
when the second start is refused too they are told the code, and the
next start is asked a moment later. The render of a job's deployment or
rollback is asked once more in the same way, under a new instance id, and its deployment fails
with this code when the second start waits out the bound too. The
wait counts against the instance's `startup_timeout` like the rest of
its start: with the default of 2 minutes the wait never reaches it, and
a `startup_timeout` of less than about 15 seconds can still end such a
start as `instance.readiness_timeout`. While a run's start waits, the
run is shown as `running`, since the Hub stores that before it asks the
backend. A stop of the backend waits for the starts under way, and so
for at most this wait more.

A run stored as `running` of which nothing ran is not lost with the
Hub. The kind writes a note of a run before it makes anything for it,
and removes the note only when the Hub asks for the run's removal,
which it does after the run's end is stored. Immediately before it asks
Podman to start the run's container, after the gate, it writes a mark
beside the note (the empty file `started`), synced to the disk; the
note says that the mark is written. A run was not started exactly when
there is no note of it, or when its note says that the mark is written
and the mark is absent. That holds whatever the Hub that stopped had
made by then: nothing, the working copy, or a container that was never
started, as when the start waited at the gate. The next Hub removes
what was made, queues the run again with its attempt unused, and does
not end it as `run.lost`. The run is not chosen while that removal goes
on.

With the mark present the run counts as started, and is not run again
without its attempt. The one exception is the start let through as the
test of a refusal, described above: it has its mark, and waits again
with its attempt unused. Podman's state of the container is not read for
this question: after a restart of the host, or the loss of the runtime
user's run directory, Podman shows `created` again for a container that
ran. Such a run is given up as `run.lost`, as a run whose container is
gone is. A note written by an earlier build does not say that the mark
is written; its run counts as started too.

All this is so on `podman` only; on the other kinds such a run is lost
as before, because a unit that ran and was cleaned away cannot be told
from none. The note is in the Hub's data directory: a Hub started on
another data directory finds no note, and queues such a run again.

A start that fails after the mark was written may have run for a
moment: Podman answered the start with an error, or the first look at
the container failed. The kind then removes the container and the
run's directories, and keeps the note and the mark, with the run's end
stored beside them as lost. It also keeps the run's directory under
`runs` in the Hub's data directory. The Hub removes all of it after it
stored the run's end. When that removal is not done, because the Hub
stopped or Podman did not answer, the Hub's sweep of left runs finds
the run by that directory, at its start and from time to time, and
removes the note through the backend. So a Hub that stopped before it
stored the failure leaves a run that the next Hub reads as started and
lost; it is not run again with its attempt unused. A start that failed
before the mark ran nothing, and the kind removes its note itself. A
note directory is removed in one step: it is renamed away and then
removed, so a removal that was cut off leaves no mark without its
note.

If a note is left all the same, the space's move to another backend is
refused as busy, and the message says how many of the space's runs are
still noted on this backend. The Hub's log names each removal the sweep
could not do, with the backend's reason. Correct what the reason names
(most often Podman does not answer) and wait for the next sweep, or
restart the Hub, which sweeps at its start. Remove a run's directory
under `podman-runs` by hand only when the run is over and no container
of it is left; remove its directory under `runs` with it.

A start that was already past this gate when the sources were tried
anew, and whose container starts after another start found the refusal,
is under the refusal too. Its container is stopped. A run so stopped
has run: the kind keeps what it made, and the Hub records the run with
`backend.runtime_refused`, not lost, removes it, and tries it again
under the job's `retries`, with one attempt used.

A container of the Hub's can still be found running under a refused
runtime in three cases, all rare. A stop that failed leaves the
container, and the start is then answered as one whose outcome is not
known. A test start whose container could not be inspected while it was
tested decides nothing, and its container runs on. A container found
running at a try and seen by no source is left as it is. The next try
tests the sources on what runs.

The Hub looks every 30 seconds whether a backend refuses its runtime.
While it does, it has the kind try the refusal again at once, then after
10 seconds, doubled each time up to 5 minutes. A try starts no probe and
touches nothing that runs. When an instance or a run of this Hub's runs,
the kind tests the sources on it: the refusal ends if one sees it, and
stands if none does. When nothing of the Hub's runs, the try proves
nothing, and the refusal stands; the kind then lets exactly one start
through as the test, and refuses every other start meanwhile. If a
source sees the test start, the refusal ends and the start goes on. If
none sees it, its container is stopped, the refusal stands until the
next try, and the start counts as not started: a run waits again with
its attempt unused, and an instance's container is removed and its start
is no crash. A test start whose container ended before it could be
tested decides nothing, and the next start is the test. A test start
that failed before its container ran (a keep tag that could not be
added, say) ends as it would without the refusal, and the test is
offered again only at the next try: such a fault costs at most one
start for each try, not every waiting start in turn. The Hub's log says
when a backend begins to refuse, with the reason, and when it no longer
does.

A test start runs the beginning of what it starts. A run that is the
test has its command started, and is stopped after at most a few
seconds when no source sees it. What its script did until then is done:
a file written to the space's data, a request sent. The Hub does not
take the same run as the test at each try when another waits: each
waiting space and variant has its turn, and the test goes to the one
whose turn was longest ago. Runs of one
variant keep their order, so one job with one variant has its oldest
waiting run as the test each time. The event `run.started` is written
at each start, so it repeats for a run that was the test and waited
again; the run's `attempt` in it stays the same.

What a test start left does not cost its run. The Hub stores that the
run waits again, and then removes what the start made, in one try. The
run is not chosen again before that try has answered or failed; other
runs are chosen meanwhile. The Hub sets no time limit of its own on the
removal and never cuts it off: each step of it has the kind's own limit
(a call of Podman's API has `api_timeout`; the removal of the run's
directories, which holds its working copy, has 10 minutes), and a
removal cut off half-way would leave its directory busy until the
hourly housekeeping. When the removal
failed, or the Hub stopped before it, the run's next start removes the
stopped container and the kind's note of it first, and then starts as
the run's first start would. While that removal fails, the start is
answered as busy, and the run is not answered that its id is in use.
Such a run is not lost. It waits, `queued`, with its attempt unused,
and its start is asked again after 30 seconds, then after twice as long
each time, up to 10 minutes. While it waits, other runs of its job
start under `concurrency = "queue"` and `"allow"`. Under
`concurrency = "skip"` it holds its variant, as every unfinished run
does: later requests and firings of the schedule are skipped with
`run.already_active` until it has run or is cancelled. Where the run is shown, it is `queued` with the
reason `backend.runtime_unavailable` and the backend's words; the
reason is known to the Hub that was answered so, and after a restart
only once the run's next start was answered. The event `run.started`
is written for the first of these starts only. The Hub's log names the
cause at each try, as a warning. A run that waits so is ended by
`openseat runs cancel`.

A build is not under this refusal. The step that started a build's
container waits for it through Podman's API and under a time limit, and
what a Hub that is gone left of a build is found by that Hub's own
process, not by a source of liveness of the container. So a build
starts while the backend refuses its runtime.

While the refusal stands, what the kind refuses on that ground left
nothing started, and says so. A run by a schedule, by the API, or a
retry waits, queued, the first attempt as much as a retry, and uses no
attempt, also when the kind refused it just after the Hub had chosen it.
The Hub's log names each run that waits, once, with the refusal. Where
the run is shown (`openseat runs show`, the run of the API), it is `queued`
with the reason `backend.runtime_refused` and a sentence that names the
refusal. The reason is shown only while the backend refuses: it goes
when the refusal ends, also for a run that then waits for something
else. Only a run that the scheduler reached and found held has the
reason. A run behind another waiting run of its variant, or one that a
pass did not come to because `limits.concurrent` was reached, is a plain
`queued` run; so is every run just after a Hub's start, until the first
pass. `openseat run` that waits for its run, and `runs log --follow`,
give no sign of the hold. A job's queue keeps its
usual bound during the wait: with `concurrency = "queue"` or `"allow"`,
requests beyond `limits.run_queue` are refused with `run.queue_full`
until the refusal has ended, and all the runs that waited start then. A
render of a deployment or of a rollback is not held: it is refused at
once, and the deployment or the rollback fails with
`backend.runtime_refused`, as the candidate of a service does; it is
not tried again. Such a render may be the test start, and fails the
same way when no source sees it. A refused start of an instance does
not count as the application ending at its start. The packaged
unit keeps `ProtectProc=invisible`: the signal and the cgroup scope
still see. It also gives the Hub write access to the kind's two roots
(`ReadWritePaths=-/run/openseat-ctr -/var/lib/openseat-podman`, each
ignored where the set-up was not run); `openseat-hub check` says when
either is not writable. A container is deleted by force only when the cgroup source
is in use.

**The installation's label.** The first start makes the file
`podman-installation-id` in the Hub's data directory, written whole (a
temporary file linked to its place, so two starts at once read the same
id); the containers of
this Hub carry the label `hub-<id>` from it. A change of the data
directory's spelling keeps every container. A container with the
`openseat.` labels but another installation's label is foreign: the
note names it, its space is not started, and its space's removal fails
until it is removed by hand.

**Probe containers** carry a label naming the process that made them
(its id, its start time and a random part). The probes of
`openseat-hub check` before the first start carry the fixed
installation label `hub-check`, never one of their own, and the Hub's
housekeeping removes those whose maker is gone. The reserve of probe
containers is counted per process, so a `check` beside a running Hub
can have up to twice that many at once. A service started later
without the set-up's flags is not seen until the record's key changes:
the drift check reads files, not the running service's options. Housekeeping removes the
probes of a maker that is gone, and the probe directories and logs that
are older than 15 minutes and not held by a running probe.

**Instances.** Each instance is one container, `openseat-<instance id>`,
labelled with the Hub's label and the instance's metadata, run as its
space's own container-side id. Its bundle is copied into the kind's
`data` tree for this instance alone, read-only, and removed when it
stops. The Hub's paths in the command, the environment and the working
directory are put in the container's paths. A start with an id that
a running instance or a container of this Hub already holds is refused
before anything is made, and touches nothing of that instance. A stop
sends TERM, waits for the rest of the grace period counted from the
request, then sends KILL; the container is deleted after it ended.
The secrets go in the
environment file of its runtime directory, which the shim reads and
removes; they are not in the container's configuration.

**Gone only on evidence.** An instance is gone when Podman says it
exited or does not know it. When its conmon process is gone, the Hub
deletes the container and counts the instance lost only once its scope
has no process left; until then it is "not decided", and nothing replaces
it. Before such a delete a note of its scope goes into
`podman-deleted/<instance id>` in the Hub's data directory, which no
container mounts, so that a Hub started later still waits for that
scope instead of taking the missing container as gone; the housekeeping
removes the note with the runtime directory once the scope is empty. An
access list or a note that cannot be read is "not decided" too. An API
that does not answer loses nothing. When the runtime user's
manager restarted (the socket is served by another process than before),
the backend looks at every instance again in the same way, and the note
says so with the command below: one whose conmon still runs is kept,
one that cannot be told is "not decided".

**A space's removal** finds what is the space's by ownership: its
containers by its label (this Hub's only), the runtime and socket
directories that give its host id an entry, and its files in the kind's
trees by their owner. While it runs, a start of that space is refused
("being removed"); the mark ends with the removal. A foreign container
of the space fails the removal, and the space is kept. The space's runs
go with it: their log servers stop, and the Hub's notes and scratch of
them are removed; while a note still names the space, the removal's
second look refuses.

## Images

An image is where an app's environment is built and where the app runs.
The operator builds or loads each image as the runtime user and lists it
in `[[images]]`. The Hub never pulls an image: one that is not in the
runtime user's storage is `backend.image_missing`.

**The image contract.** An image the Hub can use:

*   runs the Hub's shim, which is mounted into every container: a glibc
    or musl system with `/bin/sh` is enough, and the image's own entry
    point and command are not used;
*   is built for the host's architecture and for Linux, as the runtime's
    inspect of the image says (`Architecture`, `Os`);
*   has each interpreter `[[images]]` lists for it, at the path given,
    reporting that version to `--version`;
*   has each tool it lists, as a program named after the tool in the
    directory given; a Python environment needs the tool `uv`;
*   carries no label that begins with `openseat.`, and labels of at most
    16 KiB.

A small example, built as the runtime user. What it copies is pinned by
digest, so that a rebuild gives the same image:

```text
FROM docker.io/library/python:3.12-slim-bookworm@sha256:44cf1793efa7c7a476bb0f2cff81443f4a072c90c1cb127e2924933daa3e8c64
COPY --from=ghcr.io/astral-sh/uv:0.8.0@sha256:5778d479c0fd7995fedd44614570f38a9d849256851f2786c451c220d7bd8ccd /uv /opt/uv/uv
```

```toml
[[images]]
name = "python"
reference = "localhost/openseat-python:1"
python = [{ version = "3.12", path = "/usr/local/bin/python3.12" }]
tools = { uv = "/opt/uv" }
```

**The self-test.** When the backend first sees an image id, it starts a
container of the role `selftest` from it: no network, the probes' id, its
own runtime directory and log. The shim inside runs
`<interpreter> --version` and `<tool>/<name> --version` and writes what
it found to the log (at most 256 KiB are read): the image's `os-release`
and each answer. The image is `unusable` when the runtime's inspect of
the id names another architecture or system than the host's (what a
program inside the image says of itself is not evidence), the shim gave
no answer, an interpreter is missing or reports another version, or a
tool does not run. Its platform (the `ID` and `VERSION_ID` of its
`os-release`, each cut to 64 printable characters, and the architecture)
is what its environments are built for.

**The record of an image id.** The verdict is stored with what it was
judged on, one file per id in `<data dir>/podman-images/<id>.json`: the
`[[images]]` entry as it was when the id was first seen, the inputs of the
judgement (that entry, the host's architecture and the self-test's
version), and the verdict. An id is examined once per verdict: again only
when its inputs changed, at `openseat-hub check --again`, or when the
file cannot be read. A self-test the runtime refused or that failed for a
reason of the Hub's own decides nothing and is not stored; the next look
tries again. Builds and starts take the interpreters, the tools and the
paths from this record, never from today's configuration: an entry that
now says otherwise for an id already recorded is said at the start and in
`check`, and the record is kept; to use the new values, build an image
with them (it has a new id) and rebuild the spaces onto it. Two entries
that resolve to one id are refused, naming both.

The Hub records each image id it finds in the store, at its start and
before each deployment to the backend: its name, its platform, and the
interpreters and tools of the record. Images are recorded at the start
and at deployments, not on a schedule of their own; `openseat admin
images` shows them (see "Living with images" below).

**`check`** resolves every listed image, self-tests those not examined
under its own label, prints each with its verdict and what its entry now
says otherwise, and stores nothing. An image a deployment cannot use is a
problem of the check.

**The choice.** A deployment to the backend takes the image the project
file names (`[backend] image`, see [project-file.md](./project-file.md)).
Without one, it takes the first usable image, in the order of
`[[images]]`, with a Python (or R) interpreter that matches what the
bundle's lockfile asks for, or `[runtime] python`. The errors:

| Error | When |
| --- | --- |
| `backend.image_unknown` | No `[[images]]` entry has the name the project file gives. |
| `backend.image_unusable` | The image failed its self-test; the message says why. |
| `backend.image_missing` | The image is not in the runtime user's storage, also when an environment or an instance built on it is used again. |
| `restore.interpreter_unavailable` | No usable image has a matching interpreter; a lockfile that names its language without a version needs an image with that language. |
| `backend.image_unusable` | An R bundle (no R image has been tried on this kind yet), at plan. |
| `plan.tool_unavailable` | The content type runs build steps of its own, which this kind does not run yet, at plan. |

The version records the image's id, and its instances run in that image.

**Finding what an image holds.** `openseat-hub detect-interpreters
--image <NAME>` looks inside the image of an `[[images]]` entry (it needs
the entry's `name` and `reference`; the other keys may be missing). Run
it as the Hub's user, as `check`: the Hub starts a container of the role
`selftest` from the image, which tries the usual paths (`python3.8` to
`python3.15` and `python3`, and `R`, in `/usr/local/bin`, `/usr/bin`,
`/opt/python/bin`, `/opt/conda/bin` and `/opt/R/bin`; `uv` in `/opt/uv`,
`/usr/local/bin`, `/usr/bin` and `/root/.local/bin`). A program counts
only when it ran and said its version. It prints the
entry's `python` and `tools` lines for what ran, as comments what it did
not find, and stores nothing. An R it found is said in a comment and not
listed: the Hub does not run R on a `podman` backend in this release. An
image the runtime does not hold is `backend.image_missing`; nothing is
pulled. The container is waited for as long as every program it tries
may take (the shim gives each 10 s), and its answer is read up to the
size every program's whole output can take. A container that meets
either bound is `backend.image_unusable`, and the message names the
bound it met: the wait, or the size of the answer.

```text
$ openseat-hub detect-interpreters --image python --config /etc/openseat/hub.toml
# Found in the image `python` (localhost/openseat-python:1, id 3f2a9c1d0b7e) by a container of the Hub,
# which tried the usual paths. Put what fits into its [[images]] entry, and
# remove what publishers should not use.
python = [{ version = "3.12", path = "/usr/local/bin/python3.12" }]
tools = { uv = "/opt/uv" }
```

## Living with images

An image's reference, such as `localhost/openseat-python:1`, is a name.
When the operator builds the image again under the same reference, the
reference moves to a new id. The Hub works with ids: a version records the
id it was built on, and its instances and runs start from that id, never
from the reference.

*   **What goes on running.** Instances on the old id go on running. A
    new instance of a version on the old id, such as after a restart of
    the space or of the Hub, starts on the old id. New deployments take
    the new id, after its self-test.
*   **Keep tags.** So that `podman image prune` does not remove an id a
    version still needs, the backend gives each such id a tag of its own,
    `localhost/openseat/keep/<installation>:<id>`, where `<installation>`
    is `hub-` and the installation's id (from `<data dir>/podman-installation-id`).
    An image with a tag is not dangling,
    so `podman image prune` leaves it. An id is kept from the moment it
    is chosen: the tag is added when a deployment chooses the image for
    an environment, before the build starts, and at every start of an
    instance or a run on that id. Each time, the look at the image that
    the start makes anyway decides: when its tags do not name the
    installation's tag, as after a tag removed behind the Hub's back,
    the tag is added (C145(2), C147(2)). The decision is made under a
    lock of that image which the housekeeping takes to remove the
    image's tag, and the start holds it until what it starts exists: a
    tag removed after the start's look is seen, and added again, and the
    housekeeping leaves the tag of an image a start holds, or chose after
    the housekeeping read the ids needed, for its next pass (C148(3)).
    A removal counts once the runtime has answered it, so a start whose
    look was answered while the removal was under way looks again
    (C149(5)). Starts share the lock; the lock of an image that is gone
    is dropped once no start holds it.
    At most one tag call for an image runs at a time, and a start of
    another image does not wait for it. A tag that cannot be added fails the start, the run or the build
    with `backend.runtime_unavailable` before anything is made, which the
    Hub repeats (C147(1)); nothing is used without its tag. So `podman image prune` is safe at
    every step. The backend's housekeeping, at the Hub's start and then
    every hour, only adds a tag that went missing and removes the tags
    of ids no longer needed. An id is needed while a stored version or
    an environment refers to it; the retention of versions decides when
    that ends. The Hub never removes an image, only its own tags.
    `podman image prune -a` and `podman rmi` remove an image with a tag
    too: do not use them on ids a version needs.
*   **Only its own tags.** The backend adds and removes tags only in its
    own installation's name, so two installations that share the runtime
    user and need the same image id each keep their own tag, and one
    never removes the other's. When the store cannot say which ids are
    needed (an error), or says that none is (such as a Hub started on an
    empty database), the housekeeping removes nothing, and says so once
    in its log; the last tags then stay until an id is needed again or
    the operator removes them.
*   **Tags of the old form.** Earlier releases tagged
    `localhost/openseat/keep:<id>` and recorded each id in
    `<data dir>/podman-images/keep-tags.json`. At the first housekeeping
    after the upgrade, the backend gives each recorded id that is still
    needed its new tag first, and only then removes the old one, so the
    image is never without a tag in between. A recorded old tag of an id
    no longer needed is removed, and the record shrinks to what is left.
    An old-form tag it did not record (from another installation, or from
    an earlier database of this one) is left as it is, and
    `openseat-hub check` names it once, with how to remove it.
*   **`openseat admin images`.** For each configured image: the id its
    reference resolves to now (`current`) and its state, and each older
    id of the same name (`older`) while a stored version or an
    environment refers to it. For each id: its platform, the spaces whose
    active version runs on it (`SPACES`), and apart from them the count
    of versions kept on it (`VERSIONS`) and of environments built on it
    (`ENVIRONMENTS`). An id under a name no longer in `[[images]]` is
    listed too, as `older, not configured`. The listing never starts a
    container: an image the backend has not self-tested yet shows the
    state `not examined`; its self-test runs at the next deployment to
    that backend, at the next start of the Hub, or under `openseat-hub
    check`.
*   **Moving spaces to the new id.** `openseat admin rebuild --image
    <NAME>` rebuilds the spaces whose active version runs on an older id
    of the image: each is deployed again, as any rebuild, and the new
    version is built on the current id. Spaces on other images, or
    already on the current id, are not touched. It is refused when the
    current id is not usable (`backend.image_unusable`) or not there
    (`backend.image_missing`), and when no backend has an image of that
    name (`backend.image_unknown`). It does not go with space names,
    `--all` or `--to-backend`.
*   **A missing image.** When an id a version needs is no longer in the
    runtime user's storage (it was removed by hand), the backend says so
    in its log at its next housekeeping, naming the ids. A start, a run
    or a build whose container cannot be made because the image is gone
    finds it at once: after a create that answers "not found", the
    backend asks about the image itself, and only the image's own "not
    found" marks it absent. A later successful start on the id, or a
    successful look at it, clears the mark at once, and a backend that
    is opened again asks again. The spaces whose
    active version is on it show the state `platform_changed` with the
    detail `image_missing`, and an instance or a run on it is refused
    with `backend.image_missing` before anything is made. Load the image
    again (`podman load` of a saved copy keeps its id), or rebuild the
    spaces onto the current id with `openseat admin rebuild --image
    <NAME>`.

**Updating an image, step by step (CUJ-C3).** As the runtime user, and
with an administrator's token for the `openseat` commands:

1.  Build the new image under the same reference:
    `podman build -t localhost/openseat-python:1 .` The reference now
    resolves to a new id. The old id keeps its keep tag; nothing else
    changes for the spaces.
2.  `openseat admin images` shows the new id as `current`, and the old
    id as `older` with its versions and spaces. The new id is
    self-tested when the backend first sees it; its state must be
    `usable`.
3.  `openseat admin rebuild --image python` deploys each space on the old
    id again, one after another. A space that fails keeps what it ran,
    on the old id.
4.  `openseat admin images` now shows no space under `SPACES` for the
    old id. Its versions stay while the retention of versions keeps them
    (`VERSIONS`); the old id is listed with them, and keeps its keep tag,
    until the last one goes. Then the backend removes the keep tag in its
    housekeeping. A rebuild looks at each space again before its turn: a
    space deployed onto the current id meanwhile is skipped, with the
    reason. This second look lasts while the Hub runs: after a restart
    of the Hub, a rebuild under way goes on with the spaces it chose.
5.  The old image is then dangling, and `podman image prune` removes it.
    Running `podman image prune` at any step before removes nothing a
    version needs.

## Environments

An environment is built in its image, in place, in
`<runtime root>/data/envs/<key>`. The image's id is part of the key, so
another image is another environment.

1.  The Hub writes the build's project (the lockfile, the project file of
    a `uv.lock` and the launch scripts) into
    `<data dir>/podman-builds/<build>`. Maintenance copies it into a
    scratch tree `data/envs/build-<build>` and makes `data/envs/<key>`.
    Both belong to the build's own container id: the lowest id of
    `build_uids` that no build holds.
2.  The build's proxy listens on a socket in `<runtime root>/b/<name>`
    that only the build's id may use. A build container has no network.
    `shim relay` inside listens on `127.0.0.1:3128` and passes each
    connection to that socket, so the proxy and its `allowed_hosts` are
    the build's only way out. The build's output goes to a second socket
    there (`l`), which the Hub reads into the build's log
    (`<data dir>/logs/openseat-build-<build>.log`, never mounted) and
    passes on line by line; past 16 MiB it is cut, with a line saying so.
    The only writable mounts of a build are the environment being made and
    its scratch tree; each step's variables come in a file of the scratch
    tree, which the shim reads and removes.
3.  Each step (`uv venv`, then `uv sync` or `uv pip sync`, then the launch
    scripts copied in by the image's Python) runs in a container of its
    own. Each container is checked against its plan before it starts,
    and deleted after it ends. All steps together have `builds.timeout`.
    A build container has `builds.memory` and `builds.cpu`.
4.  Maintenance's `finish-build` checks the tree and makes it the runtime
    user's and read-only. Then the Hub writes its record in
    `<data dir>/podman-envs/<key>.json`.

A failed build removes everything it made. A build the Hub's stop cut
off leaves a note (`<data dir>/podman-envs/building-<key>.json`); the
next build or removal of the key, the housekeeping, or the Hub's next
start removes what it made. A build's id and slot are let go last, once
its containers are confirmed gone and what it made is removed; until
then another build takes the next id. After a restart, the ids that
notes and build containers still name are reserved until the
housekeeping has removed them; they are read before any id is lent,
also to the establishment's probes shaped as a build, and when they
cannot be read the establishment is undecided. The housekeeping also
deletes again a build container whose delete failed, and sweeps the
projects, socket directories and logs of builds that no note names. A
build's scratch tree is made after its note is written and the note is
removed after the scratch tree, so each scratch tree has a note to find
it by. Instances mount the
environment read-only.

A record of an environment that cannot be read, or an answer of
maintenance other than "there" or "not there" when a finished tree is
checked, is an error that removes nothing. A finished environment is
removed only by the removal the Hub asks for, which holds the key's lock
to its end; asked of a backend that is not established, that removal is
an error. Build containers carry their space's label: a build of a space
whose removal began is refused, and a removal fails while a build's note
names its space.

**The builds' own probes.** The builds' protections are established by
probes shaped as a build: run as an id of `build_uids` that no build
holds, without network, with a directory of sockets of the Hub's mounted
read-only. Besides the instances' attempts (but the read-only binds, as a
build writes its environment), `build-outside` tries a direct connection
to the host's listeners and the metadata addresses, which must fail
(`ENETUNREACH`, `EHOSTUNREACH`, `EPERM`, `EACCES` or `ETIMEDOUT`; for an
IPv6 address on a host without IPv6 also `EAFNOSUPPORT`), and
`build-relay` connects to the build's socket, which must be reached. A
protection whose build probe did not run, or could not decide, is pending
for builds; a Hub start then probes again.

Only the cache strategy `none` exists: each build has a cache of its own.
Not yet on this backend, each refused when the deployment is planned: R
environments (`backend.image_unusable`), the build steps of a content
type (`plan.tool_unavailable`); and resolutions of a bundle without a
lockfile. A hold for replacing an environment is refused: nothing is
moved aside on this kind, and the kind never answers that an
environment's platform changed (the image's id is in the key).

## Runs

A run (a job) is one container, `openseat-<instance id>`, like an
instance's. It carries the Hub's label, its space, its instance id, its
version and its run id (`openseat.run`). It runs as the space's own
container-side id, in the image its version records, with that image's
tools, and with the same shape as an instance: the same limits, network
rules, no capabilities, the same `/tmp` and runtime directory.

**The runs' column of the protections.** `admin status`, `admin
backends` and `check` show each protection for instances, for builds and
for runs, and each column gates its own work: an instance starts only
where the instances' column has every required protection, a build only
where the builds' column has, a run only where the runs' column has. A
refusal names the column (`cannot provide for runs: …`). The runs'
column comes from two kinds of attempts:

*   Where a run differs from an instance, from probes shaped as a run:
    `run-write-outside` tries to write into the image's root, a read-only
    tree (as the run's copy of the bundle is) and the Hub socket
    directory mounted in it, and each must be refused (`EROFS`, `EACCES`
    or `EPERM`); `run-log-socket-of-another-space` connects, as another
    space's id, to a socket of the Hub's given to one space as a run's log
    socket is, and must be refused (`EACCES` or `EPERM`). These decide
    `fs_isolation` and `peer_isolation` for runs.
*   Elsewhere, from the instances' attempts, reused by name: the run's
    container is made from an instance's plan (its id, network,
    capabilities, limits and image). The runs' column says so: such a
    protection is `derived` for runs, naming the reuse.

`resource_limits` means the same on every kind (C140): the processor,
the memory and the number of processes of the work. A run's are limited
as an instance's, so the protection is present for runs as for
instances, and the default `isolation.require` refuses no run for it.
Disk use is not part of it.

**A run's trees** (its working copy and its output) are watched while it
runs, not bounded. The shim in the run's container measures each of them
every 5 seconds, by the bytes of its files and its number of entries:
the output against `limits.output_size` and `limits.output_files`, the
working copy against the bundle's limits (`limits.bundle_size`,
`limits.bundle_files`) and the output's together. Past either, it ends
the workload (`TERM`, then `KILL` 5 seconds later, as at the time limit),
says which tree in the run's log, exits with its own status (251), and
writes in its exit record whether the limit ended the workload. The run
is then recorded `run.output_too_large`, the limit's own reason, not a
failure of the content. A workload can exit with 251 by itself: where
the Hub reads the exit record and it says that the limit did not end the
workload, the run fails with exit code 251 (`run.failed`). Where the Hub
cannot read the record (on a real host it usually cannot, see "The end"
below), or the record was written by a shim of an earlier release, the
status decides, and a workload's own 251 is still read as the limit. The
measurement
stops counting once a limit is passed, and a tree deeper than 128
levels, or with a directory the shim cannot read (the workload took the
permission away), is over its limit too. A build's scratch tree is
watched the same way while each step runs, against 16 GiB and 2,000,000
entries (no key of the configuration sets these); a step ended so fails
the build. A build step has no exit record that the Hub reads, so the
message names status 251 and both readings; the build's log has the
shim's line when the limit ended the step.

**A watch is not a bound.** Between two measurements a run can write far
more than its limit, as fast as the disk takes it; and on the `systemd`
kind nothing measures a run's trees before its output is taken. The
remedy, for both kinds, is to give the directory that holds the runs a
filesystem of its own, or a quota: on this kind `/var/lib/openseat-podman`
(or `data/runs` below it), on `systemd` the runs directory of the Hub's
data directory. A full disk there then stops runs, not the host. The
smallest kernel-enforced bound, not built (Q73): a project quota (XFS, or
ext4 with the `project` feature) on `data/runs/<run>` and on each build's
scratch tree, set by the root set-up. `check` prints one line of
information about this (`runs' disk (information)`), never a refusal.

A record of the establishment made by an earlier release has no runs'
column: it is read as pending (`not recorded`), the Hub probes again at
its next start, and until then runs are refused. A record of the release
before this one, whose runs' `resource_limits` was `partial` for the
runs' trees, is probed again too.

1.  **The note.** Before anything is made, the Hub writes a note of the
    run in `<data dir>/podman-runs/<run>/`, which no container mounts:
    the run's space, instance id and time limit. The note is the record
    that the run was started, and it names the run for its space's
    removal. It is removed last.
2.  **The working copy.** The Hub makes the copy of the bundle and the
    parameters' values in its own scratch, and maintenance copies it into
    `<runtime root>/data/runs/<run>/work`, owned by the space's id. A run
    without a working copy gets its own read-only copy of the bundle, as
    an instance does. Its output directory, `data/runs/<run>/output`, is
    the space's and starts empty.
3.  **The log.** The Hub listens on a socket, `l` in the run's socket
    directory (mounted read-only), and appends what comes to the run's
    log file. No file of the Hub's is writable in the container. Past
    the runs' log limit and a margin of 1 MiB (65 MiB in all) the log is
    cut, with a line saying so (`the run's log is cut here, at … bytes`);
    the limit is the runner's own (64 MiB, not a key of the
    configuration file), so the runner sees the log go over it and stops
    the run first. When the run is removed, the Hub stops taking new
    connections to the socket and keeps what is still being sent for 5
    seconds; a writer still connected then is cut, and a line says that
    the end of the log may be missing.
4.  **The time limit.** The shim ends the workload at the run's limit
    (TERM, then KILL after 5 seconds). If the Hub still finds the run
    going 30 seconds after that, it kills the run itself and notes that
    it did.
5.  **The end** is decided from Podman's state of the run's container:
    its exit status, whether Podman saw a kill for memory, and its start
    and end times. The Hub adds what it knows itself: kills for memory in
    the run's scope (noted on disk as soon as they are read, so a restart
    of the Hub keeps them), and its notes of a stop or of its own kill at
    the limit. The shim's exit record is only a claim of the space; it
    counts only where Podman's status agrees with it, and on a real host
    the Hub usually cannot read it at all (the runtime's file, 0640). In
    this order: a run killed because of memory (Podman says so, or the Hub
    read a kill) is `oom_killed`; 137 with neither is a failure with 137.
    A run is `timed_out` when the Hub killed it past its limit, or when
    Podman's own times show that it ran its limit, or ran to within 1
    second of it and ended by `TERM` or `KILL` (143 or 137): Podman takes
    the start time after the workload began, so its measure falls a
    little short of the shim's. The limit compared is the shim's own, the
    run's time limit rounded up to whole seconds: a run of a 2.5 s limit
    that ends by itself at 2.7 s succeeded. A workload that ends by
    itself with 143 or 137 in the last second before its limit cannot be
    told apart from one the shim ended, and is read as `timed_out`: that
    reading blames the limit, not the content. Where Podman's times
    cannot be read, the limit is never believed and the status decides.
    A run that ended by `TERM` or `KILL` at or after its moving deadline
    (see [cluster.md](./cluster.md#the-moving-deadline-of-a-run)) ended at
    the deadline: the deadline is the one the Hub wrote into the file
    beside the run's socket, which the run cannot change, and the end is
    Podman's time of it, carried to the clock from boot (1 second is
    allowed between the two). Where Podman's time of the end cannot be
    read, only an exit record that is read and says so makes it one.
    One the Hub stopped is `stopped`. Status 251 is the watch of the
    run's trees (above): `run.output_too_large`, unless the exit record
    is read and says that the limit did not end the run; then it is a
    failure with 251. Status 0 is a success. `oom_killed`, `timed_out` and
    `stopped` carry no exit status, as on the `systemd` kind. The end is
    written into the note before it is answered, and the same answer is
    given from then on.
    A run Podman does not know is lost only when the scope noted for it is
    empty or gone, or when its note says that nothing was made; while the
    scope still holds processes, or cannot be read, or no scope was noted
    (a Hub that stopped before it noted one, a host whose manager gives
    no cgroup, a run of an earlier release), the run is not decided, and
    its trees are not removed. The scope is noted before the start is
    answered, and a start whose scope cannot be noted fails. The runner
    gives an undecided run up once its time limit is long past. A note of a run that cannot be read is
    an error that `admin status` and `check` name with its path; the
    space's removal waits for it, and the message says what to do.
6.  **The output** of a run that succeeded and is to be kept is packed by
    maintenance into an archive, unpacked by the Hub into the run's
    output directory, owned by the Hub, and checked again there by the
    Hub's own rules. An output with a link leading out, a pipe, a
    set-user-id file or a hard link is refused, naming the entry, and
    nothing outside it is touched. An output over `limits.output_size` or
    `limits.output_files` is refused as too large. Maintenance reports
    which of the two it is in a field of its own, not in words of its
    message. A fault of the Hub's side (no space, an error of reading or
    writing, a time limit) is an error of the Hub that may be tried again,
    never the output's refusal: the run stays as it was, and its output
    in the kind's tree, for the next try; the error names that tree. The
    Hub's own reading of its copy is the Hub's side too. The runner tries
    again, twice as long after each try, up to a minute apart; after five
    failed tries it says the error once in the run's log and the Hub's
    log, and goes on trying. The run stays `running` meanwhile (a cancel
    gives its output up), and is never recorded lost or removed for it.
    The record that the output was taken is written, whole, before the
    run's tree is removed: a Hub stopped at any step of this finds the
    same output, or the same refusal, at its next look. A Hub stopped
    after the runner moved the output to its place, and before it
    recorded the run's end, finds no output left to take in the kind's
    tree; the runner keeps the one it moved and publishes it once.
7.  **Removal** deletes the container its note names, and only when its
    labels name the run, stops the log server, and removes the runtime and
    socket directories, the run's copy of the bundle, the Hub's scratch,
    and then the note. The output handed over lies in the Hub's scratch
    (`<data_dir>/runs/<run>/output`), and goes with it: the runner moves
    it to its place before it asks for the removal, as on every kind. The
    log stays, for the runner's own retention, and so does the published
    output, until retention removes it.

**A run outlives the Hub.** The run does not depend on the Hub's
process. When the Hub stops, the shim keeps the workload running, and
keeps reading its output. While nothing listens on the log socket, that
output is lost; the shim counts the bytes and tries to connect again at
most once a second, when the workload writes. The Hub that starts next
listens again at its first look at the run. On its next connection the
shim first writes a line: `openseat-shim: N bytes of the log were lost
while nothing listened`. So the loss window is from the Hub's stop until
the first write of the workload at least one second after the new Hub
listens. If the workload ends while nothing listens, the shim tries once
more before it exits, within what is left of its 10 seconds for the log
at its end. Those 10 seconds are a bound, not a wait: the shim keeps no
end of the log's pipe of its own past the workload's start, so the copy
ends as soon as the workload's last process is gone. What the stopped Hub had read and not yet written is not
counted by the shim: so the Hub that takes the log up again writes a
line where a gap may be (`openseat: the Hub was not reading this log
between an earlier Hub's stop and …; lines of the run may be missing
here`), and writes it at the end of the log too when the run ended while
no Hub read it. A Hub that is there but does not read (frozen, or
far behind) does not hold the workload either: a write to the log socket
that does not finish within 5 seconds drops the connection, and what was
not written is counted with the bytes lost. A run that is still going when the new Hub looks
is judged as before (its limit included); one that ended meanwhile reads
its end from Podman.

**The cost of the copies (K-15).** The working copy exists twice for a
moment: in the Hub's scratch and in the kind's tree, and the Hub's
scratch copy is removed once it has crossed. A kept output exists three
times at its peak: in the kind's tree, as an archive in an operation
directory, and, while it is unpacked, in the Hub's output directory. The
archive is removed as soon as it is unpacked, and the run's tree as soon
as the output is recorded as taken, when the run is finished (not at its
removal). Each copy takes time as well as disk. The output's limits
(`limits.output_size` and `limits.output_files`) bound the copy; the
tree while the run writes it is only watched (see "A run's trees"
above), and each
crossing may take at most 10 minutes. Leave room on the disk for about
three times the largest output you allow, for each run that finishes at
once.

## Moving between the two kinds

`openseat admin rebuild <SPACE> --to-backend <BACKEND>` moves a space
between a `systemd` backend and a `podman` backend, in either direction
(piece 4.3-K). How a move goes, phase by phase, is in
[cli.md](./cli.md); this part says what the `podman` kind does with the
data, and what crosses.

**Where the data is.** On `systemd` a space's data directory belongs to
the space's user, under the Hub's data directory. On `podman` it is
`data/spaces/<space>` under the kind's tree, owned by the space's
container-side id, mode 0700. Between the two, the data is the *neutral
form* `<data dir>/moving/<space>`, which belongs to the Hub's user. The
helper hands the data over by renaming it there and giving it to the
Hub's user; it takes it back the same way. The `podman` kind copies it
through an archive. There is one whole copy at every moment, and the
kind's note says which (C142(1)):

*   **Hand-over** (the space leaves `podman`): the note says `hand-over`.
    A maintenance container packs the space's tree by the rules of a move
    into an operation directory; the Hub unpacks it, as its own, into
    `moving/.<space>.partial`, checks it again, syncs it to its file
    system, and renames it to `moving/<space>`. The note then says
    `handed-over` (written and synced), and only then does maintenance
    remove the space's tree.
*   **Take** (the space comes to `podman`): the neutral form must be a
    directory of the Hub's user (one the helper handed over), and the
    space's tree here must be absent or empty. The Hub counts the
    neutral form by the rules of a move and checks the room; the note
    says `take`; the Hub makes the space's tree (mode 0700, the space's
    container-side id) and packs the neutral form; maintenance unpacks it
    there, giving every entry to the space's container-side id, and syncs
    the file system before it answers. The note then says `taken`
    (written and synced), and only then does the Hub remove the neutral
    form.

Maintenance writes the archive and the tree to the disk in steps of 16
MiB, because pages that wait for the disk count against the 256 MiB a
maintenance container may use. When such a container still ends with a
status that is not its own (137 is a kill), the error and the Hub's log
say whether the runtime recorded a kill for memory. `journalctl -k` on the
host has the kernel's report.

The note is removed after the last removal. A removal cut off, by a stop
of the Hub or by its own time limit, is continued from the note (see "A
repeat finishes").

**What crosses, and how.** The rules of a move hold in both directions,
applied by the count and again by the packer (C142(3), (4)). From
`podman` the count comes before anything stops. From `systemd` there is
no count (the helper cannot count): the rules refuse at the take on
`podman`, after the space has stopped and been handed over, and the move
is undone. This is the same departure as for room (see "The cost of the
copies"), until the helper counts:

| What | Rule |
|---|---|
| Permission bits | Kept |
| Set-user-id bit, and the set-group-id bit of a file | Refused, naming the entry |
| Set-group-id bit of a directory | Kept by the `podman` kind. The helper keeps only the permission bits when it gives the tree to the Hub's user or back, so the bit does not survive the `systemd` side (where a space cannot set it anyway) |
| Sticky bit | Dropped |
| Owners and groups | Not carried: every entry becomes the receiver's, the Hub's user in the neutral form, the space's container-side id on `podman`, the space's user on `systemd` (the helper) |
| Symbolic links | Kept as links, their targets untouched and never followed; a target of more than 100 bytes is refused |
| Names | At most 255 bytes from the top; a control character is refused |
| Hard links (a file with two names) | Refused by the `podman` kind, naming the entry. The helper accepts names within the tree, so a space that has them moves to `podman` only once each file has one name: the take refuses it, and the move is undone |
| Pipes, sockets and devices | Refused by the `podman` kind; the helper refuses pipes and devices and accepts sockets, which the take then refuses |
| Sparse files | The holes are written out as zeros; more than 64 MiB of holes in all is refused |
| Modification times | Kept for files, directories and links, to the second. Times before 1970 and parts of a second are not carried: such a time arrives as 1970 or cut to the second |
| Extended attributes and ACLs | Attributes of the `user` and `trusted` namespaces and POSIX ACLs (access and default) are refused by name, in both directions. Other attributes (such as `security` labels) are neither carried nor refused. The helper, giving the data to the Hub's user, removes POSIX ACLs and refuses attributes of the `user` and `trusted` namespaces |
| A single file | Less than 8 GiB (8,589,934,592 bytes), the most the archive's header holds. A larger file is refused by name (from `podman` before anything stops, from `systemd` at the take); no size is ever cut (Q74 leaves larger files to the owner) |
| Size | At most 64 GiB of file content, 1,000,000 entries and 128 levels; more is refused, as a limit |

An archive that goes on after its end marker is refused, as is a size
the header cannot hold. A refusal names the entry and says whether the
content or a limit refused it; the Hub decides by the archive's typed
answer, never by the words. A refusal changes nothing: what the
operation made is removed, the data stays where it was, and the move is
undone. An entry the Hub's user cannot read in the neutral form (a file
or a directory without read permission for its owner) is refused too:
give it that permission first. These rules hold for moves only; other
crossings (runs' trees, bundles) keep their own.

**A failure says what it left (C142(5)).** A hand-over or a take that
failed and removed all it made answers a typed refusal: no space
(`storage.no_space`), a limit of time, or the reason of the archive. The
frame then gives the space back at once. Only a failure that may have
left something is tried again.

**A repeat finishes.** Each operation writes its note,
`<data dir>/podman-moves/<space>`, before its first change, and removes
it after its last. Asked again, after a lost answer, an error or a stop
of the Hub, an operation reads its note and finishes:

*   `handed-over`: the neutral form is whole; a repeated hand-over, or an
    undo (a take), only continues removing the space's tree here, and
    never reads or removes the neutral form.
*   `taken`: the space's tree here is whole; a repeated take, or an undo
    (a hand-over), only continues removing the neutral form first.
*   `hand-over`: the copy being made is partial; it is removed, and the
    space's tree, which is whole, stays. When the neutral form is in
    place already (it is renamed there only once whole), a repeat goes on
    to `handed-over`, and an undo removes the neutral form and keeps the
    space's tree, with no copy back.
*   `take`: the space's tree here is partial; it is removed and the take
    starts again from the neutral form, which is whole until the take
    ends.

A state the note does not explain (a whole copy missing where the note
says it must be) is an error that names the note and the paths, and
nothing is removed: the note and any partial copy stay for the operator
(C144(4)). Without a note, data here and a neutral form together are
such a state too (C145(1)): a start after the hand-over, a removal that
was not durable or a note removed by hand can leave it. The hand-over
and the take refuse it naming the neutral form, never as "nothing
changed", and both copies stay: the frame keeps the space held and asks
again until the operator has removed the copy that is not the space's.
An empty directory beside the neutral form is the hand-over done. While
a note or the neutral form is there, the space's emptiness is not
answered, and while a note is there its size is not either: its move is
not finished. So an undo ends with "the data never left" only where
neither exists. A note that cannot be read is an error that names its path,
never read as "nothing changed". Notes are read with a bound, and their
directory must be the Hub's user's with no access for others (mode
0700).

**What holds a move.** A container of this Hub's that names the space
(a stopped instance's container is deleted by its stop), a note of a run
or a build of the space (one that cannot be read counts as the space's,
C139(5)), or a removal of the space under way makes the data `busy`:
the move asks again, and is held while it stays so. A container that
is not this Hub's and names the space or runs as its id is never
touched, and the move is refused while it is there. Ids and slots are
let go only once containers are confirmed gone; a container not seen
is not taken for gone.

**The kind holds what the frame holds (C142(7), C145(1)).** While a note
of a space's move exists, the `podman` kind itself refuses a start, a
run, a build, the preparation of the space's data and the removal of
that space (`backend.runtime_refused`, saying what the note says; `busy`
while an operation of the move runs), also after a restart of the Hub
and before the Hub takes the move up again. While the neutral form
`moving/<space>` exists it refuses the same but the removal, as the
helper does, saying that the space's data is in the middle of a move:
the space's data is not simply here then. What the owner is told names
the space and the state; the path of the note or of the neutral form
is in the Hub's log (C147(3)). So it is for a note that cannot be
read: the owner is told that the note of the space's move cannot be
read and that nothing was started; the path and the reason are in the
Hub's log (C148(4)). The removal of a space, and the look whether its
data is empty that a deletion makes, are refused in the same words,
without a path (C149(6)). An error of a move's steps can become a
deployment's failure and a line of its log, which the owner reads. No
such error names a path of the host (C157(1), C159(1)). The rule is
applied once, where the answer of a step leaves the `podman` kind:
where the error named a path, the owner reads `(a path on the host;
the Hub's log names it)` in its place, and the Hub's log has the
message with the path, and the detail as it was where a path stood in
it. This holds for every step of a move: the look at the space's data,
the hand-over, the take, the count of the data and the look at the
room, and the preparation and the removal of a space's data where a
move asks for them (C160(1)). Asked for by a deployment, a run or a
deletion that is no move, the preparation and the removal answer as
before. A directory of the host is taken out only where a path begins:
a relative name of the owner's, such as `docs/data/x.csv`, stays whole
also when `/data` is a directory of the host. An address `unix://` or
`file://` with a path of the host is taken out whole, and `~/` begins
a path (C160(2)). An address of another scheme that names no host, such
as `http+unix:///run/x.sock`, holds a path of the host too: the path
after `://` is taken out and the scheme stays. A path also begins after
a line break, a tab or a carriage return that a program wrote out as
`\n`, `\t` or `\r` in a quoted message (C161). `openseat-hub check` names the path of a note
that cannot be read. These refusals, and a keep tag that
cannot be added (C141(1)), come before anything is made, and say so
(C147(1)): the Hub tries such a run again under the job's `retries`,
with one attempt used and no unit of unknown state, and a refused start of an instance does
not count as the application ending at its start (no crash loop, and a
deployment's candidate fails with the refusal's own code). A start, a run, a build or a preparation is registered
before it looks, under the lock a move's operation takes its hold with,
so the two always see each other: a move's operation waits for one that
passed its look. The count before a move holds nothing of this
(C144(1)): it runs while the space still serves, and its starts, runs
and builds go on; only the move's own operations wait for the count. The
hand-over counts the stopped space again before it copies. A note of a space that no longer exists is named by
`openseat-hub check` and removed by that space's removal. A neutral
form of a space on this backend with no note here and no move of the
space under way (a removal that was not durable, a note removed by hand)
is named by `openseat admin status` and `openseat-hub check` with its
path (C147(4)): its space starts nothing until the operator decides
which copy is the space's. `check` reads no moves from the database and
names it with that condition. The removal's
maintenance container mounts the kind's whole `data/spaces` directory,
not only the space's tree: a tree cannot be removed through a mount of
itself (it is the mount point), and its parent must be writable to
remove it. This is not narrowed.

**The cost of the copies (K-15).** On `podman` a moved space exists twice
for a while: as the archive in `/var/lib/openseat-podman/transfer` and as
the unpacked copy (in the kind's `data` tree for a take, in the Hub's
`moving` directory for a hand-over). Before anything stops, the backend
the space leaves counts its data, and each backend checks room for those
copies in both directions (an undo moves the data back): the free space
of each file system, the places on one file system counted together. The
count is an estimate (C142(6)): the bytes of the files, plus 5 KiB for
each entry (the archive's header and padding, and a block of the file
system). A file that disappears while it is counted is left out, not
refused: the space may be running. A `podman` backend counts by a
maintenance container that walks the tree by the rules of a move and
changes nothing; it also refuses, before anything stops, a tree that
would not cross. The time limit of a crossing grows with the estimate:
30 minutes, plus a second for each 8 MiB.

A `systemd` backend does not count (the helper renames within one file
system and has no operation that counts). A move from it therefore
departs from K-15: nothing is checked before the space stops; the take
on `podman` checks its own room from the neutral form, and a take
without room is a refusal that gives the space back to `systemd`
(C142(6)). This holds until the helper counts. A move without room ends
with the words of `storage.no_space`, naming the file system and what it
lacks. Leave room for about twice the largest space you move on the file
systems of `transfer`, `data` and the Hub's data directory.

**After a move.** The space starts on its new backend as any new
version does: on `podman` with the image its version was deployed on
(the version records its backend and its image together). Its keep
tag is the backend's, as for any version (C141(1)); a move adds none of
its own. Nothing of the move stays: the operation
directories, the neutral form and the note are removed. What a move
could not remove on the backend it left is named by `openseat admin
status` and removed later.

## When Podman refuses to work after a restart

A restart of the runtime user's manager (`systemctl restart
user@<uid>.service`, `loginctl terminate-user`, or lingering switched off
and on) stops every container, and Podman then refuses to remove them
until `podman system migrate` runs (R3). The Hub never runs it itself.
Print the command and run it as root:

```bash
openseat-hub containers recover --print
```

It prints one line:

```text
systemd-run --quiet --wait --pipe --collect --uid=openseat-runtime -p IPAddressDeny=any -p RuntimeMaxSec=600 -p Environment=XDG_RUNTIME_DIR=/run/user/<uid> -p Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/<uid>/bus -p Environment=CONTAINERS_CONF=/etc/openseat/podman-containers.conf -p WorkingDirectory=/ /usr/bin/podman --default-mounts-file=/etc/openseat/podman-mounts.conf system migrate </dev/null 2>&1 | tr -cd '[:print:]\n'
```

It runs Podman as the runtime user, as a service of the system, with the
same configuration file and mounts file as the API service, so that it
sees the same store. Whatever that user's configuration says can act only
as that user, reaches no address, and ends after ten minutes (see "What
the rules cover"); `--collect` leaves no failed unit behind. Its
standard input is `/dev/null` and its output goes through a pipe: with
`--pipe`, systemd hands the service the caller's descriptors 0, 1 and 2.
A descriptor of root's terminal in a process of the runtime user would
let that user read what root types, write to the terminal directly, and
change its settings. (Typing into root's shell with `TIOCSTI` is not
the danger: the service has no controlling terminal, and the kernel
refuses that without `CAP_SYS_ADMIN`.) Through the pipe it holds none;
`tr` drops control characters, so its output cannot drive root's
terminal either. The exit status shown is `tr`'s; read Podman's output.
Tried (R3-recover), with an earlier form of this line.

## The undo

```bash
openseat-hub containers setup --print --undo > podman-undo.sh
bash podman-undo.sh
```

It removes the Hub's containers (those with the label `openseat.hub`;
Podman is run with the API service's configuration file and mounts file,
so that it sees the same store), stops Podman's API service, turns lingering off, stops the runtime
user's manager and waits until it has no process (and so for the
manager of every other user id whose drop-ins of the set-up's it finds,
also when the user is gone: `userdel -f` leaves a lingering manager and
its containers running), then removes the
drop-ins in its home that the set-up wrote and the socket's link, its own
lines in `/etc/cron.deny` and `/etc/at.deny` (and no other line; the file
itself only when the set-up made it, as its state file records, and
nothing else is left in it), stops,
disables and removes the runtime root's mount unit, then the two
directory trees, the socket's directory (the one the set-up's
`tmpfiles.d` file names, and only when it is the runtime user's), the
`tmpfiles.d` file, the set-up's drop-ins for `user@<uid>.service` and
`user-<uid>.slice` (found by the set-up's mark on their first line, for
every numeric id, so also when the user is already gone),
`/etc/openseat/podman-containers.conf`, `/etc/openseat/podman-mounts.conf`,
`/etc/openseat/podman-setup` and `/etc/openseat/podman-setup.state`. Everything under
`/var/lib/openseat-podman` is removed with it, the spaces' data included.

The directory of the backend's volumes,
`<storage.volumes_dir>/podman/<name of the entry>`, is removed only when it
is empty. When it holds volumes it is left and named: copy what you need,
and remove it before you remove the user `openseat-runtime`, whose
subordinate ids own the files.

It leaves the user `openseat-runtime`, its group, its home (with Podman's
storage) and its subordinate ids, and names them: files may still be owned
by them. To remove them as well:

```bash
userdel --remove openseat-runtime
groupdel openseat-runtime   # if it is left
```

Remove the home with the user (`--remove`): a set-up run later refuses
to make the user again over an old home.

Then check `/etc/subuid` and `/etc/subgid`.

The Hub's own directories are not touched. Links the Hub made from its log
directory into `/var/lib/openseat-podman/logs` are left behind,
pointing nowhere.

In the research runs the undo, done by hand, left every path of the
package as it was before the set-up (ZU1).

## What was not tried

*   [Volumes](#volumes) on a host as it ships. They were tried on a real
    Podman 4.9.3 with crun 1.14.1 on Ubuntu 24.04, x86_64, in a systemd that
    ran in namespaces of a machine without cgroup v2 controllers. For that
    run the check of the controllers was taken out of the printed set-up, the
    limits for memory, CPU and processes and the setting of
    `ping_group_range` out of the containers, and the metadata addresses of
    IPv6 did not count, because that machine has no IPv6. Shown there: what
    the section `VOLUMES` of `tests/research/podman-43f.sh` checks (`VOL-*`
    lines): the ids and groups inside a container, what Podman's inspect says
    of the groups, a mount that is read-only, `/mnt` of the image hidden, an
    image with a link in place of `/mnt` or with a group whose name is a
    number, a socket and a pipe, a deadline, and the way from version 1 to
    version 2 with an app running. Through a whole Hub, jobs shared a volume,
    and a volume of this backend was refused to a space on a `systemd`
    backend. The section `VOLUMES` has not yet run with nothing taken out.
*   Not shown for volumes on any host: applications with an environment that
    is fetched (the FastAPI spaces of `e2e_volumes`), a hard quota on this
    backend, a network file system whose server is gone, a volume with some
    million files against the 300 seconds, and the removal of a volume that
    is over its quota and holds nothing but directories too deep to be
    removed in place: the refusal of the moves was simulated.
*   Volumes with SELinux in enforcing mode. The Hub asks for no change of
    labels. A container may then use a volume only when the directory of the
    volumes has a label for the files of containers (`container_file_t`)
    without categories, for example with a rule of `semanage fcontext` and
    `restorecon`. Whether this is enough when the containers have different
    categories was not tried.

*   Images and environments (piece 4.3-G) on a real Podman: the
    self-test, a build with `uv` through the relay and the proxy,
    `finish-build` on a real environment, and an instance that runs in
    it. They were tried against the fake Podman only.
    `tests/research/podman-43f.sh` holds the real checks (`IMG-*` and
    `ENV-*` lines).

*   Living with images (piece 4.3-I) on a real Podman. They were tried
    against the fake Podman only. `tests/research/podman-43f.sh` holds
    the real checks (section `LIVE`, `CUJ-*` lines). They cover the
    backend alone, not a whole Hub: the keep tag added by the start of an
    instance, with no housekeeping; a real `podman image prune` with no
    container on the old id, so that only the keep tag holds it (the
    check fails without the tag, and a dangling control image shows that
    the prune removes what nothing holds); a new instance on the old id
    after the reference moved; the old id's keep tag removed once only
    the new id is needed; and an image removed by hand found absent.
    They do not cover `openseat admin images`, `openseat admin rebuild
    --image`, a deployment's build, or the store's list of needed ids:
    the whole journey through a Hub is piece 4.3-L's.
    `detect-interpreters --image` was not run on any image.

*   CUJ-C3 through a running Hub (piece 4.3-L, C141(5)): `admin images`,
    `admin rebuild --image`, the store's ids needed and the keep tags
    against a real `podman image prune`, step by step as above. The
    Hub's test `e2e_images` and the section `CUJ` of
    `tests/research/podman-43f.sh` (`CUJ-HUB-*` lines) hold the checks;
    they have not run yet.

*   The neutral suite on this backend (piece 4.3-L): the end-to-end tests
    of the Hub with `OPENSEAT_TEST_BACKEND=podman`, section `NEUTRAL`
    (`NEUTRAL-*` lines); what it leaves out, and why, is in
    [platforms.md](./platforms.md). It has not run yet.

*   Moves (piece 4.3-K) on a real host: a space with data moved from
    `systemd` to `podman` and back, the refusals of each side, and the
    count and room before the stop, a failure of the `podman` hand-over
    past the count and of the helper's take, and a Hub killed while the
    `podman` take is under way, whose restart repeats that take before
    the undo. They were tried against the fake Podman and the fake
    backends only. `tests/research/podman-43f.sh`
    holds the real checks (section `MOVE`, `MOVE-*` lines, from the
    Hub's test `e2e_move`).

*   Runs (piece 4.3-H) on a real Podman: a run's end as Podman reports
    it (its exit status, its times and its word on a kill for memory),
    the log socket across a Hub restart, a log over its cap, and the
    output's crossing. They were tried against the fake Podman only.
    `tests/research/podman-43f.sh` holds the real checks (section `RUNS`,
    `RUN-*` lines).

*   The backend of piece 4.3-F on any host with Podman: everything in
    "The backend at work" was tried only against a fake Podman, the
    sources of liveness and the cgroup paths Podman reports included.
    `scripts/podman-tests.sh` (and `tests/research/podman-43f.sh`) holds
    the checks that need a real one; neither has run yet.
*   This script, as printed, to its end on any host. The research script runs it
    (section Z, twice, and ZU), but has not yet been run since. Until
    the CI job `podman` of piece 4.3-F exists, the set-up runs only in
    the research job, not in `scripts/host-tests.sh`.
*   Step 9 (C113): that a container made through the API takes nothing
    from the runtime user's own `containers.conf`, the system's
    `containers.conf` and `mounts.conf`, a hook or a proxy, and that it
    carries the annotation. The research script's section CF tries these
    but has not been run.
*   Steps 11 and 12, the slice's rules, the refusal of allow lists, the
    refusal of waiting cron and at jobs, and the tmpfs's limits and user
    quotas (sections N6 and RQ of the research script).
*   cronie, and any cron or at but Debian's and Ubuntu's.
*   A boot where the runtime root's mount fails.
*   The metadata addresses but AWS's and the link-local ones: no runner
    of another provider.
*   A real reboot of a host with the backend.
*   IPv6 address rules; a firewall; a real local network.
*   SELinux; Debian 13 and Podman 5; hosts of the RHEL family.
*   `hidepid` on `/proc`.
