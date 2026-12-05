# The `podman` backend: setting up the host

The `podman` backend runs each app in a rootless Podman container. Podman
runs as a user of its own, `openseat-runtime`, not as root and not as the
Hub's user. This page says how to prepare a host for it, how to undo that,
and what to do when something goes wrong.

**Status.** The host set-up exists. The backend that uses it does not yet:
a `[[backends]]` entry of kind `podman` is still refused, and the Hub
starts no container. Until then the set-up uses the defaults below and
nothing in `hub.toml` changes them.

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
    names that exact version with `accept_version`, which a later piece
    adds. Debian 13 (Podman 5.4) is not supported yet: it could not be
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
| 1 | Makes the group `openseat-runtime` and the system user `openseat-runtime` in it, with the home `/var/lib/openseat-runtime` (0700) and no login shell. Refuses a user that is in the Hub's group `openseat`, has another home or another primary group | A user of its own for Podman. In the Hub's group it could read the Hub's files | Tried (U1) |
| 2 | Gives that user 65,536 subordinate user and group ids, with `usermod --add-subuids --add-subgids` | Each space and each build gets a host id of its own inside that range | Tried (U1, I1) |
| 3 | `loginctl enable-linger openseat-runtime`, then checks that the user's manager runs with the controllers `cpu`, `memory` and `pids`, and swap accounting | The user gets a manager, and so a control group with limits, without logging in | Tried (U2) |
| 4 | A drop-in `/etc/systemd/system/user@<uid>.service.d/openseat.conf` with `Delegate=cpu memory pids` | Limits on memory, CPU and processes | Tried (U2, C-E9) |
| 5 | A drop-in `user@<uid>.service.d/openseat-network.conf`: `IPAddressDeny=` the link-local ranges of both families and every address of this host but loopback; `IPAddressAllow=169.254.1.1/32`. Then `systemctl daemon-reload` | A container with network access reaches no address of this host and no cloud metadata service, as on the `systemd` backend | Tried for IPv4 (N6) |
| 6 | A drop-in for the user's own `podman.socket`: the socket at `/run/openseat-podman/podman.sock`, mode 0666, no group. Written as that user, in its home | The Hub's user connects to Podman's API | Tried (A7, A8) |
| 7 | `/etc/tmpfiles.d/openseat-podman.conf` with the kind's directories (below), then `systemd-tmpfiles --create` of that file | The directories exist at every boot, with owners and modes that keep everyone else out | Tried (Z1, F8, A9) |
| 8 | Clears `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS` from the user manager's environment when they belong to another user, and names the file that set them | On the runners `/etc/environment` set them, and Podman's service then failed | Tried (U0) |
| 9 | Writes `/etc/openseat/podman-containers.conf` (root's, 0644) with `base_hosts_file = "none"` and the one value of Ubuntu's own file (`default_sysctls`), and a drop-in for the runtime user's `podman.service` with `Environment=CONTAINERS_CONF=/etc/openseat/podman-containers.conf`. Then checks the file's owner and mode, the service's environment, and that nothing sets `CONTAINERS_CONF_OVERRIDE` or an environment file. An API service that already runs without the file is stopped (the socket starts it again; no container stops) | Podman's API reads this file and no other `containers.conf`, so no other file can add limits, annotations, volumes or devices to a container, or switch a protection off. Nothing of the host's `/etc/hosts` is copied into containers | C113. Planned; the research script tries it (CF) but has not been run since |
| 10 | Writes the set-up's version to `/etc/openseat/podman-setup` | The Hub tests the protections again when the set-up changes | Planned |

The steps run in the order 1, 2, 4, 5, 7, 3, 8, 9, 6, 10: the drop-ins must
be in place before the manager starts, and the socket's directory before
the socket.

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
| `/var/lib/openseat-podman/transfer` | `openseat:openseat-runtime` | 2730 |
| `/var/lib/openseat-podman/logs` | `openseat:openseat-runtime` | 0710 |
| `/run/openseat-ctr` and its `i`, `h`, `b` | `openseat:openseat-runtime` | 0710 |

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
sets. Running the set-up again puts the file back as it prints it. Other
files of Podman are still read: `mounts.conf`, `storage.conf` and
`registries.conf`. Do not add to them for `openseat-runtime` either. A
later piece compares each container with what the Hub asked for and
refuses it if something was added.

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
checks that the file in the package is what the script makes.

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
stops Podman's API service, turns lingering off, and removes the two
directory trees, the socket's directory, the `tmpfiles.d` file, the two
drop-ins, the two drop-ins in the runtime user's home that the set-up
wrote, `/etc/openseat/podman-containers.conf` and
`/etc/openseat/podman-setup`. Everything under
`/var/lib/openseat-podman` is removed with it, the spaces' data included.

It leaves the user `openseat-runtime`, its group, its home (with Podman's
storage) and its subordinate ids, and names them: files may still be owned
by them. To remove them as well:

```bash
userdel --remove openseat-runtime
groupdel openseat-runtime   # if it is left
```

Then check `/etc/subuid` and `/etc/subgid`.

The Hub's own directories are not touched. Links the Hub made from its log
directory into `/var/lib/openseat-podman/logs` (planned) are left behind,
pointing nowhere.

In the research runs the undo, done by hand, left every path of the
package as it was before the set-up (ZU1).

## What was not tried

*   This script, as printed, on any host. The research script runs it
    (section Z, twice, and ZU), but has not yet been run since.
*   Step 9 (C113): that a container made through the API takes nothing
    from the runtime user's own `containers.conf`, and whether Podman's
    `info` names the file. The research script's section CF tries both
    but has not been run.
*   A real reboot of a host with the backend.
*   IPv6 address rules; a firewall; a real local network.
*   SELinux; Debian 13 and Podman 5; hosts of the RHEL family.
*   `hidepid` on `/proc`.
