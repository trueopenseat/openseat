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

The host tests are the four programs of `scripts/host-tests.sh`: the
helper against a real systemd (10 tests), the conformance suite of the
`systemd` backend (2), the hostile application of acceptance test G-3 (2),
and deployments of FastAPI, Shiny for Python and Streamlit through the Hub
(8, of which the three R tests are skipped by name without R).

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
*   **Nothing else differed** in what was run: the options of `pasta`
    (`--config-net`, `--netns`, `--runas`, `--ipv4-only`, `-t`/`-u`/`-T`/`-U
    none`, `--no-map-gw`, `--dns-forward`, `--quiet`), `unshare
    --net=<file>` and `umount --lazy` exist in the versions above.

## Not run anywhere

Other distributions and other versions of these; systemd older than 252
(refused) and newer than 257; RHEL 9 itself and its other rebuilds; SELinux
in enforcing mode; hosts with AppArmor profiles for instances; cgroup v1.
