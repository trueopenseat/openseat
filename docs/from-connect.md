# Coming from Posit Connect

True Open Seat Hub does the same kind of work as Posit Connect: it hosts data
applications and APIs. This page maps the terms and settings, says what
`openseat init` reads from a project that was published to Connect, and how
Connect's own clients register this Hub once the operator has turned on the
Connect extension.

## What is available today

| Connect content | Content type here | State |
| --- | --- | --- |
| FastAPI (`python-fastapi`) | `fastapi` | available |
| Shiny for Python (`python-shiny`) | `shiny-python` | available |
| Streamlit (`python-streamlit`) | `streamlit` | available |
| Shiny for R (`shiny`) | `shiny-r` | available where the operator has set up R; a bundle's `.Rprofile` is not run |
| Plumber (`api`) | `plumber` | available where the operator has set up R; the documentation pages are not served |
| Anything else: R Markdown, Quarto, Dash, Flask, Bokeh, notebooks, scheduled reports | none | not available |

Read the status in [install.md](./install.md#read-this-first) first. This
release is for evaluation, not for production.

## Terms

| Connect | Here | Notes |
| --- | --- | --- |
| Content item | Space | A space has a unique name, and the name is its address. |
| Content URL, vanity URL | The space's address, `<name>.<content domain>` | Each space has a host name of its own. There are no paths under the Hub's host and no vanity URLs. |
| Bundle | Bundle | An archive of the source files with the project file. |
| `manifest.json` | `openseat.toml`, the project file | Written once by `openseat init` and kept with the source. It does not list files or packages. |
| Deployment, bundle activation | Deployment, version | A deployment that succeeds makes a version. `openseat rollback` activates an earlier one. |
| App mode | Content type | Always stated in the project file. |
| Process | Instance | One running process of a version. |
| Publisher, viewer, administrator | The roles `publisher`, `viewer`, `admin` | Six roles are seeded and map as before. An administrator may change what `publisher` and `viewer` (and `collaborator`) hold and add more roles, which Connect cannot. Connect's user API has three names only: an account is `administrator` when it holds `admin`, `publisher` when it may create spaces, and `viewer` otherwise, whatever the name of its role here. |
| A person owns each content item | An account or a [galaxy](./galaxies.md) owns a space | A galaxy is a team that owns spaces. Connect has nothing like it: see [Spaces of a galaxy](#spaces-of-a-galaxy). |
| Collaborator, owner, viewer of a content item | The space roles `collaborator`, `owner`, `viewer` | Set with `openseat access grant`. These too are seeded and map as before. |
| Access: "Anyone - no login required", "All users - login required", "Specific users or groups" | Visibility `public`, `all_users`, `private` with rules | Set with `openseat access visibility` and `openseat access grant`. |
| API key | Token | Created with `openseat tokens create`. A token has scopes and expires. For Connect's clients, a token of Connect's form (below). |
| Environment variables (the "Vars" pane) | `[launch] env` for plain values, `openseat secrets set` for secrets | |
| Server administrator, the person who edits `rstudio-connect.gcfg` | Operator, who edits `hub.toml` | |
| `rsconnect deploy`, `rsconnect::deployApp()` | `openseat deploy` | |

## Runtime settings

Connect's runtime settings of a content item map to space settings in
`[capacity]`.

| Connect | Here | Notes |
| --- | --- | --- |
| Min processes | `min_instances` | Default `0`: a space scales to zero. |
| Max processes | `max_instances` | Default `3`. |
| Max connections per process | `slots_per_instance` | For a session type, one slot is one browser session, not one connection. For `fastapi`, one slot is one request in flight. The default comes from the content type. |
| Load factor | `spare_slots` and `assignment` | There is no load factor. `spare_slots` keeps a number of free slots ready. `assignment` is `pack` or `spread`. |
| Idle timeout per process | `idle_timeout` | Default `"5m"`. |
| Initial timeout | `startup_timeout` | Default `"2m"`. |
| Connection timeout, read timeout | `session_idle_timeout`, `request_timeout` | Not the same measures. A session ends after `session_idle_timeout` without a request. |

See [project-file.md](./project-file.md) for every setting.

## What differs in how a project is built

*   **A lockfile is required.** Connect installs Python packages from
    `requirements.txt`. Here a Python project needs `uv.lock` or
    `pylock.toml`. `openseat init` offers to write `pylock.toml` from
    `requirements.txt` with uv.
*   **The server's Python is the operator's list.** A deployment uses one of
    the interpreters in `hub.toml`. The Hub does not download interpreters.
*   **`uvicorn` must be in the lockfile** for `fastapi` and `shiny-python`.
    The Hub starts the application with the uvicorn of its environment.
*   **Reserved variable names.** A space may not set a variable whose name
    begins with `CONNECT_` or `OPENSEAT_`. The Hub does not set Connect's
    variables such as `CONNECT_SERVER` or `CONNECT_API_KEY`. An application
    that reads them must be changed.
*   **Who the viewer is.** Connect sends `RStudio-Connect-Credentials` or
    gives a session object. Here each request carries `X-Openseat-User` and
    `X-Openseat-Groups`. A space with `[compat] connect_identity = true` in
    its project file also gets `RStudio-Connect-Credentials:
    {"user": "<name>", "groups": [...]}` for a signed-in viewer, and none
    for an anonymous one; a space published through Connect's clients has
    it on. The same value comes in `Shiny-Server-Credentials`, from which
    Shiny for R fills `session$user` and `session$groups`, as on Connect.
    Both come only where the Hub's own identity headers do (`identity =
    "header"`, the default). A client never sets either header itself: the
    Hub removes them from every request. Names beyond ASCII arrive as JSON
    escapes (`\u00e9`), which a JSON reader decodes.

## What `openseat init` reads

`init` looks at these files in the project directory. It changes none of
them.

| File | What is read | What it sets |
| --- | --- | --- |
| `manifest.json` | Only a manifest with `metadata.appmode`, which is what Connect's publishing tools write. `metadata.appmode`, `metadata.entrypoint`, `python.version`, `platform`. | The content type, by the table below. The entrypoint. `python`, as major and minor version. `r`, from `platform`. |
| `renv.lock` | `R.Version` | `r`, as major and minor version. It replaces the value from `manifest.json`. |
| `.python-version` | The version | `python`, as major and minor version. It replaces the value from `manifest.json`. |
| `requirements.txt` | The package names | The content type, when no manifest named one: `streamlit` if the `streamlit` package is listed, else `shiny-python` for `shiny`, else `fastapi` for `fastapi`. |

App modes that are recognised:

| `metadata.appmode` | Content type |
| --- | --- |
| `python-fastapi` | `fastapi` |
| `python-shiny` | `shiny-python` |
| `python-streamlit` | `streamlit` |
| `shiny` | `shiny-r` |
| `api` | `plumber` |
| `quarto-static` | `quarto` |
| `rmd-static` | `rmarkdown` |
| `static` | `static` |

Any other app mode is noted and gives no type.

How these are used:

*   When the client is signed in, the server's detection decides the type.
    The files above decide only when several types fit equally well, or when
    the server finds none.
*   When the server cannot be asked, the type from these files is used, and
    `init` says so.
*   The entrypoint from a manifest is rewritten for the type. For `fastapi`
    and `shiny-python`, `app.py` or `app` becomes `app:app`. For `streamlit`
    it stays a file name. Without a manifest, `init` looks for `main.py` or
    `app.py` (for `streamlit`: `app.py`, `streamlit_app.py`, `main.py`).
*   A value with unusual characters is not written; the type's default then
    applies.

`init` does not read the list of files, the package list or the checksums of
a manifest, and it does not read Connect's server-side settings. Set
capacity and access again with `openseat settings` and `openseat access`.

## Steps for one project

In the project directory, signed in with `openseat login`:

```bash
openseat init
```

Check the `openseat.toml` that was written. If there was only a
`requirements.txt`, make sure a lockfile now exists. Then:

```bash
openseat deploy
```

`manifest.json` may stay in the directory. It is uploaded with the bundle
and is not used by the Hub.

## Publishing with Connect's clients

The operator turns the Connect extension on in `hub.toml`
(`[extensions.connect] enabled = true`, see
[configuration.md](./configuration.md#extensionsconnect)). The Hub then
answers a part of Connect's API under `/__api__` on its own host, so that
RStudio, Positron or VS Code with Posit Publisher, and `rsconnect-python`
can register it as a Connect server.

A Connect token's scopes are `deploy`, or `read` with one
`deploy:<space>`. The Hub's finer token scopes
([cli.md](./cli.md#openseat-tokens)) do not change them.

**What works in this release:** registering the server and checking the
key; creating, finding and retitling content items, and setting their
environment variables; uploading a bundle, deploying it, and following
the deployment's log in the client until it ends, for the application
modes `python-fastapi`, `python-shiny`, `python-streamlit`, `shiny` and
`api`, and the document modes `quarto-static`, `rmd-static` and `static`.
Every other mode (among them `jupyter-static`, `jupyter-voila`,
`rmd-shiny`, `quarto-shiny`, `python-dash`, `python-bokeh`,
`python-gradio` and `tensorflow-saved-model`) fails at once with
`connect.mode_unsupported`, which lists the modes that work; the empty
space the client created is removed a day later.

**Documents.** The three document modes become the Hub's job types:

| App mode | Content type | Type settings |
| --- | --- | --- |
| `quarto-static` | `quarto` | `input`: `metadata.primary_rmd` (R's client sends it); else `metadata.entrypoint` when it names a `.qmd`, `.Rmd` or `.ipynb` file (Publisher); else the only `.qmd` or `.Rmd` file the manifest lists (`rsconnect-python` names none); else, with a `_quarto.yml`, the whole project |
| `rmd-static` | `rmarkdown` | `input`: `metadata.primary_rmd`, else `metadata.entrypoint` |
| `static` | `static` | `directory`: the directory of `metadata.primary_html` (else of `metadata.entrypoint`); `index`: that file's name |

*   A document is rendered by its deployment, as one deployed with
    `openseat deploy` is ([jobs.md](./jobs.md)): the operator must list
    Quarto or pandoc as a tool, and the space serves the rendered files.
    An R document gets the `renv.lock` of the bundle, or one written from
    the manifest's packages, as an R application does; a Python Quarto
    document gets a `pylock.toml` chosen from its `requirements.txt`. The
    `quarto` type needs `knitr` and `rmarkdown` for R, and `ipykernel`
    (which `jupyter` brings) for Python; a document that lacks them fails
    in the `plan` phase and says which.
*   Every path the manifest names is checked as an application's is: a
    relative path inside the bundle, without `..`, not beginning with `-`,
    naming a file the bundle holds, of letters, digits and `._-/` only.
    Anything else is `connect.manifest_invalid` with the field's name. A
    manifest that names no document (or, for `static`, no page) is refused
    the same way.
*   Finished HTML needs no interpreter: the R or Python version and the
    packages of its manifest are not used, and the log says so. When the
    page is at the top of the bundle, everything in the bundle is served,
    `manifest.json` and the generated `openseat.toml` included; neither
    holds a secret. When it is in a directory, only that directory is
    served, and the log counts the files outside it.
*   What the manifest asks for and the Hub does not do (a Quarto version
    other than the operator's, parameters, a content category) is logged
    and otherwise ignored.
*   The Hub does not read a document's own parameters. They are declared
    in `[params]` of the project file and deployed with the Hub's CLI
    ([project-file.md](./project-file.md#params)). A bundle published
    with Connect's clients keeps the declarations of the space's active
    version. If its type takes no parameters while the active version
    declares some, every publish fails with `params.invalid`. A
    deployment with the CLI whose project file has no `[params]` clears
    the declarations, and the publish then succeeds.
*   Variants are declared in `[variants.<name>]` of the project file and
    deployed with the Hub's CLI too ([reports.md](./reports.md)). A
    publish from Connect's clients keeps the space's settings, and with
    them its variants: each is still served at its address, and is
    rendered again with its values under the new version. Connect's
    `variants` and `schedules` endpoints stay unanswered (`501`).

The extension is an optional part of the Hub, off by default; a Hub
built without it (the Cargo feature `connect`) refuses to start with it
turned on ([configuration.md](./configuration.md#extensionsconnect)).

**A Python bundle without a lockfile.** Connect's clients send
`requirements.txt`, not a lockfile. When such a bundle is deployed, the
Hub chooses the package versions in its `convert` phase: `uv pip compile`
runs in the sandbox of a build, with its network rule, limits and time
limit, and the operator's package index, and writes `pylock.toml` into the
converted bundle. Nothing of the bundle's own code runs; a package that
has only a source archive is built in that sandbox to read its metadata,
as the build that installs it would. The package file may hold
only requirement lines such as `fastapi==0.115.0` and comments, in ASCII
outside the comments: an option line (`-r`, `-e`, `--index-url` and the
rest), an option on a line, a path, an address or a version-control
reference is refused with `connect.requirements_unsupported` and the
line. Hashes (`--hash`, as `pip-compile --generate-hashes` writes them)
are refused too: the Hub pins every package's hash itself in the
lockfile it makes. Connect supplies the server of FastAPI and Shiny for
Python applications itself, so their package files often lack
`uvicorn`, which the Hub's `fastapi` and `shiny-python` types need: the
Hub then adds `uvicorn`, unpinned, to the packages it chooses versions
for, says so in the log, and keeps the package file as it came. The
deployment's log says that the versions were chosen that day and lists
them; a failure is `connect.resolve_failed` with uv's message. When the
package file and the Python version are those the space's active
version's `pylock.toml` was chosen for by the Hub, that lockfile is used
again; change the package file, by a comment if nothing else, to have
versions chosen anew. The Hub knows its own lockfile by a first line it
writes into it; a lockfile written by hand into an ordinary bundle is used
this way only if it carries that line, which only someone who may deploy
to the space can arrange. A `uv.lock` or `pylock.toml` inside the bundle
is not kept.

Unpinned packages get the newest releases, and those do not always work
together. In December 2026, for example, FastAPI 0.165 and
opentelemetry-api 1.46.0 failed every request (`TypeError: get_logger()
takes 1 positional argument`), so a bundle that listed `fastapi` alone
never became ready; `opentelemetry-api==1.45.2` in the package file fixed
it. When a converted bundle fails to start, the error the client shows
says to pin the versions the application last ran with
(`name==version`).

### A token for Connect's clients

Connect's clients send their API key as `Authorization: Key <key>`, and
some check that it looks like Connect's: 32 letters and digits. The Hub's
own tokens start with `ost_`, so Connect's clients need a token of the
second form. Make one on your account page (`/auth/account`, "Tokens for
Posit Connect's clients"), or with the CLI:

```bash
openseat login
openseat tokens create --connect --label rstudio-laptop
```

| | |
| --- | --- |
| Scopes | `deploy` by default; or `read` and `deploy:<space>` with `--space <name>` or the page's space field. Nothing else. |
| Expiry | 90 days by default; at most the operator's `auth.token_max_lifetime`, a year by default. The account page offers 30, 90 and 365 days within that maximum, and the maximum itself. |
| Made by | Its user only, after a sign-in within the last 15 minutes: `openseat login` for the CLI, a sign-in in the browser for the page. An account linked to an OpenID Connect provider signs in again there, and the provider is asked to ask for the password again (`prompt=login`, `max_age=0`). |
| Works | Only under `/__api__`, and only while the extension is on. Anywhere else, at `/api/v1`, on the Hub's pages or at a space, it is refused with `401 auth.invalid_credentials`. |
| Revoked | `openseat tokens revoke <id>`, or the Revoke button on the account page. |
| Shown | Once, when it is made. |

A token never reaches a space's application. The Hub removes every
`Authorization` header of a request to a space when any piece of one of
them, split at spaces, tabs, commas and the marks `" = ; :`, begins with `ost_` or `osc_` or is
32 letters and digits, whatever the scheme (`Key`, `Bearer`, `Basic` or
none). An application whose own credentials are 32 letters and digits, sent
as `Bearer` or `Basic`, loses them too: a Connect-form key reaching
application code would be worse. Credentials of any other shape pass on.
Its callers can send their Hub token in `X-OpenSeat-Auth` instead, or the
space can set `[session] pass_authorization`; in both cases a token the Hub
issued is still removed. See
[content-types.md](./content-types.md#calling-a-space-with-a-token).

A scanner of leaked secrets that looks for `ost_` does not find a token of
this form. It can do little: through the extension it reads your account
and deploys, nothing else; it cannot make tokens, change access, start
runs or administer.

### Registering

In R:

```r
rsconnect::addServer("https://hub.example.com", name = "hub")
rsconnect::connectApiUser(server = "hub", apiKey = "<the token>")
```

In Positron or VS Code, add a credential in Posit Publisher with the Hub's
address and the token as its API key. With `rsconnect-python`:

```bash
rsconnect add --server https://hub.example.com --name hub --api-key <the token>
```

RStudio's own sign-in dialog ("Posit Connect" in "Publishing Accounts")
does not work: it asks for a token of RStudio's own flow, which this Hub
does not make. It answers with the steps above. A browser's sign-in
session is never read under `/__api__`.

### Publishing, step by step

The Hub converts what the client uploads into a bundle of its own in the
deployment's first phase, `convert`: it writes the project file (with
`[compat] connect_identity = true`), an `renv.lock` from the manifest's
package list for R when the bundle has none, and a `pylock.toml` chosen
from `requirements.txt` for Python. Then it builds, starts and activates
the version as `openseat deploy` would. The space keeps its settings from
one publish to the next: settings changed with `openseat settings` stay.

**`rsconnect-python`** (1.28.1 or later):

```bash
rsconnect add --server https://hub.example.com --name hub --api-key <the token>
rsconnect deploy fastapi -n hub --title sales-api ./sales-api
```

The client prints the Hub's deployment log, then the content's address
(`Direct content URL`) and the space's page on the Hub (`Dashboard content
URL`). Deploying again from the same directory reaches the same space.
`--new` makes another content item. Do not use `--draft` or `--metadata`,
and do not set `CONNECT_SERVER_VERSION`: the Hub keeps no drafts and takes
the bundle only as a plain archive, and says so (`400`
`connect.draft_unsupported`, `connect.upload_unsupported`).

**R `rsconnect`** (1.8.0 or later), in the R console:

```r
rsconnect::addServer("https://hub.example.com", name = "hub")
rsconnect::connectApiUser(server = "hub", apiKey = "<the token>")
rsconnect::deployApp("path/to/app", server = "hub")
```

RStudio's Publish button lists the account once these two commands have
run, and publishes the same way. A bundle without `renv.lock` gets one
written from its manifest; the Hub restores the packages from the
operator's repository (`repositories.r`), not from the addresses in the
manifest.

**Posit Publisher** (Positron, VS Code): add a credential with the Hub's
address, choose "API Key", paste the token, and deploy. Publisher's
requests were read from its source; they have not been run against the
Hub yet.

**While it runs.** The client polls the deployment and shows its lines:
first `Deploying to space <name>`, then the conversion's lines, then each
phase (`[convert] started`, `[plan] done in 0.4 s`, ...) with the lines
of the build. At the end it shows the version, the address and the page,
or the error as `<code>: <message>` and the page's log. The same log is on
the space's page on the Hub (`/auth/spaces/<id>/logs`), and the events
of the deployment in `openseat events`.

**What does not work:**

*   Drafts, and the multipart upload with Git metadata (above).
*   The legacy upload and deploy of clients older than `rsconnect-python`
    1.28.1 and `rsconnect` 1.8.0: `501` naming those versions.
*   Listing or downloading bundles (`GET .../bundles`,
    `.../bundles/{id}/download`): `501`.
*   Deploying a bundle other than the last one you uploaded to that
    content, or one uploaded more than an hour ago: `404`; upload again.
*   Connect's variables (`CONNECT_SERVER`, `CONNECT_API_KEY`,
    `CONNECT_CONTENT_GUID`, `POSIT_PRODUCT`, `RSTUDIO_PRODUCT`) are not set
    in the application's environment.
*   Links an application builds from Connect's path layout
    (`/content/<guid>/`): the space has an address of its own.

### What is answered

| Request | Answer |
| --- | --- |
| `GET /__api__/server_settings` | The same with a key and without: a Connect version of `2025.05.0`. |
| `GET /__api__/v1/user`, `/__api__/users/current`, `/__api__/me` | Your account. `users/current` and `me` give your account's number as `id`; it never changes. |
| `GET /__api__/server_settings/applications`, `/scheduler`, `/v1/server_settings/python`, `/r`, `/quarto`, `/v1/oauth/integrations` | What Publisher reads before a deployment: fixed values, and the operator's interpreters. |
| `GET /__api__/v1/server_settings/nodejs` | `404` in Connect's form (code `4`): the Hub runs no Node.js content, and Publisher takes only this answer for that. |
| `POST /__api__/v1/content` | A new content item: a space without a type until its first deployment. |
| `GET /__api__/v1/content/{guid}`, `GET /__api__/v1/content?name=<name>` | Your content items. Only spaces made through these clients are content items; a space made with `openseat` is not. |
| `PATCH /__api__/v1/content/{guid}` | Changes the title only. |
| `GET`, `PATCH /__api__/v1/content/{guid}/environment` | The names of the space's secrets; a variable set here is a secret of the space. Values are never shown. |
| `GET /__api__/applications`, `/__api__/applications/{id}` | R's lookups of your content by name and by number. |
| `POST /__api__/v1/content/{guid}/bundles` | The archive, held for a deployment: `{"id", "content_guid", "size", "created_time"}`. |
| `POST /__api__/v1/content/{guid}/deploy` | `202` `{"task_id"}`: a deployment that keeps the space's settings. |
| `GET /__api__/v1/tasks/{id}` | The deployment's log as lines, from `first`; `wait` holds the answer up to 20 seconds for a new line. |
| `GET /content/{guid}/` on the Hub's address | The check the clients make after a deployment: `200` when the space serves a version, `404` otherwise. Without a key, a redirect to the space's page on the Hub. |
| `DELETE /__api__/v1/content/{guid}` | `501`: delete with `openseat delete`. |
| `POST /__api__/tokens` | `501`, with the steps to register a token. |
| Anything else | `501` in Connect's form, naming the request. |

### Names of content

A content item keeps the name the client sent; its space gets a name made
from it once, and never renamed: lower case, any other character a hyphen,
`c-` in front of a leading digit, at most 50 characters. If a space of that
name exists, `-2` to `-9` are tried, then a hyphen and six random
characters. Posit Publisher sends an empty name; such a name, or one
that is reserved or holds no letter or digit, gives a name `content-` and
six random characters. The space's name is in its page and in
`openseat status`; publish again through the same client and it reaches
the same space.

### Spaces of a galaxy

Connect's clients do not know [galaxies](./galaxies.md):

*   They create content as spaces of the account whose key they use, never in
    a galaxy. Publish once, and move the space with `openseat spaces move
    <space> --to-galaxy <galaxy>`.
*   After the move, a client that names the content by its GUID still reaches
    the space, for whoever may deploy to it. The lookups by name, by number
    and of the whole list (`v1/content?name=`, `/applications`) find only what
    the account itself owns, so they no longer show the space, and a client
    that uses them makes another one. Look at the space name that the client
    prints, or publish with `openseat deploy`.
*   In the answers `owner_guid` and `owner_username` are empty for a galaxy's
    space.
*   The name that the client gave is unique for each owner, and a galaxy is one
    owner. A space cannot move to an owner that has another space of the same
    client name (`space.external_name_taken`).

### Tokens for one space

A token for one space (`--space <name>`) creates content only when the
name made is exactly that space's name, and changes nothing else.

Variables given to a client (`-E NAME=value` in `rsconnect-python`,
`envVars` in R, Publisher's environment) become secrets of the space.
Names beginning with `CONNECT_` or `OPENSEAT_` are refused.

A key that is missing, wrong, revoked or expired gets the same `401`, and
a thing that does not exist or that you may not see gets the same `404`.
The Hub counts the requests by route in the metric
`openseat.connect.requests`, and records each request the extension makes
of the Hub's API for a known caller, or that the Hub refuses to the
extension, in the event `extension.request`, with the token's id and your
address. A wrong, revoked or expired key is counted in the metric only.
