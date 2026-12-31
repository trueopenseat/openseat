# Packaging of True Open Seat Hub

Files for installing the Hub on the first supported platform, Ubuntu 24.04,
x86_64.

## Status

**What a host provides is established on that host, by test.**
`openseat-hub check` has the helper attempt every forbidden action in
probe units (40 attempts). The Hub refuses every deployment that requires
a protection the probe did not see hold there, and says "NOT FIT FOR
UNTRUSTED CODE ON THIS HOST" with the protections named, in `check`, at
start and in `admin status`. Where all six hold, it says no such thing.

**What has been run where** (2026-12-01):

*   **A normally booted Ubuntu 24.04 with systemd 255** (a hosted CI
    machine, `scripts/host-tests.sh --on-host`): the helper's host tests,
    the backend conformance suite, the hostile fixture of acceptance test
    G-3 and the end-to-end deployment. There the limits were seen
    enforced: a unit over its memory limit is killed and the cause is
    read, a unit starts no more processes than its limit, and CPU time is
    held to the quota. R content was built against Posit Package Manager
    in CI. **This run was before the network change below.**
*   **systemd 255 as PID 1 of private PID and mount namespaces inside a
    virtual machine** (no memory, pids or cpu controller; the machine's
    own network namespace): everything again, **with the network
    namespaces of instances and builds** described below: 15 host tests
    in 4 test programs, all passing. Limits cannot be seen there; the
    tests say so and do not count them. Since 2026-12-01 these include
    **every built-in content type deployed through the Hub**: FastAPI,
    Shiny for Python (with its WebSocket), Streamlit, Shiny for R (with
    its WebSocket) and Plumber, each built in a build unit through the
    relay and the build proxy and served from a unit in a network
    namespace of its own. R was Ubuntu's 4.3.3; its packages came from a
    repository on the machine's own loopback address, which the build
    proxy reaches because the test configuration lists `localhost`
    (never a default). In one run 30 of 32 packages were pre-built and
    two compiled (C and C++); in another, Rcpp, httpuv, sass, stringi,
    sodium, curl, cli, rlang, digest, later and jsonlite were all
    compiled in the build unit, configure scripts included. Python was
    3.13 under `/usr/local`, and in one run a Python under `/opt`.

**Not run anywhere yet:**

*   **Shiny for Python, Streamlit, Shiny for R and Plumber on the
    `systemd` backend of a normally booted host**, and an R build in a
    build unit **against Posit Package Manager** (with its redirect to a
    second host). The host tests do both in CI once the host job installs
    R, the libraries R packages are compiled with, and a Python 3.13 that
    a unit can see; see "What was verified" for what it needs.

*   **The network namespaces (pasta, the relay) on a normally booted
    host.** The same host tests run them in CI once the host job installs
    `passt`. Until that job has passed, the statement "all six
    protections on a normal Ubuntu 24.04" rests on the two runs above
    together, not on one run.
*   **The package installed with `apt-get` on a normally booted host.**
    `tests/e2e/install.sh` does that: install, `check` with all six
    protections, start the units, deploy, restart, back up, remove. It was
    rehearsed in the namespaced systemd only (2026-12-01), with the package
    unpacked there and its `postinst`, `prerm` and `postrm` run by hand in
    dpkg's order, and without `resource_limits`. There the three units
    started **with their hardening directives in effect**, the helper
    through its socket: the probe gave the same 34 of 39 as with the plain
    helper, a build and an instance with network access ran, and the
    instance outlived a restart of the Hub. The run on a normal host is
    CI's. The rehearsal found: the socket's directory must come from
    tmpfiles (`root:openseat`; the socket unit makes it `root:root`), and
    `prerm` must stop the `openseat-n-*` and `openseat-p-*` units and
    remove the accounts in `/run/userdb`. Later, also there and with
    `prerm` alone run by hand: `prerm remove` clears `/run/openseat/i`, `b`
    and `p` (the directory an end-to-end test's instance had left, and
    made-up ones with a private directory of another user, a socket and
    links), touches nothing a link points to, and `prerm upgrade` clears
    nothing.
*   **The package's AppArmor profile for `pasta`**
    (`openseat-pasta.apparmor`). On one Ubuntu 26.04 host the package as
    it was before (built on Ubuntu 24.04) was installed with `apt-get`:
    `pasta` was refused its namespaces by the `pasta` profile of Ubuntu
    26.04's `passt`, and with one line added to that profile by hand
    `check` reported all six protections present, and FastAPI, a Python
    script job and Shiny for Python ran (`docs/platforms.md`). The
    package's own profile, which replaces that edit, was then installed
    on that host with Ubuntu's file restored: `check` reported all six
    protections again. It was run on that one host only.
*   Hosts with AppArmor profiles for instances. (Ubuntu 24.04 ships a
    profile for `passt` but none that applies to `/usr/bin/pasta`. The
    CI host job confirms it: AppArmor is enforcing there with the `passt`
    profile loaded and none for `pasta`, so the host tests pass on an
    AppArmor system with `pasta` unconfined by it. A host whose AppArmor
    does confine `pasta` has not been tried.)
*   A host with public IPv6. Instances with `network = "allow"` have
    IPv6 where the host has a default IPv6 route. A host test shows what
    they reach and do not reach over IPv6, on a network made for the
    test (a second namespace as the outside); it passes on Ubuntu 24.04
    x86_64 and aarch64 and with the userlands of Debian 13 and Rocky
    Linux 9. No host with an IPv6 connection to the internet was tried.
*   Other distributions.
*   A reading of the helper and the build proxy by a second person.
*   A 24-hour run. The longest run under load was 30 minutes on each
    backend (`tests/soak/soak.sh`; `docs/performance.md`, "The long run").
*   An upgrade with `apt-get` on a normally booted host.
    `tests/e2e/upgrade.sh` does it: one version installed over another
    with a space serving, then the old version again with the backup
    restored. Rehearsed in the namespaced systemd only (2026-12-01), with
    the maintainer scripts run in dpkg's order for an upgrade: the
    instance's unit and its network unit kept their main process and start
    time, the Hub and the helper were new processes of the new programs,
    and nothing under `/etc/openseat` changed. See `docs/upgrade.md`.

The record of the experiments, with the exact properties and what was
observed, is `docs/research/experiments-systemd.md` in the specification
repository.

## The network of a unit

Every unit has a network namespace of its own. So a TCP port it binds
can be reached from inside that namespace only, and it shares abstract
Unix sockets with nobody.

| Unit | Network |
| --- | --- |
| instance, `network = "deny"` | An empty namespace (`PrivateNetwork=yes`), Unix sockets only. |
| instance, `network = "allow"` | A named namespace, `/run/openseat-netns/i-<instance>`, connected to the outside by `pasta` (package `passt`): outbound only, IPv4 and (where the host has a default IPv6 route) IPv6, no port forwarded in either direction, the gateway not mapped to the host. DNS goes to `169.254.1.1`, which `pasta` forwards to the host's resolver. Link-local addresses and the host's own addresses are denied by address rules on the instance and on `pasta`. |
| build | An empty namespace. Each command runs under `openseat-helper relay`, which listens on `127.0.0.1:3128` inside the namespace and carries every connection to the Unix socket of the build's proxy, `/run/openseat/b/<build>/p`. The proxy's list of allowed hosts is the whole policy. |

For each instance with network access the helper starts a unit
`openseat-n-i-<instance>.service` first. It makes the namespace
(`unshare --net=<path>`), runs `pasta`, and removes the namespace when it
stops (`umount --lazy`, `rm`). The instance's unit is bound to it
(`BindsTo=`): an instance never runs without its namespace, and stops
when `pasta` ends. Stopping an instance stops its network unit. A network
unit whose instance is gone is stopped when the helper starts.

Cost: one `pasta` process per instance with network access, about
**28 MiB** of memory each (measured: 28.7 MB proportional set size idle,
29.0 MB after use), limited to 128 MiB. Added latency, measured on the
virtual machine with 15 HTTPS requests to pypi.org each way: 0.3 ms on
connecting, 0.1 ms on the TLS handshake, about 7 ms on a whole request of
111 kB (median 90 ms through `pasta`, 83 ms from the host). Starting
the network unit took 59 to 86 ms (5 starts), which is added to the
start of such an instance.

`pasta` must be root to enter the namespace (`--runas 0:0`). It keeps
`CAP_SYS_ADMIN`, moves itself into an empty mount namespace and installs
its own system-call filter; the unit bounds its capabilities to
`CAP_SYS_ADMIN` and `CAP_NET_ADMIN`, forbids new privileges, limits
devices to `/dev/net/tun` and restricts system calls and address
families. Properties that give the unit a mount namespace
(`ProtectSystem`, `PrivateTmp`, ...) cannot be used: `pasta` then cannot
enter the network namespace. `pasta` reads frames an instance sends; a
fault in it would be a fault in a root process with those two
capabilities.

Without `pasta` the helper refuses to start an instance with
`network = "allow"`, names the package, and the probe reports
`network_policy` and `peer_isolation` as not established.

## What was verified, and how to repeat it

Kept as tests (`scripts/host-tests.sh`; 15 host tests in 4 test programs):

| What | Result |
| --- | --- |
| Every unit property and D-Bus call of the helper | Accepted by systemd. `SocketBindDeny` has no effect on Ubuntu 24.04 and is no longer set; two properties that were tried were changed (see the experiments). |
| An instance's environment (experiment E1) | Arrives from the Hub's file on standard input. No unit property, unit file or status output holds a value. |
| The filesystem view (E2) | Only the listed paths; no bus socket, no data directory, no `/etc/passwd`, only the unit's own processes. `/tmp` and `/dev/shm` are private and size-limited. |
| The socket (E3) | The Hub connects; another user and another unit cannot. Needs umask 007 in the unit, which the helper sets. |
| `network = "deny"` (E4) | Nothing can be connected to or bound. |
| `network = "allow"` | A public HTTPS host is reached. A listener on the host's loopback address, listeners on the host's other addresses, the link-local range and abstract Unix sockets of the host and of another instance are not. The instance listens on a TCP port and on an abstract socket; connections to both from the host and from another instance are refused. |
| Builds | A real build with uv through the relay and the proxy. A listener on the host's loopback address, an outside address and the host's abstract sockets are not reached; a host that is not allowed is refused by the proxy; the port a build binds is refused from the host. |
| An instance ends with its network | `pasta` is killed: the instance stops. A network unit left without its instance is swept; a running one is left alone. |
| Limits (E5) | On the normally booted host: memory kill with the cause read, process limit, CPU quota. Where the controllers are missing the tests say "not verified here". |
| Space directories, unit users, hand-over, removal (E6) | Work, against planted links, set-user-id attempts and odd modes. A unit user needs an account: see below. |
| FastAPI with numpy and pandas, Shiny for Python (E7) | Serve under the system-call filter. |
| Hostile requests over the real socket (E12) | All refused and logged. |
| The probe (`probe` operation) | 40 attempts in probe units. In the namespaced systemd 35 are refused; the 5 that are not are the limits. |
| A unit whose start is still queued | systemd calls it `inactive`, as it calls a unit that has ended, and reports a job for it. Seen in 20 of 20 rounds when the question follows the start at once. The helper reads the job and counts the unit as starting. This was the cause of probes that misjudged on a busy machine: 1 of 22 probes with all cores busy, in the namespaced systemd. |
| The Hub socket (stage 2b, milestone 3) | Each unit's directory is the Hub's user's with the space's group, mode 0750. A unit of another space cannot reach it, by its path or through `/proc/<pid>/root`; the Hub refuses a connection from its own user. After a restart of the Hub the instance's socket answers again. A run reaches its socket; its directory is gone when it ends, and an instance's when the space is deleted. |
| Stopping an instance | Nothing is left in `/run/openseat/i`, also when the instance left a private directory of its own user beside its socket. The socket it listened on is removed without a `suspicious` line in the helper's log; a pipe, a set-id file or a second socket there still gets one. |
| The Hub end to end, FastAPI | The fixture is deployed through the Hub and served from a unit with a network namespace of its own; the Hub is killed and finds the instance again. With every protection present the default `isolation.require` deploys. |
| The Hub end to end, Shiny for Python | The page and a value computed over a WebSocket through the proxy, before and after the Hub is killed, from the same unit. |
| The Hub end to end, Streamlit | The page and the health endpoint, through `run-streamlit.py`, which binds the instance's Unix socket inside the unit's filesystem view, system-call filter and umask 007. Needs Python 3.13 or newer. |
| The Hub end to end, Shiny for R and Plumber | renv restores in a build unit: R's downloads go through the relay and the build proxy, the host's R libraries are hidden, and packages are compiled there. The instance starts with `--vanilla` under the sandbox; httpuv makes the socket with the unit's mask and the Hub connects through the access list. Without R these two tests fail, or are skipped by name with `OPENSEAT_SKIP_R_TESTS=1`. |

To repeat, as root, with cargo, uv, `passt`, and a Python 3.13 or newer
under `/usr` or `/opt` (the Streamlit fixture needs 3.13; the script takes
`python3.13` from the `PATH`, or the interpreter `OPENSEAT_TEST_PYTHON`
names):

```bash
scripts/host-tests.sh              # boots systemd in namespaces if needed
scripts/host-tests.sh --on-host    # on a normally booted TEST host
scripts/host-tests.sh e2e plumber  # one test program, one test
```

The two R tests also need R with the compilers (`apt-get install
r-base-core r-base-dev`), the libraries the fixtures' packages are
compiled with where the repository has no pre-built ones (`libuv1-dev
zlib1g-dev libsodium-dev libicu-dev libcurl4-openssl-dev`), and a
repository that holds the versions in the fixtures' `renv.lock` files:
Posit Public Package Manager unless `OPENSEAT_TEST_R_REPOSITORY` names
another (`OPENSEAT_TEST_RENV_VERSION` for the renv version it holds). The
script lists the R it finds on the `PATH` and the repository's host in the
test configuration.

On a normally booted host the same tests then **require** the limits to
hold, and the end-to-end test deploys with the default
`isolation.require`: the "not verified here" paths are taken only when
the kernel's own list (`/sys/fs/cgroup/.../cgroup.controllers`) lacks
the controller. Stop the packaged `openseat-helper.socket` and
`openseat-hub.service` first; the script uses the real `/run/openseat`
and refuses to run beside them.

Checked on the files here without starting anything:

| What | Result |
| --- | --- |
| `systemd-analyze verify` on the three unit files | No complaint except that the two binaries are not installed. (Run before `/run/userdb`, `/run/openseat-netns` and the loopback rule were added to the helper's unit.) |
| `systemd-sysusers --dry-run openseat.sysusers` | Would create user and group `openseat`. |
| `systemd-tmpfiles --create --root=<scratch>` on `openseat.tmpfiles` | The file parsed, before the `/run/userdb`, `/run/openseat/b` and `/run/openseat-netns` lines were added. |
| `sh -n` on `deb/postinst`, `deb/prerm` and `deb/postrm` | They parse (`postrm` and the AppArmor lines of `postinst` checked on 2026-12-04). |
| `tests/packaging.rs` of the helper crate | The files agree with the code: socket path, users, modes, the writable paths of the helper, the dependencies on `libnss-systemd` and `passt`, and the AppArmor profile the network units ask for and its installation. |

## What the helper needs from the host

*   **`libnss-systemd`**, with `systemd` in the `passwd` and `group` lines
    of `/etc/nsswitch.conf` (the default on Ubuntu 24.04 server). systemd
    does not start a unit as a user id without an account. The helper
    writes a record for each unit user to `/run/userdb`; this module makes
    them visible. Without it every instance fails at start with status
    217, and the helper's error says so. The package depends on it.
*   **`passt`**, for `/usr/bin/pasta`: the network of every instance
    with `network = "allow"` (see "The network of a unit"). The host
    needs a default IPv4 route and `/dev/net/tun`. The package depends on
    it. `unshare`, `umount`, `touch` and `rm` under `/usr/bin`
    (`util-linux`, `coreutils`) make and remove the namespaces.
*   **Volumes** (`isolation.volume_gids`). `openseat-helper.service` got no
    right for them. It may not give a directory mode 2770 or set a quota,
    so it starts `openseat-helper volume-step` for that, in a unit of its
    own, `openseat-v-<volume>.service`: root with `CAP_CHOWN`,
    `CAP_FOWNER`, `CAP_FSETID`, `CAP_DAC_OVERRIDE` and `CAP_SYS_ADMIN`,
    no network, and only `storage.volumes_dir` to write to. It ends at
    once. A `storage.volumes_dir` outside `/var/lib/openseat` must exist
    and needs drop-ins: `ReadWritePaths=<it>` and
    `RequiresMountsFor=<it>` for `openseat-helper.service`, and
    `ReadWritePaths=-<it>` and `ConditionDirectoryNotEmpty=|<it>/systemd`
    for `openseat-helper-accounts.service`. `docs/galaxies.md`, "Setting
    up a host for `systemd`", has them written out.
*   A volume's quota that the filesystem enforces (`storage.project_ids`)
    needs XFS or ext4 (with the feature `project`) mounted with
    `prjquota`, `chattr` (`e2fsprogs`), and `setquota` and `repquota` under
    `/usr/sbin` from the package `quota`, which the package recommends.
    `lsattr` (`e2fsprogs`) is needed for every volume on XFS or ext4, so
    the package depends on it. A quota also limits the files: one for each
    16 KiB, at least 1024. Past the quota a write fails with `EDQUOT` on
    ext4 and with `ENOSPC` on XFS.
*   POSIX access-control lists on the filesystem of `/run` (tmpfs has
    them): the helper sets one on each instance's runtime directory.
*   cgroup v2 with the memory, pids and cpu controllers, for limits.
*   The operator's certificate settings, where TLS is inspected: set
    `SSL_CERT_FILE` (and `UV_NATIVE_TLS` or `UV_SYSTEM_CERTS`) on
    `openseat-helper.service`; builds get these three and nothing else of
    the helper's environment.

## The helper's unit file and the moving deadline

`openseat-helper.service` is unchanged by the moving deadline of runs
(`set_deadline`, see `docs/cluster.md`). Its capabilities are the four
of before: `CAP_CHOWN`, `CAP_FOWNER`, `CAP_DAC_OVERRIDE` and
`CAP_DAC_READ_SEARCH`. The reason is that the helper does not do the
work of the deadline itself. It asks systemd, which it already talks to
for every unit, for a transient timer bound to the run's unit; systemd
starts the timer's program, `openseat-helper deadline <unit> <result>`,
in a unit of its own as root, makes the mark beside the result and stops
the unit. The path of that program is the helper's own, which must stay
under `/usr` as for every unit. The timer's program runs in a transient
unit that systemd makes, as root and without the settings of
`openseat-helper.service`: the capability bound and the file system
settings of the helper's own unit do not bound it. What it does is small
and fixed: it makes one file by exclusive create beside the run's result
and stops one unit. It takes the unit and the directory from its
arguments, which only the helper writes. When the helper cannot arm the
timer it answers with an error, the Hub records no deadline for the run,
and a run without one is not started again by itself.

## Known limits

*   Instances with `network = "allow"` can reach every
    public address and every private address that is not the host's own
    or link-local: other machines of the site's network are reachable, as
    they were before. Restricting that is the site's firewall's business.
*   The host's addresses are read when the helper starts. An address the
    host gains later is not denied to instances until the helper is
    restarted.
*   systemd mounts a unit's paths by name, and the Hub's user owns the
    directories above them. A directory swapped for a link after the
    helper's check is caught inside the unit: its first program, the
    helper's own, compares what was mounted with what the helper checked
    and runs nothing where they differ. What is left: when the helper is
    restarted while a build runs, the build's directories are no longer
    held open, and its later commands are checked by device and inode
    number alone.
*   No size limit on a space's data directory or on logs. Temporary
    directories are limited (a sixth of the memory limit each, memory-backed).
*   The helper reads accounts from `/etc/passwd` and `/etc/group` only
    when it checks that `isolation.uid_range` is unused. An account that
    exists only in a network directory (LDAP, SSSD) is not seen.

## Files

| File | Installed as | Notes |
| --- | --- | --- |
| `openseat-hub.service` | `/usr/lib/systemd/system/` | User `openseat`; the only capability is `CAP_NET_BIND_SERVICE`, for port 443. |
| `openseat-helper.socket` | `/usr/lib/systemd/system/` | `/run/openseat-helper/helper.sock`, owner `openseat`, mode 0600. |
| `openseat-helper.service` | `/usr/lib/systemd/system/` | Root; no network but TCP on the loopback address, for the probe. The binary is `/usr/lib/openseat/openseat-helper`, root's, mode 0711, and must stay under `/usr`; everybody may run it and only root may read it, which keeps a space's programs out of a unit that is starting, and the helper starts no unit with a volume of a hard quota while others may read it: it is also the first program of every instance unit and of every probe unit, and the relay of every build unit. May write the data directory, `/run/openseat`, `/run/userdb` and `/run/openseat-netns`. |
| `openseat-helper-accounts.service` | `/usr/lib/systemd/system/` | Root; a oneshot without the default dependencies, wanted by and ordered before `sysinit.target`, after the local file systems and `systemd-tmpfiles-setup.service`. Runs `openseat-helper restore-accounts`, which writes the account of every id the data holds, and the group of every volume, into `/run/userdb` and exits, so that systemd does not give one of those ids to a service with `DynamicUser=` after a reboot (C121). `RemainAfterExit=yes`, `TimeoutStartSec=90`; requires no mount, so a data directory on a network mount makes no ordering cycle; skipped while `spaces`, `builds`, `envs`, `moving` and `volumes/systemd` of `/var/lib/openseat`, which hold the stored ids, are all empty (`ConditionDirectoryNotEmpty=|…`; another data directory needs a drop-in, see `docs/platforms.md`); holds the lock file on the accounts `/run/userdb/.openseat-helper.lock` while it writes them, waiting for it at most 10 seconds (C124(9), C128(10), (11), C130(4), (5)). No network. Enabled by `postinst`, disabled by `prerm`. Not yet started in a real boot. |
| `openseat.sysusers` | `/usr/lib/sysusers.d/openseat.conf` | The user `openseat`. |
| `openseat.tmpfiles` | `/usr/lib/tmpfiles.d/openseat.conf` | Directories and modes of stage 1, section 1, `/var/lib/openseat/volumes` (`openseat:openseat`, 0700), and `/run/openseat-helper` (`root:openseat`, 0750), `/run/userdb`, `/run/openseat/b`, `/run/openseat-netns`, `/etc/openseat/content-types` (`root:root`, 0755) for the operator's content types, and `/run/openseat-pam/u` (`root:root`, 0700) for openseat-pam's per-account locks, without which its unit does not start. |
| `seccomp.json` | `/usr/lib/openseat/seccomp.json` | Root's, 0644. The system-call filter of every container of the `podman` kind (C101): Podman 4.9's default filter, with user namespaces refused. Made by `scripts/seccomp.sh` from a pinned Ubuntu package; CI checks the file is what the script makes; its SHA-256 is pinned in `scripts/verify-release.sh`, which with `seccomp.sh --check` also checks what the filter means (default `SCMP_ACT_ERRNO`; `unshare` `EPERM`, `clone3` `ENOSYS`, `clone` only without `CLONE_NEWUSER`). Rules for x86_64 and aarch64 only. Changes no existing path. |
| `openseat-pasta.apparmor` | `/etc/apparmor.d/openseat-pasta` | The AppArmor profile `openseat-pasta`, which the network units ask systemd to run `pasta` under (`AppArmorProfile=`, ignored where AppArmor or the profile is absent): the rules of the `pasta` profile of Ubuntu 26.04's `passt` and read access to `/run/openseat*-netns/`. A configuration file of the package (`deb/conffiles`). Not yet parsed or loaded on any host with AppArmor. |
| `openseat-pam.socket` | `/usr/lib/systemd/system/` | `/run/openseat-pam/pam.sock`, owner `openseat`, mode 0600; `Accept=yes`, at most 16 connections. Not enabled by the package: the operator enables it when the Hub's configuration asks for host accounts. |
| `openseat-pam@.service` | `/usr/lib/systemd/system/` | Root, one instance per connection, at most 25 seconds, 16 tasks and 256 MiB without swap. The only capabilities are `CAP_DAC_READ_SEARCH` and `CAP_AUDIT_WRITE`; no network. `/run` is an empty, read-only file system with only the journal's sockets, `/run/systemd/userdb` and the directory of per-account locks `/run/openseat-pam/u` (the one writable path) bound in, so the program cannot reach the host's other Unix sockets (systemd's private socket, D-Bus, the helper's, a container engine's). The Hub's keys and data and `/root` are hidden, and `/proc` shows processes only. Still open: as root with `CAP_DAC_READ_SEARCH` it can read any file it can see, whatever its mode; the capability stays because `/etc/shadow` is mode 0000 on Rocky (a host test makes it 0000 to prove that it is needed). The binary is `/usr/lib/openseat/openseat-pam`. "Restricted", not yet "hardened": the host tests run it under these units in CI; it has not run on a host in service. |
| none: the program `openseat-mix` | `/usr/lib/openseat/openseat-mix` | Root's, 0755; no unit of its own. The Hub runs it in the build unit of an Elixir environment, as the build's user: `fetch` downloads the archives and commits that `mix.lock` names through the build's proxy, checks and unpacks them; `finish` writes the script that starts the release. It runs `git` for Git dependencies, which the operator installs. Until the type `elixir` is built, nothing runs it. |
| `openseat-pam-include.conf` | `/usr/share/openseat/` | A drop-in, commented out, for an operator who changes `/etc/pam.d/openseat` to modules that need more (`pam_faillock`, `pam_sss`). |
| `pam.d/openseat` | `/etc/pam.d/openseat` | `pam_unix` alone, for `auth` and `account`. A configuration file of the package (`deb/conffiles`). |
| `pam.toml.example` | `/usr/share/openseat/` | Copied to `/etc/openseat/pam.toml` (`root:root`, 0644) at first installation. Every key is commented out; the values shown are the defaults. Members of `sudo`, `wheel`, `adm`, `admin` and `root` are refused unless `allow_admin_accounts = true`. |
| `hub.toml.example` | `/usr/share/openseat/` | Copied to `/etc/openseat/hub.toml` (`root:openseat`, 0640) at first installation. Not under `/usr/share/doc`, which an installation may leave out (container images do). |
| `deb/control`, `deb/conffiles`, `deb/postinst`, `deb/prerm`, `deb/postrm` | package metadata | `postinst` loads the AppArmor profile where AppArmor is enabled, enables both units and starts the socket, not the Hub. `prerm` stops the Hub, the helper and every unit they started. `postrm` unloads the profile on removal, reloads systemd, and removes `/run/openseat-helper` and `/run/openseat-pam` (with the lock files of `openseat-pam` and the sockets, if still there; a directory that holds anything else is left and named). When it is replaced by a version without `openseat-pam` (on the way back to a package from before stage 3c), its `postrm upgrade` stops `openseat-pam.socket` and removes `/run/openseat-pam` the same way, since that version would never remove it. Data, keys, configuration and the user are kept, on purge too. |

The `kubernetes` kind has its own files in `packaging/kubernetes/`, none
installed by the Debian package: the Helm chart `openseat-hub`, the AppArmor
profile `openseat-content-1.apparmor` (the chart carries a copy, which a
test keeps equal) and `load-apparmor-profile.sh`, which loads it on a node
and labels the node; and the two images of a cluster, `agent/Containerfile`
(the agent and the launcher of a content pod) and `hub/Containerfile` (the
Hub), which `build-images.sh` builds. They are described in
[kubernetes.md](../docs/kubernetes.md); the chart's test for a real cluster
is `tests/cluster/kubernetes/chart-tests.sh`.

The `podman` kind changes neither `openseat.tmpfiles` nor
`openseat.sysusers`: the package makes no user, group or directory for it
(C88). Its user, group, directories and drop-ins are made by the set-up
script that `openseat-hub containers setup --print` prints, which root
runs only on a host that wants that backend ([podman.md](../docs/podman.md)).
`scripts/host-tests.sh` checks that every path of `openseat.tmpfiles` keeps
the owner and mode it had.

`hub.toml.example` is a copy. The source of truth is
`crates/openseat-types/hub.example.toml`, which that crate's tests parse. A
test of the helper crate (`tests/packaging.rs`) fails when the two differ;
copy the file again when it does.
