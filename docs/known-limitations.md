# Known limitations

Isolation and the host:

*   The `process` backend provides none of the six protections of the
    specification. It does not limit CPU, memory, processes or network
    access, whatever `[resources]` says. A build is asked to use the Hub's
    build proxy and nothing forces it to.
*   With the `process` backend an instance is a child of the Hub. An
    instance that is running when the Hub stops keeps running, and a
    restarted Hub adopts it, but nothing guarantees that it outlives the
    Hub.
*   With the `process` backend a run past its time limit is asked to end and
    has 10 seconds before it is ended by force. A run that was going when the
    Hub stopped has no such time after the Hub starts again: it is ended by
    force as soon as the Hub sees that its limit has passed.
*   The `systemd` backend reports every protection as missing until the
    helper's probe has run. The probe starts short-lived units in the
    sandbox of an instance and of a build and attempts each forbidden
    action; `openseat-hub check` and the Hub's start use it. A protection
    counts only when every attempt on it was refused. A host whose
    control groups lack the memory, pids or cpu controller (a container,
    some virtual machines) does not get `resource_limits`, and with the
    default `isolation.require` the Hub refuses every deployment there.
*   Resource limits (memory, CPU, processes) were seen enforced on a
    normally booted Ubuntu 24.04 with systemd 255 in CI, with the
    out-of-memory kill and its cause read from a real unit. Nowhere else.
*   Every unit has a network namespace of its own. An instance with
    `network = "allow"` reaches the outside through one `pasta` process
    of its own (package `passt`; about 28 MiB of memory each), outbound
    only; nothing reaches a port it binds or its abstract
    Unix sockets. A build has no network and reaches only the Hub's build
    proxy. The CI host job runs this on a normally booted Ubuntu 24.04.
    The mechanism is more than the specification names (systemd
    properties only) and awaits its author's confirmation; see
    `docs/research/experiments-systemd.md` there.
*   The unit files of `openseat-helper` and of the Hub, with their
    hardening directives, are started by the installation test
    (`tests/e2e/install.sh`), which CI runs on a normally booted Ubuntu
    24.04 after installing the package with apt; see `docs/install.md`,
    "The tested path".
*   Known limits of the sandbox: when the helper is restarted while a
    build runs, the later commands of that build are protected against a
    swapped directory by device and inode number alone (see
    [docs/security-review.md](./security-review.md)); there is no
    size limit on data directories or logs; the helper sees accounts in
    `/etc/passwd` and `/etc/group` only, not those of LDAP or SSSD; an
    instance with network access can reach other machines of the site's
    network (not the host itself, and not link-local addresses).
*   The helper needs `libnss-systemd` and `passt` on the host: systemd
    does not start a unit as a user id without an account, and the helper
    writes the accounts of unit users to `/run/userdb`; `pasta` gives
    each instance with network access its own network namespace.
*   The package that `scripts/build-release.sh` builds from `packaging/`
    is installed, used and removed by that test. Signing works and is
    tested with a throwaway key (`tests/e2e/signing.sh`), but no release
    is signed: the project has no release key yet. An upgrade from one
    package version to the next, and the way back, is tested by
    `tests/e2e/upgrade.sh`, with two builds of one source and from the
    package of stage 1 to this one (migrations 2 to 4 applied with a space
    in use); both have been rehearsed in a systemd in private namespaces
    only, not run with `apt-get`. CI runs both.
    See [packaging/README.md](../packaging/README.md).
*   The client is built and packaged for Linux on x86_64 only. For the
    other platforms the specification names, see
    [docs/install.md](./install.md#the-client-on-other-platforms).

Serving:

*   `content.mode = "same-origin"` serves every space under `/s/<space>/`
    on the Hub's own host. It is for a development machine only: a space's
    page then shares a browser origin with the Hub and with every other
    space. The two R types have not been tried in it.
*   `content.mode = "host"` serves every space on one content host. The
    Hub stays protected, but spaces are not protected from each other: use
    it only where every publisher is trusted with every other publisher's
    viewers. Streamlit was not tried in it. Only `"subdomain"`, with a
    wildcard DNS record and certificate for the content domain, keeps
    spaces apart in the browser.
*   HTTP/1.1 only, towards clients and towards instances. No HTTP/2.
*   On a Hub with the `process` backend a space cannot be made `public`.
*   `identity = "start"` (one instance per user) was tested against the
    real programs with FastAPI only. A type that counts sessions, such as
    Shiny, is covered by the dispatcher's tests with a fake backend.
*   Each instance listens on a Unix socket whose path must fit in 107
    bytes. With the `process` backend this limits the length of
    `server.data_dir`.

Content:

*   The R content types `shiny-r` and `plumber` were confirmed with R
    4.3.3, shiny 1.8.0, plumber 1.2.1, httpuv 1.6.14 and renv 1.0.3, the
    versions Ubuntu 24.04 ships, from a repository on the test machine.
    Newer versions, and a restore from CRAN or Posit Package Manager, have
    not been run. `repositories.r` has no default: the operator sets it.
    A Plumber space does not serve Plumber's documentation pages.
*   `streamlit` starts through a script that replaces an internal function
    of Streamlit. It was confirmed with Streamlit 1.67.0 on Python 3.13
    only.
*   Operator content types: `build` steps, `health`, `warmup` and
    `routing(base_path_header)` are unstable parts of the interface and
    may change. A space cannot override the warm-up of its type. A service
    must listen on a Unix socket. Only Flask fixtures were run as operator
    types. `detect` and `plan` of an operator's type run in a child
    process of the Hub, which adds its start to every deployment of such
    a type.
*   Jobs: the `quarto` and `rmarkdown` types need Quarto and pandoc,
    which the operator installs; they were confirmed with Quarto 1.11.9 and
    pandoc 3.9 only. `openseat-hub backup` does not include rendered outputs.
    Rendered files are served without byte ranges.
*   `rust` and `script-rust`: built and run on a `systemd` or `process`
    backend, and not yet on `podman` or `kubernetes`. A private Cargo registry
    that needs a token works on `systemd` only. Uploaded programs are for Linux
    with glibc, or static.
*   `elixir`: built on a `systemd` or `process` backend only, and tested with
    Elixir 1.18, Erlang/OTP 27 and Phoenix 1.8 on x86_64. Packages that use
    `rustler_precompiled` do not build on a `systemd` backend, and packages of
    a private Hex organisation on none. Instances are not connected into an Erlang cluster. Under a path,
    LiveView does not connect for a visitor who came by an alias. On a
    `systemd` backend an application cannot reach a database on the machine
    of the Hub. See [phoenix.md](./phoenix.md).
*   The Hub uses the interpreters listed in `hub.toml`. It does not install
    Python, R, Rust, Elixir or Erlang.

Accounts and storage:

*   Sign-in is by local password, by a host account through PAM, or through an
    OIDC, OAuth 2.0 or SAML provider ([docs/sign-in.md](./sign-in.md)). The Hub
    speaks no LDAP itself. Sign-in through an OIDC provider was tested against a
    test provider inside the tests, which signs with ES256, and against
    dex, which signs with RS256
    ([what was tested against dex](./sign-in.md#tested-against-dex)).
    No other real OIDC provider was tried.
*   The Hub learns a user's groups at the provider only when the user signs
    in. A person removed there keeps access until their session or token
    ends, unless the account is disabled
    ([docs/sign-in.md](./sign-in.md#the-limit-membership-can-be-out-of-date)).
*   A user can be talked into approving another person's `openseat login`
    in the browser. The approval page shows what is asking; the risk is
    not eliminated.
*   A Hub on SQLite is one node. Several nodes need PostgreSQL and a shared
    file system ([docs/cluster.md](./cluster.md)).
*   The dashboard does not do everything that the `openseat` client and the API
    do; [docs/dashboard.md](./dashboard.md) says what is not there.

Galaxies:

*   The Hub makes no backup or copy of a volume, and offers no lock to
    programs that write to one together
    ([docs/galaxies.md](./galaxies.md#volumes)).
*   A quota that is only measured does not stop a program: the volume can fill
    its disk. Quotas that are enforced need XFS or ext4 with project quotas.
*   A quota that the file system keeps stopped the writer on ext4 and on XFS on
    a host with systemd 259 and project quotas, with an earlier state of this
    code. The present code has not been run there yet, and CI leaves these tests
    out, because its machines have no project quotas. Try such a quota on your
    host before you rely on it.
*   That volumes are there after a restart of the machine was tested with the
    records in `/run` removed, not with a real reboot.
*   In a volume of the `systemd` backend, a program that sets the mode of a
    directory and keeps its set-group-ID bit is refused, as with `chmod 750`
    ([docs/galaxies.md](./galaxies.md#files-and-their-modes)).
*   The `kubernetes` backend has no volumes.
*   The dashboard does not make or delete a galaxy or change its title, and
    makes no space in one. The command line and the API do
    ([docs/dashboard.md](./dashboard.md#galaxies)).
*   No integration uses one person's account in a galaxy's space, so a job
    there works with a `service` integration or a secret.
*   A viewer who let a space use an account is not asked again when the
    members of a group change, also a group that is a member of the galaxy
    ([docs/hub-socket.md](./hub-socket.md#in-a-galaxys-space)).
*   An offer can be withdrawn and made again, and the space changed, while the
    other account reads what comes with it. The account sees what it got
    after it has accepted.
*   A member of a galaxy by a group is not on the mail lists of its spaces.
*   A node of the release before galaxies is not kept from starting beside
    them ([docs/upgrade.md](./upgrade.md#galaxies-in-a-cluster)).

The project:

*   No release has been made. An upgrade between two builds of one source
    and a restore from a backup were carried out in a rehearsal
    ([docs/upgrade.md](./upgrade.md)).
*   There is no end-to-end test crate as the specification plans it (`e2e/`).
    The end-to-end tests are in `crates/openseat-hub/tests/` and
    `crates/openseat-deploy/tests/`, and use the `process` backend.
*   The performance figures of the specification were measured once, on
    a small shared machine with the `process` backend only:
    [docs/performance.md](./performance.md). Nothing was measured with
    the `systemd` backend or on the reference host.
*   One security advisory is accepted in `deny.toml` with its reason: the
    bundled SQLite (RUSTSEC-2026-0459). The fix needs a newer major
    version of the database library.
