# Status

**Not released.** The code implements stage 1 of the specification, and
every release gate of that stage passes on Ubuntu 24.04 in CI. You build
from source, or build the package yourself.

*   **The `systemd` backend is the one for real use.** A root helper runs
    each application as a unit with a user, a filesystem view and a network
    namespace of its own, under memory, process and CPU limits.
    `openseat-hub check` has the helper attempt every forbidden action on
    the host at hand, and the Hub refuses deployments that need a
    protection the attempts did not see hold. On a normally booted Ubuntu
    24.04 with systemd 255, in CI, all six protections are present and
    tested, and a deployment runs under the default requirements. It needs
    the packages `passt` and `libnss-systemd`.
*   **The package installs and works.** CI builds the Debian package,
    installs it with apt on a fresh machine, starts the packaged services,
    deploys through them, restarts the Hub, takes a backup and removes the
    package. `tests/e2e/install.sh` is that test and the worked example of
    an installation.
*   **The `process` backend is for testing only.** It gives no isolation
    between applications, and none between an application and the Hub. The
    Hub says so at start, in `check` and in `admin status`.
*   **Five content types work: FastAPI, Shiny for Python, Streamlit, Shiny
    for R and Plumber.** The host tests deploy each of them through the
    `systemd` backend: the environment is built in a build unit that
    reaches only the Hub's build proxy, and the application is served
    from a sandboxed unit in a network namespace of its own. CI runs this
    on a normally booted Ubuntu 24.04, with R 4.3 from Ubuntu and the
    packages of Posit Package Manager.

*   **Stage 2a is implemented: sign-in through a provider, scripts and
    documents, addresses and one instance per user, and content types of
    the operator.** None of it is released.
    People can sign in through an OpenID Connect or OAuth 2.0 provider, and
    `openseat login` then works through the browser
    ([docs/sign-in.md](./sign-in.md)). This is the first milestone of
    stage 2a. It is tested against a test provider inside the tests, and
    its main paths against one real identity provider, dex.
*   **Scripts and documents exist.** A Python, R or bash script runs to
    completion when a run is asked for, and a Quarto or R Markdown document
    is rendered when it is deployed; the Hub serves the rendered files
    under the space's access rules ([docs/jobs.md](./jobs.md)). This
    is the second milestone of stage 2a. A
    host test kills a run for its memory and holds it to its limits of
    processes and processor time; it can do that only on a host whose
    control groups have those controllers (the hosted CI machine), not on
    the development machine. Documents with Python and R code are rendered
    in the sandbox of a run on systemd.
*   **Aliases, the `host` mode and one instance per user exist.** A space
    can have further addresses; `content.mode = "host"` serves every space
    on one host under a path, without protecting spaces from each other;
    and `identity = "start"` runs one instance for each user
    ([docs/addresses.md](./addresses.md)). This is the third milestone
    of stage 2a. `host` mode was tested in a headless Chromium over TLS,
    with a certificate the test makes, the attack on the hand-over page
    included; not in other browsers.
*   **Content types of the operator exist.** Definitions placed in a
    directory are loaded, checked and reloaded without a restart of the
    Hub, and are evaluated in a process of their own
    ([docs/content-type-authoring.md](./content-type-authoring.md)).
    This is the fourth and last milestone of stage 2a. Only Flask was run
    as an operator's type, on both backends, with its health and warm-up
    checks.
*   **Custom domains exist.** This is the first milestone of stage 2b. A
    space can be served at a host name of its own, attached by an
    administrator or by its owner under suffixes the operator lists; the
    Hub picks the certificate by server name, or a proxy in front ends TLS
    ([docs/custom-domains.md](./custom-domains.md)). Tested with the
    real programs and certificates the tests make; not in a real browser,
    and not behind a real proxy.
*   **Integrations and deploying from Git exist.** This is the second
    milestone of stage 2b. An administrator registers a GitHub OAuth App, a
    GitLab application or another OAuth 2.0 client; users connect their
    account on the Hub's account page; and a space deploys, on request, from
    a branch or tag of a repository with the connection of the person who
    asks ([docs/integrations.md](./integrations.md),
    [docs/deploy-from-git.md](./deploy-from-git.md)). Tested against
    stand-ins for GitHub, GitLab and an OAuth 2.0 server in the test
    process; not against the real services, and not in a real browser.
*   **The Hub socket exists.** This is the third milestone of stage 2b.
    Every instance and run has a Unix socket on which it asks the Hub for
    the token of the viewer it serves (after the viewer agrees on a
    consent page), the integration's own token, or, for a job, its
    owner's token; with the owner's leave a space reads its own state and
    starts its own runs ([docs/hub-socket.md](./hub-socket.md)).
    Tested end to end with the `process` backend and stand-ins for the
    services, and on the `systemd` backend for the socket's isolation; not
    against the real services, and not in a real browser.
*   **Schedules exist.** This is the first milestone of stage 3a. A script
    or a document runs at the times of five cron fields in a time zone, set
    in the project file or with `openseat schedule`; missed firings are
    skipped or made up once, and a firing never starts two runs
    ([docs/schedules.md](./schedules.md)). Tested with a clock the
    tests move: a Hub stopped across firings, a clock set forward and back,
    clock changes, and two schedulers on one database. One Hub node only.
*   **Rust applications work, as web services and as scripts.** The Hub builds
    a project from `Cargo.lock` on a `systemd` or `process` backend, or runs a
    finished program where the operator allows it
    ([docs/content-types.md](./content-types.md#rust)). Tested with axum and
    with programs that have no dependencies.
*   **Elixir applications work: Phoenix, LiveView and Plug.** The Hub builds
    a project from `mix.lock` on a `systemd` or `process` backend, can change
    its database before a new version starts, and gives it the key of its
    sessions ([docs/phoenix.md](./phoenix.md)). Tested in Chromium with a
    project of Phoenix 1.8 and SQLite, on both backends; the change of the
    database in the browser, and PostgreSQL, on `process` only.

Before it is used for code you do not trust, know what has **not** been
done: no person but its authors has read the helper and the proxy; it is
installed and fully tested on Ubuntu 24.04 x86_64 only (the helper's tests
also pass on aarch64 and with the systemd of Debian 13 and RHEL 9, see
[docs/platforms.md](./platforms.md)); the IPv6 of instances was tested on a test
network, not on a host with public IPv6; the
longest run under load was 5 hours 20 minutes, not the 24 hours a release
needs; it found the Hub's memory rising, and with the fix the same run
passed every rule
([docs/performance.md](./performance.md)); nothing is signed, because
the project has no release key yet. Two independent readings by an
automated reviewer, one of the running code and one of the helper and the
proxy's request handling, found no critical or high defect; their findings
are fixed. They are recorded, with what they did not reach, in
[docs/security-review.md](./security-review.md).

More in [Known limitations](./known-limitations.md).
