# Packaging of True Open Seat Hub

Files for installing the Hub on the first supported platform, Ubuntu 24.04,
x86_64.

## Status: unverified

**Nothing here has been installed, and no unit here has been started.** The
machine these files were written on has no systemd as its service manager.

**`openseat-helper` and the sandbox it builds are not a verified security
boundary.** The specification says so itself: stage 1, section 6, "The
sandbox and the helper", is marked unresolved (question Q8), and its
"Step 0: experiments" (E1 to E12) decide the sandbox mechanism on an Ubuntu
24.04 host. Those experiments have not been done. The helper is a first
implementation for them to confirm or change. It prints a warning to that
effect every time it starts. Do not put publishers' code behind it before
the experiments have passed.

## What was tried, and what was not

Tried on the development machine (Linux 6.18, systemd 255 installed but
not running, as root):

| What | Result |
| --- | --- |
| `systemd-analyze verify` on the three unit files | No complaint except that the two binaries are not installed. |
| `systemd-sysusers --dry-run openseat.sysusers` | Would create user and group `openseat`. |
| `systemd-tmpfiles --create --root=<scratch>` on `openseat.tmpfiles` | The file parses. Directories were not created, because the user `openseat` does not exist there. |
| `sh -n` on `deb/postinst` and `deb/prerm` | Both parse. |
| The helper's own tests (`cargo test -p openseat-helper`) | Pass: validation of hostile requests, and file operations as root against planted links, set-user-id files and hard links. systemd is a recording fake in them. |
| A socket made by one user under the access list the helper sets, opened by a second user and refused to a third | Works with umask 007. **Fails with umask 022**: `bind` applies the umask, so the list's mask loses write access. Hence `UMask=0007` in instance units. This is a first result for experiment E3, on one kernel. |

Not tried:

*   Installing the package, or building it. There is no `debian/rules` or
    build script; `deb/control`, `deb/postinst` and `deb/prerm` are the
    three files the specification lists. The pinned uv binary the
    description mentions is not fetched by anything here.
*   Starting `openseat-hub.service`, `openseat-helper.socket` or
    `openseat-helper.service`. In particular the hardening directives of
    the two services have not been run; one of them may turn out to stop
    the program from working.
*   Any transient unit. Not one property of the instance, build or probe
    units has been accepted by a systemd.
*   The helper's D-Bus calls.
*   The `ExecStart` of `openseat-hub.service`: the command
    `openseat-hub serve --config ...` is assumed.

## Known gaps to settle in the experiments

*   A build unit must reach its proxy on the loopback address, and
    systemd's address rules carry no port: a build can connect to every
    loopback port of the host (E4).
*   With `network = allow` an instance shares the host's abstract Unix
    sockets (E4).
*   systemd mounts a unit's paths by name. The Hub's user owns the
    directories above them and could swap one for a link after the
    helper's check. The unit would see another path with the rights of the
    space's unprivileged user only.
*   No size limit on data, temporary directories or logs; no log rotation
    (E11).
*   The helper reads accounts from `/etc/passwd` and `/etc/group` only.
    An account that exists only in a network directory (LDAP, SSSD) is not
    seen by the check that `isolation.uid_range` is unused.
*   The request format has no operation for the probe units of
    `openseat-hub check`; the probe template exists and nothing reaches it.

## Files

| File | Installed as | Notes |
| --- | --- | --- |
| `openseat-hub.service` | `/usr/lib/systemd/system/` | User `openseat`; the only capability is `CAP_NET_BIND_SERVICE`, for port 443. |
| `openseat-helper.socket` | `/usr/lib/systemd/system/` | `/run/openseat-helper/helper.sock`, owner `openseat`, mode 0600. |
| `openseat-helper.service` | `/usr/lib/systemd/system/` | Root; no network. The binary is `/usr/lib/openseat/openseat-helper` and must stay under `/usr`: it is also the first program of every instance unit. |
| `openseat.sysusers` | `/usr/lib/sysusers.d/openseat.conf` | The user `openseat`. |
| `openseat.tmpfiles` | `/usr/lib/tmpfiles.d/openseat.conf` | Directories and modes of stage 1, section 1. |
| `hub.toml.example` | `/usr/share/doc/openseat-hub/` | Copied to `/etc/openseat/hub.toml` (`root:openseat`, 0640) at first installation. |
| `deb/control`, `deb/postinst`, `deb/prerm` | package metadata | See above. |

`hub.toml.example` is a copy. The source of truth is
`crates/openseat-types/hub.example.toml`, which that crate's tests parse. A
test of the helper crate (`tests/packaging.rs`) fails when the two differ;
copy the file again when it does.

The file system of `/run` must support POSIX access-control lists (tmpfs on
Ubuntu does): the helper sets one on each instance's runtime directory.
