# The image to try True Open Seat Hub

**TESTING ONLY: content is not isolated.** This image runs the Hub with its
`process` backend. Every application, and every package installation, runs
as the Hub's own user. An application can read the Hub's database, its
signing and encryption keys, every space's secrets and every other space's
files. Use it to try the Hub, alone or with people you trust fully. Do not
store any secret of value in it. The image's labels, `openseat-hub check`,
the Hub's start log and every page it serves say the same.

## What it holds

| Part | What |
| --- | --- |
| Base | Ubuntu 24.04, pinned by digest in `Containerfile` |
| First process | `tini -g`: it reaps every orphan, and passes a signal to the Hub's whole process group |
| The Hub | `openseat-hub serve`, from the release build, as user `openseat` (10001, group 10001). No process in the container is root |
| The client | `openseat`, the same release |
| Interpreters | The distribution's Python 3.12. No R |
| uv | The version the package ships, checked against its pinned checksum |
| openseat-mix | `/usr/lib/openseat/openseat-mix`, the same release: it fetches the packages of Elixir builds. No Elixir |
| Configuration | `/etc/openseat/hub.toml`, from `hub.toml` here: owned by root, read-only to the Hub's user |
| Data | The volume `/var/lib/openseat`: the database and the keys, the environments and the applications' files |

No file in the image has a set-user-id or set-group-id bit. The default
configuration holds no credential: no sign-in provider, no mail server, no
integration. It has no file of the root helper or of `openseat-pam`.

It is built by `scripts/build-image.sh` from the release binaries and
tested by `scripts/test-image.sh`. CI keeps the image as an archive, and
the release workflow adds that archive and its checksum to the release's
artefacts. It is not pushed to any registry.

## Running it

Load the archive, then run the Hub with a volume for its data:

```bash
docker load --input openseat-hub-testing_<version>_amd64.image.tar.gz
docker volume create openseat-data
docker run --rm --read-only --cap-drop ALL --security-opt no-new-privileges \
    --tmpfs /tmp --volume openseat-data:/var/lib/openseat \
    openseat-hub-testing:<version> init-admin
docker run --detach --name openseat --read-only --cap-drop ALL \
    --security-opt no-new-privileges --tmpfs /tmp \
    --volume openseat-data:/var/lib/openseat \
    --publish 127.0.0.1:8080:8080 openseat-hub-testing:<version>
docker logs openseat
```

`init-admin` prints the administrator's one-time password. Run it before
the Hub starts, or while it is stopped: one process holds the database at a
time. The log's first line is the testing warning.

What each option does:

*   `--read-only`: the image's files cannot be changed. The Hub writes only
    to the volume and to `/tmp`.
*   `--tmpfs /tmp`: a memory-backed `/tmp`. Required with `--read-only`.
*   `--cap-drop ALL` and `--security-opt no-new-privileges`: the Hub needs
    no capability and never gains one.
*   `--volume ...:/var/lib/openseat`: required. Without it the data is lost
    with the container.
*   `--publish 127.0.0.1:8080:8080`: the Hub listens on every address of
    the container, port 8080, so that a published port reaches it. Publish
    it on the host's loopback address only. The configuration names
    `localhost` as the Hub's host: other names are answered with status 421.

Then sign in and deploy from the host, with the `openseat` client of the
same version:

```bash
openseat login --server http://localhost:8080 --username admin
cd my-app && openseat init && openseat deploy
```

The space is at `http://localhost:8080/s/<space>/`: the image uses
[same-origin mode](../../docs/configuration.md#same-origin-mode), which needs
no second name and is for a development machine only.

Where the network inspects TLS, builds cannot download packages until
they trust the site's certificate authority: mount it and set
`SSL_CERT_FILE`, which the Hub passes to builds, for example `--volume
./site-ca.pem:/etc/ssl/site-ca.pem:ro --env SSL_CERT_FILE=/etc/ssl/site-ca.pem`.

Stop it with `docker stop openseat`. The Hub ends, and with it every
application in the container.

### The volume

The Hub runs as user 10001, group 10001, and must own the directory mounted
at `/var/lib/openseat`, with mode `0700`:

*   A named volume, as above, needs nothing: Docker copies the image's
    empty `/var/lib/openseat`, with its owner and mode, into a new volume.
*   A directory of the host needs `chown 10001:10001` and `chmod 0700`
    before the first start. Under a runtime that maps user ids, such as
    rootless Podman, the owner must be the id that 10001 is mapped to.
    This was not tried.

### Your own configuration

Mount a file over `/etc/openseat/hub.toml`, readable by user 10001 and
writable by root alone: `--volume ./hub.toml:/etc/openseat/hub.toml:ro`.
Keep exactly one backend, of kind `process`, with `data_dir` and `keys_dir`
under `/var/lib/openseat`. Keep credentials out of it: content can read it.
See [docs/configuration.md](../../docs/configuration.md).

## Limits of this way of running

*   **One trust zone.** Everything in the container is one zone. The
    container's own boundary is what protects the host.
*   **No limits between applications.** Every application shares the
    container's memory and processors with the Hub. One application that
    uses all the memory takes the Hub down with it. Give the container a
    limit (`--memory`, `--cpus`, `--pids-limit`) to protect the host.
*   **Nothing survives the Hub.** When the Hub ends, the container ends,
    and every application with it. `openseat-hub check` and `openseat admin
    status` report `survives_hub_restart` as missing, as every other
    protection.
*   **Builds reach the network as the Hub does.** Packages are installed
    with the container's network. No dependency cache is shared.
*   **On Kubernetes**, an application can read whatever the pod can:
    *   The pod's service-account token. Switch off its mounting:
        `automountServiceAccountToken: false` on the pod or its service
        account.
    *   The cloud's instance metadata service, at its link-local address.
        Check that the cluster blocks it for the pod, for example with a
        network policy.
*   **No root, no helper, no `openseat-pam`.** Do not run the image as user
    0 (`--user 0`), and do not mount the root helper's socket
    (`/run/openseat-helper`) or `openseat-pam`'s (`/run/openseat-pam`) into
    it: the Hub's user would lend them to every application.
*   **No secrets, integrations or connections.** A space's secrets,
    integrations and users' connections cannot be tried in the image.
    Every application could read them, so the Hub refuses to store them
    when asked. Sign-in with host accounts (`pam`) is refused as well. A
    volume copied from an installation that holds any of these makes the
    Hub refuse to start.
*   **The `systemd` backend is not available here.** It needs systemd and
    the root helper on a host.

## Platforms

The image is built for x86_64 (`linux/amd64`) only: the release binaries
are. It was built and tested with Docker on x86_64. Podman, aarch64 and
Kubernetes have not been tried.
