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
`e2e_scheduler` and `e2e_rebuild`. They take their backend from `OPENSEAT_TEST_BACKEND`:
unset, `process`; `systemd` on a host that `scripts/host-tests.sh` set
up; any other value fails them and names the variable. Locally and in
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
`/run/openseat-helper` or `/run/openseat-pam` exists, fails every test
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

It has to run in images whose C library is unknown, or that have none, so
it is a static program for musl (`x86_64-unknown-linux-musl`;
`aarch64-unknown-linux-musl` is built in CI too). It depends on `rustix`,
and on `nix` with the feature `signal` only, and is built with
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
every number up to the limit of open files, at most 65,536). Everything
it opens afterwards is closed on `exec`. The command gets standard input,
output and error and nothing else.

What was run: the shim's tests on Ubuntu 24.04, x86_64, as root and as
another user, against the debug build and against the static build. As
root, a test runs the shim as the first process of a new pid namespace
(`unshare --pid --fork --mount-proc`) and sends it `TERM` from outside:
the command and its child get it. The aarch64 shim was built and checked
for static linking, not run. Not run: the shim in a real container under
podman.

## Not run anywhere

Other distributions and other versions of these; systemd older than 252
(refused); systemd newer than 257 except 259 on the one Ubuntu 26.04 host;
RHEL 9 itself and its other rebuilds; SELinux in enforcing mode; hosts
with AppArmor profiles for instances; the package's AppArmor profile for
`pasta`; cgroup v1.
