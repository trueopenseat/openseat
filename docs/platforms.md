# Platforms

What was run where, and what that shows. Nothing here is a promise about a
platform that is not in the table.

**The helper needs systemd 252 or later.** It reads the version of the
running systemd when it starts and refuses to start on an older one, with
that reason. systemd 252 is the one of RHEL 9; the units were never run on
an older one.

## What was run

| Platform | How | What ran | Result |
|---|---|---|---|
| Ubuntu 24.04, x86_64, systemd 255 | Normally booted, hosted CI runner (`ci.yml`) | Everything: the host tests with Python and R types, resource limits, the package installed with apt | Passes. The only platform with an installation and with resource limits seen enforced. |
| Ubuntu 24.04, aarch64, systemd 255 | Normally booted, hosted CI runner (`platforms.yml`) | The host tests with the Python types, resource limits | Passes. No R (no pre-built R packages for aarch64); no package installed. |
| Debian 13 userland, x86_64, systemd 257 | Privileged container on another distribution's kernel; systemd booted in private namespaces | The host tests with the Python types | See below. |
| Rocky Linux 9 userland (for RHEL 9), x86_64, systemd 252 | The same | The same | See below. |
| Ubuntu 26.04 LTS, x86_64, kernel 7.0, systemd 259 | Normally booted virtual private server, one host; the package built on Ubuntu 24.04 installed with apt | `openseat-hub check`; FastAPI, a Python script job and Shiny for Python deployed behind Caddy | Ready after one line was added by hand to the AppArmor profile of `pasta`. See below. |

The host tests are the four programs of `scripts/host-tests.sh`: the
helper against a real systemd (10 tests), the conformance suite of the
`systemd` backend (2), the hostile application of acceptance test G-3 (2),
and deployments of FastAPI, Shiny for Python and Streamlit through the Hub
(8, of which the three R tests are skipped by name without R).

The neutral suite (stage 4, C46) is the end-to-end tests of the Hub that
name no mechanism: `e2e_fastapi`, `e2e_sessions`, `e2e_per_user`,
`e2e_jobs`, `e2e_hub_socket`, `e2e_unstable_parts`, `e2e_variants`,
`e2e_scheduler`, `e2e_rebuild` and `e2e_volumes`. They take their backend
from `OPENSEAT_TEST_BACKEND`:
unset, `process`; `systemd` on a host that `scripts/host-tests.sh` set
up; `podman` on a host with the `podman` kind's set-up (below); any
other value fails them and names the variable. Locally and in
the `check` job of `ci.yml` they run on `process`, as before.
`scripts/host-tests.sh` runs them on `systemd` as the Hub's user, one
test at a time: after the host tests by default, or alone with the name
`neutral`. So the `host` job of `ci.yml` and the `aarch64` and `userland`
jobs of `platforms.yml` run them there. The tests of a run share the
helper's data directory: each empties it first, since each makes its own
first administrator, and deletes its spaces at its end. A part that names
a mechanism of the `process` backend (its files, `/proc`, a run that reads
a file of the test's, the test speaking on a Hub socket as the space's
user) prints `SKIPPED (names a mechanism)` and what it is; nothing else is
skipped without saying so. The R and Quarto parts run where the job has
the tool, as in the other tests. What the neutral suite showed on each
platform is not in the table above until a run shows it.

**The neutral suite on `podman`** (piece 4.3-L). The `podman` job of
`platforms.yml`, on Ubuntu 24.04 on x86_64 and on aarch64, runs it with
`OPENSEAT_TEST_BACKEND=podman` through `scripts/podman-tests.sh` (the
section `NEUTRAL` of `tests/research/podman-43f.sh`), after the kind's
set-up and the test image. The tests run as the Hub's user, one at a
time, each under a time limit, on a configuration the script writes: the
`podman` backend `pod` and an image of its own, in a data directory of their
own. Each test empties that directory first but keeps what the kind
keeps of the host there (the entries whose names begin with `podman-`),
since the environments and containers it names outlive a Hub. The job
prints one line per test, and for a failed test its panics, the end of
its output and of its Hub's log, and the runtime's containers and events
of its time. What runs on `podman`, and what is left out by which
decision:

| File | On `podman` |
| --- | --- |
| `e2e_fastapi` | Runs. The parts that name the testing backend are skipped by name (C46). |
| `e2e_sessions` | Runs, but for the look into the environments' directories, which the kind keeps in its own trees (C89). |
| `e2e_per_user`, `e2e_hub_socket`, `e2e_variants`, `e2e_scheduler`, `e2e_rebuild` | Run. The parts that speak on a Hub socket as the space's user are skipped by name (C46). |
| `e2e_volumes` | Runs whole. So far only its two tests with jobs have run on a real Podman ([podman.md](./podman.md#what-was-not-tried)). |
| `e2e_unstable_parts` | Runs. For the build step of a content type it checks that the kind refuses the deployment when it is planned, with `plan.tool_unavailable` (C138(10)). |
| `e2e_jobs` | Runs. Left out whole: the R script (C108), the Quarto and R Markdown documents, all of which need Quarto or Pandoc, which the neutral image does not hold (C145(3)), and the tests whose runs wait for files of the test's directory (C46). The tests of published outputs, their limits and hostile output run: their output is written by a script of the bundle, with the test content type `output-script` (`tests/fixtures/output-type`). |

A test or part left out prints `LEFT OUT on podman (<decision>): <what>`
or `SKIPPED (names a mechanism): <what>` (C46); the job prints each such
line again and compares them with the fixed list in the script
(`neutral_left_out`), which also says which tests are left out whole. A
line that is not in the list, or a line of the list that the run did not
print, fails the job; a test left out whole is reported `LEFT-OUT`, not
passed, and the job counts tests run and tests left out apart (C145(3)).
The tests empty only a data directory that holds `.openseat-test-data`, a
file of root's that the script writes into the data directories it
makes. The Hub's user must reach the checkout: the job opens the hosted
runner's home, which is discarded with the runner; on another host the
checkout belongs in a directory every user can pass, such as one root
made outside any home. The script itself changes no access, and stops
saying which directory is closed (C145(4)). The neutral image
(`tests/images/podman-neutral.Containerfile`) is Python 3.13 on glibc
with a C and C++ compiler and the C library's headers, so that a
fixture's package without a wheel for the architecture is built from
source (the Shiny fixture's `libsass` has no wheel on Alpine, nor on
glibc for aarch64); the compiler comes from Debian's archive when the
image is built and is not pinned. The other
sections keep the Alpine test image, which also has bash for the
scripts. The same job runs CUJ-C3 through a running Hub (the test
`e2e_images`, section `CUJ`): the images are built in the job from the
test image, and the operator's Podman commands are the script's. The
job is not allowed to fail on either architecture (C145(6), C148(5)):
a failure fails the workflow run. The workflow runs after a push to
`main` and when it is asked for, so it shows a fault once the change is
merged, not before. The job passed its hosted run with the neutral
suite, the images journey and the moves.
The `check` job's step that shows that an unknown test backend fails the
suite uses the name `nonesuch`.

The `process` backend is the testing backend: content runs as the Hub's
own user with no sandbox, and there is no bubblewrap. A Hub with it
refuses to start as root or with a capability, and on a host where the
helper or `openseat-pam` is set up
([configuration.md](./configuration.md#what-a-hub-with-the-testing-backend-refuses)).
So every Hub that `scripts/host-tests.sh` starts, on a host where the
helper runs, is on the `systemd` backend: `e2e_systemd`, `e2e_pam` and the
neutral suite. The Hub's tests elsewhere run as an unprivileged user: in
the `check` job of `ci.yml` every crate's tests but those of
`openseat-helper` run as the runner's own user, and the helper's as root. Running the Hub's tests as root, or on a machine where
`/run/openseat-helper` or `/run/openseat-pam` exists (the host tests of
`scripts/host-tests.sh` use `/run/openseat-ns-t-helper`, and do not count),
fails every test
that starts a Hub on the testing backend, with the refusal as its
message.

### Debian 13 and Rocky Linux 9

Two kinds of runs exist, and they are not the same evidence.

*   **In CI** (`platforms.yml`, containers `debian:13` and `rockylinux:9` on
    the Ubuntu 24.04 runner's kernel). Its first complete run was before
    the changes below: on Rocky Linux 9 no unit started, and on Debian 13
    one test of 22 failed. **The workflow has not run since the changes.**
    Until it has, CI does not show that these two pass.
*   **On a development machine** (the same two images, in privileged
    Docker containers on a Linux 6.18 kernel, set up as the workflow does),
    after the changes: all four programs pass on both, 22 tests each.
    Versions there: Rocky Linux 9.9 with systemd 252-79, passt
    0^20260728 and util-linux 2.37.4; Debian 13 with systemd 257.13, passt
    0.0~git20250503 and util-linux 2.41.5; Python 3.13 installed by uv
    under `/opt`.

What these container runs show:

*   systemd 252 and 257 accept every property of the helper's units, and
    the helper's D-Bus calls work there.
*   The probe, which attempts every forbidden action, finds the same
    protections as on Ubuntu 24.04, except resource limits (next list):
    identity, filesystem view, network policy, isolation from peers.
*   `pasta`, `unshare` and `umount` of both distributions take the options
    the helper uses, and an instance with `network = "allow"` reaches the
    outside through its own namespace.
*   The three Python content types deploy and serve through the Hub.

What they do not show:

*   **Not an installation.** The helper and the Hub ran from the build
    directory. There is no package for Debian or RHEL, and the Debian
    package of this repository was installed on Ubuntu 24.04 only.
*   **Not those distributions' kernels.** The kernel was the host's
    (Ubuntu's in CI). A RHEL 9 kernel (5.14 with backports) was never
    used.
    Published outputs and the look for the host's C library need Linux 5.8
    or later, which says on which mount a file lies (`STATX_MNT_ID`). On an
    older kernel the hand-over of an output fails and says so.
*   **No resource limits.** The containers have no memory, pids or cpu
    controller for units. The probe reports `resource_limits` as missing
    there, which is true of the container and says nothing about a real
    host. Limits were seen enforced on normally booted Ubuntu 24.04 only.
*   **No SELinux.** A container enforces no SELinux policy. RHEL 9 runs
    SELinux in enforcing mode by default; whether the helper, its units,
    `pasta` and the namespace files work under the targeted policy is not
    known.
*   **No R.** The R content types were not run on either.
*   systemd booted in private namespaces is not a normally booted system:
    no login sessions, no udev, and only the services the tests start.

### Ubuntu 26.04

One host, once: a normally booted virtual private server with Ubuntu 26.04
LTS, x86_64, kernel 7.0, systemd 259 and Python 3.14 as its only Python.
The package was `openseat-hub_0.1.0_amd64.deb` built on Ubuntu 24.04, from
before the AppArmor profile of the package (below), installed with
`apt-get`.

*   The first `openseat-hub check` reported 13 attempts refused and 27 not
    attempted. Every probe unit with a network ended because its network
    unit `openseat-n-p-*.service` failed: `pasta: Couldn't open network
    namespace /run/openseat-netns/p-...: Permission denied`, with
    `apparmor="DENIED" operation="open" class="file" profile="pasta"
    ... comm="pasta.avx2" requested_mask="r"` in the kernel log, for the
    namespace and then for the directory `/run/openseat-netns/`. The
    check said only "the probe unit ended, or ran out of time, before it
    made this attempt", 27 times.
*   Ubuntu 26.04's `passt` ships `/etc/apparmor.d/usr.bin.pasta`
    (`profile pasta /usr/bin/pasta{,.avx2} flags=(attach_disconnected)`,
    `abi <abi/4.0>`, `include <abstractions/pasta>`, `/tmp/** rw`, `owner
    @{HOME}/** w`), with no `include if exists <local/usr.bin.pasta>`, so
    there is no local file to add a rule to. Ubuntu 24.04's `passt` has a
    profile for `passt` only.
*   With the line `/run/openseat-netns/{,*} r,` added inside that profile
    and the profile loaded again (`apparmor_parser -r
    /etc/apparmor.d/usr.bin.pasta`), `check` reported 40 attempts, 40
    refused, all six protections present, and `result: ready`.
*   Then a FastAPI application, a Python script job and a Shiny for Python
    application were deployed and worked, behind Caddy with on-demand
    certificates; the Shiny application's WebSocket went through Caddy.
    The configuration is in
    [install.md](./install.md#a-reverse-proxy-in-front-caddy).

Not run there: R content, Quarto, a check of what instances reach over
IPv6, a 24-hour run, the host tests, `tests/e2e/install.sh`, and the
package as it is now, with its own AppArmor profile (see below).

### The image to try the Hub

The image of `packaging/container/` runs the Hub with the `process`
backend: **TESTING ONLY, content is not isolated**. It is built for x86_64
only, as the release binaries are.

| Where | How | What ran | Result |
|---|---|---|---|
| Docker 29.9, x86_64, cgroup v1, its daemon in a container on another distribution's kernel | `scripts/test-image.sh` (2026-12-05) | Read-only root, no capability, `no-new-privileges`, a memory-backed `/tmp`, a named volume; `check`, the start log, the FastAPI fixture deployed with the client from outside and read, its instance stopped, `/proc` read, `docker stop` | Passes. The network inspected TLS: the site's certificate authority was mounted and `SSL_CERT_FILE` set. |
| Ubuntu 24.04, x86_64, hosted CI runner | The job `image` of `ci.yml` | The same, with the runner's Docker | Not run yet. |

Not tried: aarch64, Podman, Kubernetes, a host directory as the volume.

## The C library of a finished program

A program that the Hub builds from source fits the server it is built on. One
that its publisher built elsewhere, and uploads, must fit the server's C
library. It needs the glibc of the machine it was built on, or an older one: the
Hub reads which, and refuses a program that needs a newer one than the server
has ([`binary.glibc_too_new`](./troubleshooting.md#binaryglibc_too_new)).

| Server | glibc |
| --- | --- |
| Rocky Linux 9, RHEL 9 | 2.34 |
| Ubuntu 24.04 | 2.39 |
| Debian 13 | 2.41 |

For another server, `openseat-hub check` prints it in the line `C library`, once
a Rust toolchain is listed.

A static program needs no C library of the server, so one file runs on all of
them, on the architecture it was built for:

```bash
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
```

A program for musl that is not static is refused
([`binary.libc_unsupported`](./troubleshooting.md#binarylibc_unsupported)). A
crate that compiles C code needs a C compiler for musl, such as `musl-gcc` of
the package `musl-tools`.

## Differences found, and what the helper does

*   **systemd 252 and 253 do not know `MemoryPressureWatch`**, and systemd
    refuses a whole unit for one unknown property (Rocky Linux 9: no unit
    started). The helper now builds each unit for the running version
    from a table of every property it sets and the first systemd that
    knows it (`PROPERTIES` in `crates/openseat-helper/src/unit.rs`). This
    is the only property newer than 252. It switches off something that
    exists from 254 on (systemd binds a unit's memory-pressure file into
    the control-group tree, which the helper hides whole), so nothing is
    lost without it. A property that carries a protection would not be
    left out without a word: the helper names it at its start, and the
    probe decides. For this reason the probe now also attempts to see the
    control-group tree (`control-group-tree`), on every version.
*   **systemd 252 forgets the last step of a unit at a reload.** It writes a
    transient unit's `ExecStopPostEx` into the unit's file under that name,
    which is no key of a unit file, and so does not find it there after
    `systemctl daemon-reload`. For a run that is the step that writes its
    result: the run was told as lost. To systemd before 255 the helper gives
    `ExecStopPost` with `PermissionsStartOnly` for a run: root, but inside
    the unit's sandbox. Seen and tested on Rocky Linux 9.9 (252-79); 253 and
    254 were not tried. A network unit still loses the step that removes its
    namespace; the helper removes it when the instance is stopped, or when it
    starts.
*   **The certificate authorities lie elsewhere on RHEL.** `/etc/ssl` holds
    only links there, to `/etc/pki/tls/certs` and from there to
    `/etc/pki/ca-trust/extracted`. A unit saw `/etc/ssl` and not
    `/etc/pki`, so it could check no server's certificate against the host's
    list: a Rust build could fetch no crate (Rocky Linux 9: "unable to get
    local issuer certificate"). A unit now sees `/etc/pki/ca-trust/extracted`,
    `/etc/pki/tls/certs` and `/etc/pki/tls/cert.pem`, and for SUSE
    `/var/lib/ca-certificates` (`CERTIFICATE_PATHS` in
    `crates/openseat-helper/src/unit.rs`). The rest of `/etc/pki` stays
    absent, since private keys lie there. Seen and tested on Rocky Linux 9;
    SUSE's layout was not run.
*   **On systemd 257 a network namespace could stay behind** (Debian 13:
    the one failing test). A network unit removes its namespace in
    commands that run after it stopped. For `systemctl kill
    --signal=KILL`, systemd 257 kills the unit's whole control group at
    once (its log: "Killed unit cgroup with SIGKILL"), which fits the
    kernel's `cgroup.kill`. After a `cgroup.kill` the kernel kills every process that is
    started directly into that group, and that is how systemd 257 starts
    a unit's commands (its debug log says so). So the removing commands
    died before they ran. Seen with systemd 257 on Linux 6.18, and the
    kernel's part shown without systemd by a small program on the same
    kernel. With systemd 252 and 255 the same kill left the commands
    running; why was not looked into further. The other ways a unit ends
    that were tried on 257 (stopped, its program killed directly, killed
    after ignoring the stop) ran the commands.
    The helper no longer relies on those commands alone: when a
    network unit is gone and its namespace is not, a new unit removes it,
    and a starting helper removes every namespace in its directory that no
    unit stands for. Nothing was open meanwhile: what stayed was an empty
    namespace and a file in a directory of root.
*   **The account lookup.** Units run as numeric users that systemd looks
    up through the name service, which needs `systemd` in the `passwd` and
    `group` lines of `/etc/nsswitch.conf`. On Debian and Ubuntu the package
    `libnss-systemd` adds it; on RHEL 9 the module is part of `systemd`,
    and the file of the `rockylinux:9` image lists it. The
    helper now warns at its start when the file does not list it, instead
    of leaving it to the first unit to fail with status 217.
    The helper writes the account when it chooses an id. The records are
    in `/run`, which a reboot empties: the package's unit
    `openseat-helper-accounts.service` writes them again early in the
    boot, before `sysinit.target`, so before any service with
    `DynamicUser=` and the default dependencies can start; the helper
    writes them again when it starts, too. Every writer of the accounts,
    the helper's start paths included, holds one lock file,
    `/run/userdb/.openseat-helper.lock`, only while it reads or writes
    accounts, never through a walk of a tree or another long step. It
    waits for it at most 10 seconds; the helper then answers "busy", and
    the message says what the holder noted it was doing. The unit is
    ordered after the local file systems only and requires no mount, so
    a data directory on a network mount makes no ordering cycle at boot.
    It runs when one of the directories that hold the stored ids
    (`spaces`, `builds`, `envs` and `moving` of the data directory) is not
    empty, and is skipped otherwise: on a new host, or while a network
    data directory is not mounted yet and its mount point holds only the
    empty directories of the package's `tmpfiles.d`. Neither the unit nor
    the helper is ordered after such a mount, and the helper may start
    before it too. So the unit does not cover a data directory that is
    not mounted by `local-fs.target` (a network or `nofail` mount: keep
    `server.data_dir` on a local file system, or restart the helper once
    the mount is there), nor services without the default dependencies
    that use dynamic users. Its conditions name `/var/lib/openseat`, the
    packaged default. An installation with another `server.data_dir` adds
    a drop-in (`systemctl edit openseat-helper-accounts.service`). An
    empty `Condition…=` line removes every condition, so the drop-in
    names them all again:

    ```
    [Unit]
    ConditionDirectoryNotEmpty=
    ConditionPathExists=/etc/openseat/hub.toml
    ConditionDirectoryNotEmpty=|/srv/openseat/spaces
    ConditionDirectoryNotEmpty=|/srv/openseat/builds
    ConditionDirectoryNotEmpty=|/srv/openseat/envs
    ConditionDirectoryNotEmpty=|/srv/openseat/moving
    [Service]
    ReadWritePaths=-/srv/openseat
    ```

    Every start of a unit of a space checks the space's id again in any
    case. It does not choose an id that the name service resolves to an
    account it did not make, that systemd gave to a dynamic user
    (`/run/systemd/dynamic-uid/`), or that a live process holds; it asks
    the name service through `getent`, with a time limit of 10 seconds and
    at most 1 MiB of answer. An answer other than "found" or "not found"
    refuses the choice. Before it starts a unit of a space it checks the
    space's id again: given to a dynamic user, or held by a process outside
    the space's own units, the start is refused with the id and what holds
    it. It needs to see the processes of every user. With `/proc` mounted
    with `hidepid=` alone it does: the group that may see every process
    is then 0 (`gid=` unset), and the helper runs as root with group 0.
    With `hidepid=` and `gid=<group>` it does not (it has no
    `CAP_SYS_PTRACE`, and is not given it: that would let it trace any
    process), and moves, new spaces and builds, starts and removals of
    spaces are refused with what to change: give the helper's unit that
    group, with `SupplementaryGroups=<group>` in a drop-in for
    `openseat-helper.service` (`systemctl edit openseat-helper.service`).
    `subset=pid` hides no process. Tried on Linux 6.18 with a separate
    mount of `/proc` and the capabilities of the helper's unit.
    **What the helper does not see.** The helper's unit has no network
    (`IPAddressDeny=any`). A name service that `/etc/nsswitch.conf` names
    and that asks a server itself, such as `ldap` (`libnss-ldap`) or `nis`,
    cannot answer it, so an account of such a service is not seen and its
    id may be given to a space. Services that ask a local daemon (`sss`,
    `systemd`, `files` and the other local ones) are seen.
    `openseat-hub check` warns when the file names another source.
    **The range on a new installation.** The default `uid_range`,
    `[61184, 65519]`, is also systemd's range for dynamic users. The
    helper keeps out of systemd's way as above, and the host tests show
    that systemd, asked for dynamic users many times after the helper
    chose ids, never gives one of them; a reboot with the early unit has
    not been tried on a host. On a new installation choose a range of its
    own, outside systemd's and outside every account, for example
    `[200000, 299999]`: then nothing of systemd can ever be given a
    space's id. An existing installation keeps its range: changing it
    gives the spaces new ids only when they are moved.
*   **No kernel keyrings for content.** On the `systemd` kind, no unit
    that runs content (instances, builds, runs and the probe) can use the
    kernel's keyrings: `keyctl`, `add_key` and `request_key` fail with
    `EPERM`, as the other refused calls do (`SystemCallFilter=~@keyring`
    after `@system-service`). The kernel keeps a keyring for each user
    id, shared by every process of it and outliving its units, and the
    helper gives a space's id to another space once the first is gone.
    Software that keeps credentials in a kernel keyring (for example a
    Kerberos ticket cache of type `KEYRING`) must keep them in a file
    instead.
*   **Ubuntu 26.04 confines `pasta` by AppArmor**, and its profile does
    not allow the namespaces of the Hub (above). The package now ships a
    profile of its own, `/etc/apparmor.d/openseat-pasta`: the rules of
    that profile and the line `/run/openseat*-netns/{,*} r,`. The
    post-installation script loads it where AppArmor is enabled, and the
    network units ask systemd to run `pasta` under it
    (`AppArmorProfile=`, with systemd going on without it where AppArmor or
    the profile is absent). No configuration file of `passt` is changed.
    It was then run on that one Ubuntu 26.04 host, with Ubuntu's own
    profile restored: `pasta` ran under `openseat-pasta`, `check`
    reported 40 attempts refused and nothing denied in the kernel log, a
    second version of the FastAPI application was deployed and the script
    ran again. Whatever the
    cause, a network unit that fails is now named: `check` and the
    helper's log say that the network namespace of the probe unit could
    not be made, quote what `pasta` wrote to the journal, and, where
    AppArmor is enabled and `pasta` was refused, name the fix
    ([troubleshooting.md](./troubleshooting.md#pasta-cannot-open-the-network-namespace)).
*   **Nothing else differed** in what was run: the options of `pasta`
    (`--config-net`, `--netns`, `--runas`, `-t`/`-u`/`-T`/`-U
    none`, `--no-map-gw`, `--dns-forward`, `--quiet`), `unshare
    --net=<file>` and `umount --lazy` exist in the versions above.

## The shim

`/usr/lib/openseat/shim` is the first process of every container of the
`podman` kind (stage 4). The Hub mounts it read-only into the container
and starts it as the entrypoint; it then does, inside the container, what
the image cannot be trusted to do: it reads the instance's variables from
a file in the runtime directory and removes the file before the workload
starts, sets the umask 0007, starts the command in a process group of its
own, ends that group at a deadline, and writes a record of how the command
ended. In maintenance containers it does the file work (packing and
unpacking environments, checking a finished build, removing trees) by
rules that refuse links leading out, devices, set-id files, hard links and
trees too deep or too large, naming the entry. `shim selftest` prints what
an image is; `shim probe` makes the attempts of the protection probes.

**Maintenance containers** (stage 4, piece 4.3-M). The Hub makes them in
the `podman` kind's trees, where it cannot write itself: the categories
under `data`, a space's data directory, a run's directory, a bundle
unpacked from the Hub's archive, an environment made read-only, a
runtime directory emptied (`shim maint clear`, which removes every entry
and leaves the directory), and a tree removed. A directory is made only
after `shim maint check-dir` (read-only) found it absent (status 3) or of
the right owner and group with another mode (status 5); `mkdir` then makes
it, or sets its mode back. Something else there (not a directory, a link,
another owner or group: status 4) is never taken. The checks look at the
owner, the group and the type, never the mode, because a space may change
the modes of its own directories.

A space's trees are removed only after these checks, each read-only
(`shim maint owns`):

*   its data directory `data/spaces/<space>` is checked first, as the
    space's id. If something else is there, nothing of the space is
    removed. If it is not there, the removal goes on;
*   each of its runs `data/runs/<run>` is removed only when the directory
    is the runtime user's and its `work` and `output` are the space's id
    or not there, all checked by one container;
*   each runtime directory of its instances and runs is emptied only when
    every entry in it is the space's id (`shim maint clear <tree> <id>`);
*   its bundles directory `data/bundles/<space>` is removed only when it is
    the runtime user's;
*   the data directory is removed last.

The whole removal has one time limit.
Each container is initialised, inspected and compared before it starts. Each runs `shim maint` as
its only process, as the runtime user (id 0 of its mapping) with the
four capabilities `CHOWN`, `DAC_OVERRIDE`, `FOWNER` and `FSETID`, no
network, and one tree mounted, with at most one of the Hub's operation
directories. Both roots of the kind's trees are first covered by an
empty, read-only memory file system of the container, so that a link
the image holds there cannot send a mount elsewhere. The Hub learns how
it ended only from the exit status (0 done, 1 refused or failed, 2 not
understood, and for the checks 3 nothing there, 4 something else there, 5
another mode): its log driver is `none`, so the shim's message is not
kept. A container the Hub could not delete is removed at the Hub's next
start, with any operation directory a stopped Hub left.

It has to run in images whose C library is unknown, or that have none, so
it is a static program for musl (`x86_64-unknown-linux-musl`;
`aarch64-unknown-linux-musl` is built in CI too). It depends on `rustix`
(with the feature `rand`), and on `nix` with the features `signal` and
`process` only, and is built with
`panic = "abort"`. The package build and
`scripts/verify-release.sh` refuse a shim with a program interpreter.

**Signals.** The kernel drops a signal sent to the first process of a
container when that process has no handler. So the shim blocks `TERM`,
`INT`, `HUP`, `QUIT`, `USR1` and `USR2` as soon as it starts; a blocked
signal stays pending, and one thread of the shim takes each and sends it
to the command's process group. `podman stop` therefore reaches the
command, and an app can shut down cleanly.

*   A signal that arrives before the command has started is passed on
    once it has started.
*   Each signal is passed on as it comes. A second `TERM` is passed on as
    a second `TERM`. The shim never sends `KILL` because of a signal; the
    runtime sends `KILL` itself when its grace period is over.
*   The shim's own deadline is kept as before: `TERM` to the group at the
    deadline and `KILL` 5 s later, whatever signals were passed on.
*   After the command's first process has ended, signals are taken and
    dropped.
*   The command starts with no signal blocked. The shim starts it through
    its internal mode `shim start`, which empties the signal mask and then
    becomes the command. The standard library of Rust does not empty the
    mask of a process it starts, and doing it there needs `unsafe`.
*   The modes that run a command do this: `exec`, `relay` and `selftest`.

**Descriptors.** Before anything else, the shim closes every descriptor
above 2 it inherited, by the numbers in `/proc/self/fd` (without `/proc`,
every number up to the hard limit of open files). Everything
it opens afterwards is closed on `exec`. The command gets standard input,
output and error and nothing else.

**Ending everything the command started (C80).** A command can leave its
process group, or start a new session, so its group alone is not enough.
What the shim can reach depends on where it runs:

| | The shim is the first process of the container (pid 1) | Anywhere else (only the tests) |
|---|---|---|
| At the deadline | `TERM`, and 5 s later `KILL`, to the group and to every other process of the container (`kill(-1)`) | The same signals to the group, its first process and every descendant the shim finds in `/proc` |
| When the command's first process ends | `KILL` to every other process of the container, then all are reaped; the record is written when none is left | `KILL` to every descendant it finds, until none is left (at most 10 s) |
| A signal passed on | To the group and to every other process of the container | To the group and its first process |
| What is sure | No process of the command outlives the shim or the record | Every process that is still a descendant is ended. The shim makes itself the reaper of its descendants, so an orphan stays one. Each process is signalled through a descriptor of it (`pidfd`), and only while its start time (`/proc/<pid>/stat`) is the one read when it was listed: a process that ended and whose id went to another is not signalled. On a kernel without `pidfd_open` (before 5.3) the start time is read just before `kill`, which leaves a short window. |

In production the shim is always pid 1: every container of the `podman`
kind has a pid namespace of its own. The relay in a unit of the `systemd`
backend is not the shim program: the unit runs `openseat-helper relay`,
which uses the shim's relay code but has no sweep and does not make
itself not dumpable. There the unit's control group (`KillMode=control-group`)
ends every process, and the unit's system call filter
(`SystemCallFilter=@system-service`) refuses `ptrace` and
`process_vm_readv`/`process_vm_writev`. So the column "anywhere else"
is only what the shim's tests see.

So `podman stop` reaches every process of the container, not only the
group. The shim stops trying after 10 s, which only a process the kernel
cannot end (in uninterruptible sleep) takes, and writes the record. When
it is not pid 1 and a descendant is still there, the log says "a process
of the command could not be ended".

**No tracing.** In `exec`, `relay`, `selftest` and `probe`, before any
child exists, the shim makes itself not dumpable (`PR_SET_DUMPABLE` 0).
The command runs as the same user, but without `CAP_SYS_PTRACE` it can no
longer attach to the shim (`PTRACE_ATTACH` and `PTRACE_SEIZE` give
`EPERM`), and `/proc/<shim>/environ` and `/proc/<shim>/mem` give `EACCES`.
The command itself, started by `exec`, is dumpable again. This holds
whatever Yama says; the test host had no Yama, so tracing was allowed
there by default and the test shows the refusal really comes from this.

The seccomp filter of the `podman` kind keeps `ptrace`,
`process_vm_readv` and `process_vm_writev` allowed, on purpose: a
debugger inside a workload (`gdb`, `strace`, `py-spy`) is allowed to
trace the workload's own processes. Not being dumpable is what keeps it
off the shim.

**The exit record (C115: no record is better than a planted one).**
The command runs as the same user as the shim and can write in the
directory of the record, so it can plant a file at `exit`. Before the
command starts, the shim reserves the record: a new file under a random
name (`.exit.<32 hex digits>` from the kernel's random numbers), made with
`O_CREAT | O_EXCL | O_NOFOLLOW`, with 256 bytes written (every record is
shorter), synced and held open. A name that is taken is not used; another
random name is tried, with no fixed number of tries. After the sweep
above, the shim:

1.  removes whatever lies at `exit` (a file, a link, a directory with what
    it holds);
2.  checks that its own name still leads to the file it holds: same
    device and inode, one link;
3.  writes the record through its descriptor from the start, cuts the
    file to the record's length, gives it mode 0640 and no ACL, and syncs
    it;
4.  renames it over `exit`, and checks that `exit` is then that file.

If any step fails there is no record: the reserved name and whatever lies
at `exit` are removed as far as they can be. If the record could not be
reserved at all (the file system was already full), the command still
runs, and at its end whatever lies at `exit` is removed. So a command
that fills the file system cannot stop the write, and a record the
command left is never what remains; a missing record means the instance
is lost (C97). A directory at `exit` that the shim cannot remove (one
holding a directory of mode 0000) means no record too.

As pid 1 no process of the command's own container is left when the
record is written. Anywhere else (only the tests), a process that escaped
the sweep could replace the record afterwards.

The record is still a claim of the space, not a fact about one container
(C118). Every container of a space runs under one host id and shares the
space's data, so a container that still runs can be handed a descriptor
of another's record and change it after that one's shim has gone. So the
exit status always comes from Podman's own answer, a kill for memory is
taken from Podman where Podman reports one, a record saying a time limit
ended the command is believed only when the Hub's own clock says the
limit had passed, and nothing that reaches beyond the space rests on a
record. The record of a maintenance container, which runs no content, is
the shim's own.

If the log cannot be opened, the environment file cannot be read, the
relay cannot listen or the command cannot be started, the record says so:
`status=126` and `failed=log`, `env`, `relay` or `start`. The environment
file is removed on every path, also when the shim fails early.

An OOM kill of the shim itself (the first process) leaves no record. For
4.3-F that is a run whose record is missing: "lost" under C97.

**`selftest`.** Each `--version` has one limit of 10 s for both the
program ending and its output closing. At the limit, or when the program
has ended, the shim kills everything the program started (the sweep
above, which can take up to 10 s more for a process the kernel cannot
end, and 1 s more to collect output) and reports
`"ran":false,"error":"did not answer within 10 s"` with the output it had.
So one `--version` takes at most about 21 s, not 10.

`os-release` is read only as a regular file: `/etc/os-release`, else
`/usr/lib/os-release`, each opened with
`O_RDONLY | O_NONBLOCK | O_NOFOLLOW | O_NOCTTY` and checked with `fstat`,
within 10 s. A pipe, a device or a link there is not read. Where
`/etc/os-release` is the usual link to `../usr/lib/os-release`, the
second is read; an image where both are links reports an empty
`os_release`.

**`probe`.** Each attempt gives `errno` (the number) and `errno_name`
(such as `EROFS`) on failure. `open` gives `kind` (`file`, `directory`,
`link`, ...). `write <dir>` makes its own file with a random name, with
`O_CREAT | O_EXCL | O_NOFOLLOW`, in the directory, and removes it. `ids`
gives `dir_errno` when the directory could not be read.

No link is followed in any part of a path given to `open`, `write` or
`ids`: the path is opened with `openat2` and `RESOLVE_NO_SYMLINKS` (Linux
5.6 and later), so a link in the image above the target (an image's
`/srv` leading to a read-only mount) cannot change the answer. A link
anywhere in the path gives `"errno":40,"errno_name":"ELOOP"` and
`"refused":"link"` (`"dir_refused":"link"` for `ids`). On a kernel
without `openat2`, the shim opens the path one part at a time from `/`,
each part with `O_PATH | O_NOFOLLOW` and checked to be a directory and
not a link, then opens the last part relative to its directory and
checks that it is the file it looked at; the answers are the same.

Which values come from the kernel alone, and which the image or another
process in the container could shape:

| From the kernel alone | Could be shaped |
|---|---|
| `ids`: the process's uid and gid | `ids`: the owner of a path in the image |
| `write`: the error number (such as `EROFS`) | `open`: whether a path exists and what it is |
| `cpu`: `cpu.max` from the cgroup file system | `connect`: a process in the container could listen on the socket |
| `links`: the interfaces, from `sysfs` | `net`, `speak`: a process in the container could listen on the address, and answer |
| `alloc`, `memory` and `fork`: the limits, though other processes of the same container count against them; `memory`'s `oom_kill` count from the container's own cgroup | `selftest`: `os_release` and the program's `--version` |

**Maintenance.** A finished tree and a tree given to a space lose their
access control lists (both kinds). A tree with an extended attribute in
the `user.` or `trusted.` name space is refused, naming the entry;
`security.` attributes (SELinux labels) are kept. Links are given to
their owner through a descriptor opened on the link itself
(`O_PATH | O_NOFOLLOW`), checked, then changed, so nothing can be put in
their place in between. A mount point in the tree is refused by `check`
and by `remove`, also a bind mount from the same file system.
`unpack` refuses a directory that is not empty, and an archive that
comes back to a directory it has left already (by then the directory has
its owner and mode, and nothing more is written into it). A link with a
second hard link is refused, like a file with one: giving it an owner
would change the other name too, which may lie outside the tree.

`pack` refuses a tree whose sparse files hold more than 64 MiB of holes
together. The archive has no sparse entries, so a hole would be written
out as zeros: a file of 60 GiB that takes no room would become 60 GiB of
archive. The holes are found with `SEEK_DATA` and `SEEK_HOLE` (a file
with as many blocks as bytes is not looked at further), so a file system
that compresses is not taken for sparse. `check` does not refuse sparse
files.

What was run: the shim's tests on Ubuntu 24.04, x86_64, as root and as
another user, against the debug build and against the static build. As
root, a test runs the shim as the first process of a new pid namespace
(`unshare --pid --fork --mount-proc`) and sends it `TERM` from outside:
the command and its child get it. In the same way, and also not as the
first process, the tests make the attacks of the review: a command that
leaves its group and ignores `TERM` is still ended at the deadline; a
process that left the group is ended when the command ends; the command,
run as another user without capabilities, tries `PTRACE_ATTACH`,
`PTRACE_SEIZE` and reading the shim's `environ` and `mem`, and is refused;
a command plants files at the names a record could be written to, and the
record is still the shim's. Mount points (bind mounts on the same file
system) are refused by `check` and `remove`. The attacks of the second
review: as root, a small `tmpfs` is mounted as the record's directory,
and the command plants `exit` and then fills every block, or every inode,
or the file system is full before the shim starts; the command replaces
the reserved file by its own, gives it a second name, or writes into it
(also as pid 1); a pipe is bound onto `os-release` in a mount namespace;
`probe` is given paths with a link above the target. In every case no
planted record remains and the answers are the kernel's. The aarch64 shim was built and checked
for static linking, not run. Not run: the shim in a real container under
podman.

## Not run anywhere

Other distributions and other versions of these; systemd older than 252
(refused); systemd newer than 257 except 259 on the one Ubuntu 26.04 host;
RHEL 9 itself and its other rebuilds; SELinux in enforcing mode; hosts
with AppArmor profiles for instances; the package's AppArmor profile for
`pasta`; cgroup v1.
