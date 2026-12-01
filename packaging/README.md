# Packaging of True Open Seat Hub

Files for installing the Hub on the first supported platform, Ubuntu 24.04,
x86_64.

## Status: verified in part; not yet fit for untrusted code

**The unit files here have not been installed, and none of them has been
started.** That has not changed.

**`openseat-helper` and the sandbox it builds have now been run against a
real systemd**, but not on a normal host and not completely:

*   **Where:** systemd 255 of Ubuntu 24.04, as PID 1 of private PID and
    mount namespaces inside a virtual machine. Its control groups have no
    memory, pids or cpu controller, and its network namespace is the
    machine's own. Not a normally booted host.
*   **Not shown anywhere: resource limits.** A unit's memory, CPU and
    process limits are set and were never seen enforced. Nothing may be
    said about them, or about what happens when an instance runs out of
    memory, until the host tests have run on a normally booted host.
*   **Not solved:** with `network = "allow"` an instance can listen on a
    TCP port and reach abstract Unix sockets; a build can reach every
    loopback port of the host.

So the sandbox is still **not fit for untrusted code**: not all six
protections have been shown. The helper says so at every start, and the
Hub says so in `openseat-hub check`, at start and in `admin status`. Do
not put publishers' code behind it.

The record of the experiments, with the exact properties and what was
observed, is `docs/research/experiments-systemd.md` in the specification
repository. Its section "Decisions for the author" lists what the
specified mechanism cannot give.

## What was verified, and how to repeat it

Run against systemd 255 through the real helper, and kept as tests
(`scripts/host-tests.sh`; 10 host tests in 4 test programs, all passing
there):

| What | Result |
| --- | --- |
| Every unit property and D-Bus call of the helper | Accepted by systemd. One property is accepted and has no effect on Ubuntu 24.04 (`SocketBindDeny`); two that were tried were changed (see the experiments). |
| An instance's environment (experiment E1) | Arrives from the Hub's file on standard input. No unit property, unit file or status output holds a value. |
| The filesystem view (E2) | Only the listed paths; no bus socket, no data directory, no `/etc/passwd`, only the unit's own processes. `/tmp` and `/dev/shm` are private and size-limited. |
| The socket (E3) | The Hub connects; another user and another unit cannot. Needs umask 007 in the unit, which the helper sets. |
| `network = "deny"` (E4) | Nothing can be connected to or bound. |
| `network = "allow"` (E4) | Loopback and the host's own addresses are refused. **Binding a TCP port and abstract Unix sockets are not.** |
| Space directories, unit users, hand-over, removal (E6) | Work, against planted links, set-user-id attempts and odd modes. A unit user needs an account: see below. |
| FastAPI with numpy and pandas, Shiny for Python (E7) | Serve under the system-call filter. |
| Hostile requests over the real socket (E12) | All refused and logged. |
| The probe (`probe` operation) | 37 attempts in probe units; on that machine 27 refused, the rest reported by name. |
| The Hub end to end | The FastAPI fixture is deployed through the Hub and served from a unit; the Hub is killed and finds the instance again. |

To repeat, as root, with cargo, uv and a Python 3 under `/usr`:

```bash
scripts/host-tests.sh              # boots systemd in namespaces if needed
scripts/host-tests.sh --on-host    # on a normally booted TEST host
```

On a normally booted host the same tests then **require** the limits to
hold: the "not verified here" paths are taken only when the kernel's own
list (`/sys/fs/cgroup/.../cgroup.controllers`) lacks the controller. Stop
the packaged `openseat-helper.socket` and `openseat-hub.service` first;
the script uses the real `/run/openseat` and refuses to run beside them.
No machine has run `--on-host` yet.

Checked on the files here without starting anything:

| What | Result |
| --- | --- |
| `systemd-analyze verify` on the three unit files | No complaint except that the two binaries are not installed. (Run before `/run/userdb` was added to the helper's unit.) |
| `systemd-sysusers --dry-run openseat.sysusers` | Would create user and group `openseat`. |
| `systemd-tmpfiles --create --root=<scratch>` on `openseat.tmpfiles` | The file parsed, before the `/run/userdb` line was added. |
| `sh -n` on `deb/postinst` and `deb/prerm` | Both parse. |
| `tests/packaging.rs` of the helper crate | The files agree with the code: socket path, users, modes, the writable paths of the helper, the dependency on `libnss-systemd`. |

Still not tried:

*   Installing the package, or starting `openseat-hub.service`,
    `openseat-helper.socket` or `openseat-helper.service` as written here.
    The helper ran as a plain root process started with `systemd-run`, so
    **its own hardening directives have never been in effect**; one of
    them may stop it from working (it must write `/run/userdb` and the
    data directory, and talk to systemd over the system bus).
*   Anything with AppArmor active, as on a default Ubuntu installation.
*   IPv6 address rules.
*   The R content types under the sandbox.
*   The `ExecStart` of `openseat-hub.service`.

## What the helper needs from the host

*   **`libnss-systemd`**, with `systemd` in the `passwd` and `group` lines
    of `/etc/nsswitch.conf` (the default on Ubuntu 24.04 server). systemd
    does not start a unit as a user id without an account. The helper
    writes a record for each unit user to `/run/userdb`; this module makes
    them visible. Without it every instance fails at start with status
    217, and the helper's error says so. The package depends on it.
*   POSIX access-control lists on the filesystem of `/run` (tmpfs has
    them): the helper sets one on each instance's runtime directory.
*   cgroup v2 with the memory, pids and cpu controllers, for limits.
*   The operator's certificate settings, where TLS is inspected: set
    `SSL_CERT_FILE` (and `UV_NATIVE_TLS` or `UV_SYSTEM_CERTS`) on
    `openseat-helper.service`; builds get these three and nothing else of
    the helper's environment.

## Known gaps

*   With `network = "allow"` an instance can listen on a TCP port, which
    the outside can then reach without the Hub's sign-in, and can reach
    the abstract Unix sockets of the host and of other such instances.
    The probe reports `network_policy` and `peer_isolation` as partial,
    and with the default `isolation.require` the Hub refuses every
    deployment.
*   A build must reach its proxy on the loopback address, and systemd's
    address rules carry no port: a build can connect to every loopback
    port of the host.
*   systemd mounts a unit's paths by name. The Hub's user owns the
    directories above them and could swap one for a link after the
    helper's check. The unit would see another path with the rights of the
    space's unprivileged user only.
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
| `openseat-helper.service` | `/usr/lib/systemd/system/` | Root; no network. The binary is `/usr/lib/openseat/openseat-helper` and must stay under `/usr`: it is also the first program of every instance unit and of every probe unit. May write the data directory, `/run/openseat` and `/run/userdb`. |
| `openseat.sysusers` | `/usr/lib/sysusers.d/openseat.conf` | The user `openseat`. |
| `openseat.tmpfiles` | `/usr/lib/tmpfiles.d/openseat.conf` | Directories and modes of stage 1, section 1, and `/run/userdb`. |
| `hub.toml.example` | `/usr/share/openseat/` | Copied to `/etc/openseat/hub.toml` (`root:openseat`, 0640) at first installation. Not under `/usr/share/doc`, which an installation may leave out (container images do). |
| `deb/control`, `deb/postinst`, `deb/prerm` | package metadata | See above. |

`hub.toml.example` is a copy. The source of truth is
`crates/openseat-types/hub.example.toml`, which that crate's tests parse. A
test of the helper crate (`tests/packaging.rs`) fails when the two differ;
copy the file again when it does.
