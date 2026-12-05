# The `podman` backend: setting up the host

The `podman` backend runs each app in a rootless Podman container. Podman
runs as a user of its own, `openseat-runtime`, not as root and not as the
Hub's user. This page says how to prepare a host for it, how to undo that,
and what to do when something goes wrong.

**Status.** The host set-up exists, and `hub.toml` can describe the
backend: a `[[backends]]` entry of kind `podman` with its
`[backends.podman]` table and `[[images]]` (see
[configuration.md](./configuration.md#backendspodman)). The backend that
uses them does not exist yet: a Hub with such an entry refuses to start,
and starts no container. The set-up takes the socket, the runtime user
and `accept_version` from the entry, and the defaults below without one.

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
in the research runs, written down as a script.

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
    tried. Hosts of the RHEL family are not promised.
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
`isolation.uid_range`, `server.data_dir` and `server.keys_dir` from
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
| 11 | Adds the runtime user to `/etc/cron.deny` and `/etc/at.deny` (made when absent; one line, under a comment of the set-up's; no other line changes). Refuses the user named in `cron.allow` or `at.allow`, or a crontab of its own | A cron or at job would run outside the user's manager and slice, so without the address rules | C115(5). Planned; the research script tries it (N6-cron, N6-at) |
| 2 | Gives that user 65,536 subordinate user and group ids, with `usermod --add-subuids --add-subgids` | Each space and each build gets a host id of its own inside that range | Tried (U1, I1) |
| 3 | `loginctl enable-linger openseat-runtime`, then checks that the user's manager runs with the controllers `cpu`, `memory` and `pids`, and swap accounting | The user gets a manager, and so a control group with limits, without logging in | Tried (U2) |
| 4 | A drop-in `/etc/systemd/system/user@<uid>.service.d/openseat.conf` with `Delegate=cpu memory pids` | Limits on memory, CPU and processes | Tried (U2, C-E9) |
| 5 | A drop-in `user@<uid>.service.d/openseat-network.conf`, and the same rules in `/etc/systemd/system/user-<uid>.slice.d/openseat-network.conf`: `IPAddressDeny=` the link-local ranges of both families, the metadata addresses `fd00:ec2::254` and `100.100.100.200`, and every address of this host but loopback; `IPAddressAllow=169.254.1.1/32`. Then `systemctl daemon-reload`, and a check that every entry is in force on both units | A container with network access reaches no address of this host and no cloud metadata service, as on the `systemd` backend. The slice also covers the user's processes outside its manager (a session, `su`) | Tried for IPv4 on the manager (N6); the slice is planned (N6-session) |
| 12 | A tmpfs of its own at `/run/openseat-ctr`: the unit `/etc/systemd/system/run-openseat\x2dctr.mount`, enabled (at every boot) and started. Size 512 MiB, 1,048,576 inodes, `nosuid,nodev,noexec`, mode 0710; where the kernel's tmpfs takes user quotas, also 64 MiB and 163,840 inodes per user. Without quotas it says so (a WARNING). Refuses to change the mount while it is mounted | What containers write at run time cannot fill the host's `/run` | C115(2). Planned; the research script tries it (RQ) |
| 6 | A drop-in for the user's own `podman.socket`: the socket at `/run/openseat-podman/podman.sock`, mode 0666, no group. Written as that user, in its home | The Hub's user connects to Podman's API. Its directory is the runtime user's and the group `openseat`'s, mode 0750: **every member of the group `openseat` can use Podman's API**, and so start containers as the runtime user. Add no one to that group | Tried (A7, A8) |
| 7 | Checks the socket's directory: its name starts with `openseat-` and it lies directly under `/run`, and it does not exist yet or is the one this set-up made (named by the set-up's `tmpfiles.d` file). Then writes `/etc/tmpfiles.d/openseat-podman.conf` with the kind's directories (below), and runs `systemd-tmpfiles --create` of that file | The directories exist at every boot, with owners and modes that keep everyone else out. tmpfiles would hand any directory it names to the runtime user, so it may name no one else's | Tried (Z1, F8, A9); the check is C115(3) |
| 8 | Clears `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS` from the user manager's environment when they belong to another user, and names the file that set them | On the runners `/etc/environment` set them, and Podman's service then failed | Tried (U0) |
| 9 | Writes `/etc/openseat/podman-containers.conf` (root's, 0644) with `base_hosts_file = "none"`, the one value of Ubuntu's own file (`default_sysctls`), `http_proxy = false`, `hooks_dir = []` and the annotation `io.openseat.containers-conf` (the set-up's version), and an empty `/etc/openseat/podman-mounts.conf` (root's, 0644). A drop-in for the runtime user's `podman.service` sets `Environment=CONTAINERS_CONF=/etc/openseat/podman-containers.conf` and replaces `ExecStart` with `/usr/bin/podman --log-level=info --default-mounts-file=/etc/openseat/podman-mounts.conf system service`. Then checks the files' owners and modes, that the mounts file is empty, the service's environment (only `CONTAINERS_CONF` and Ubuntu's `LOGGING`), its command, that it has no environment file, and that the manager's environment has no `CONTAINERS_` variable. An API service that runs with another file, another command or another `CONTAINERS_` environment, or that ran before the file changed, is stopped (the socket starts it again; no container stops) | Podman's API reads this file and no other `containers.conf`, so no other file can add limits, annotations, volumes or devices to a container, or switch a protection off. Nothing of the host's `/etc/hosts` is copied into containers | C113. Planned; the research script tries it (CF) but has not been run since |
| 10 | Writes the set-up's version to `/etc/openseat/podman-setup` | The Hub tests the protections again when the set-up changes | Planned |

The steps run in the order 1, 11, 2, 4, 5, 12, 7, 3, 8, 9, 6, 10: the
drop-ins must be in place before the manager starts, the runtime root's
tmpfs before the directories in it, and the socket's directory before the
socket.

**The order at boot.** The mount unit has no default dependencies and is
ordered `Before=local-fs.target systemd-tmpfiles-setup.service`; it is
wanted by `local-fs.target`. `systemd-tmpfiles-setup.service`, which
applies `/etc/tmpfiles.d/openseat-podman.conf` at boot, runs after
`local-fs.target`. So the directories `i`, `h` and `b` are made on the
tmpfs, never on the host's `/run` below it.

**The subordinate range.** The range starts at 1,000,000, or 1,000,000
plus a multiple of 65,536: the lowest such start where it overlaps no
other user's range in `/etc/subuid` or `/etc/subgid`, no id of the helper
(`isolation.uid_range`), and no user or group id of the host. When the
user already has a range, the script keeps it if it is one range of
65,536 ids, the same for users and groups, and overlaps none of those. Any
other range is refused; remove it with `usermod --del-subuids
--del-subgids` and run the script again.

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
carries the annotation `io.openseat.containers-conf` with the set-up's
version; one without it was not made under this file. Still read:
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

**`/transfer` is sticky (3730).** The runtime user may create entries
there, but may neither remove nor rename the Hub's, and cannot list it.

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
is held to **64 MiB and 163,840 inodes** there: the Hub's user owns the
three directories of every container (153,003), so the limit per user is
that need, and one space's ids can use at most an eighth of the blocks
and a sixth of the inodes. Without user quotas the set-up prints a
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
Planned: before it starts a container with network access, the Hub
compares the host's addresses with the rules, and refuses the start while
one is missing, naming the address and this command. Containers that run
keep running.

The rules for IPv6 addresses were not tried: the runners had no IPv6
route. On a host with IPv6, the Hub's own test of the network decides
(planned).

**A limit: addresses that change by themselves.** IPv6 temporary
addresses (privacy extensions) rotate, often daily, and an address from
a provider's DHCP may change. The rules hold the addresses at the time
they were printed, so a new address is reachable from containers until
the rules are printed and run again. The Hub cannot change the host's
rules itself. Planned (4.3-F): the Hub compares the rules in force with
the host's addresses before each start of a container with network
access. On a host with rotating addresses, switch temporary addresses
off for this purpose (`net.ipv6.conf.*.use_tempaddr = 0`) or expect such
refusals.

**What the rules cover.** They are on the runtime user's manager and on
its slice: everything it starts, and its sessions. Its cron and at jobs
are refused (step 11). A system unit that root starts as that user
(`systemd-run --uid`, a unit file with `User=`) is outside both and is
not covered: only root can make one, and the rules guard against the
runtime user, not against root. The recovery command below is such a
unit; it runs only `podman system migrate`, which reaches no network.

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
systemd-run --quiet --wait --pipe --uid=openseat-runtime -p Environment=XDG_RUNTIME_DIR=/run/user/<uid> -p Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/<uid>/bus -p WorkingDirectory=/ /usr/bin/podman system migrate </dev/null
```

It runs Podman as the runtime user, as a service of the system, with no
terminal of root's. Whatever that user's configuration says can act only
as that user. Tried (R3-recover).

## The undo

```bash
openseat-hub containers setup --print --undo > podman-undo.sh
bash podman-undo.sh
```

It removes the Hub's containers (those with the label `openseat.hub`),
stops Podman's API service, turns lingering off, stops the runtime
user's manager and waits until it has no process, then removes the
drop-ins in its home that the set-up wrote and the socket's link, its own
lines in `/etc/cron.deny` and `/etc/at.deny` (and no other line), stops,
disables and removes the runtime root's mount unit, then the two
directory trees, the socket's directory (the one the set-up's
`tmpfiles.d` file names, and only when it is the runtime user's), the
`tmpfiles.d` file, the drop-ins for `user@<uid>.service` and
`user-<uid>.slice`, `/etc/openseat/podman-containers.conf`,
`/etc/openseat/podman-mounts.conf` and `/etc/openseat/podman-setup`. Everything under
`/var/lib/openseat-podman` is removed with it, the spaces' data included.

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
directory into `/var/lib/openseat-podman/logs` (planned) are left behind,
pointing nowhere.

In the research runs the undo, done by hand, left every path of the
package as it was before the set-up (ZU1).

## What was not tried

*   This script, as printed, on any host. The research script runs it
    (section Z, twice, and ZU), but has not yet been run since. Until
    the CI job `podman` of piece 4.3-F exists, the set-up runs only in
    the research job, not in `scripts/host-tests.sh`.
*   Step 9 (C113): that a container made through the API takes nothing
    from the runtime user's own `containers.conf`, the system's
    `containers.conf` and `mounts.conf`, a hook or a proxy, and that it
    carries the annotation. The research script's section CF tries these
    but has not been run.
*   Steps 11 and 12, the slice's rules, and the tmpfs's limits and user
    quotas (sections N6 and RQ of the research script).
*   A real reboot of a host with the backend.
*   IPv6 address rules; a firewall; a real local network.
*   SELinux; Debian 13 and Podman 5; hosts of the RHEL family.
*   `hidepid` on `/proc`.
