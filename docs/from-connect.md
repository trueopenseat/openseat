# Coming from Posit Connect

True Open Seat Hub does the same kind of work as Posit Connect: it hosts data
applications and APIs. It is not compatible with Connect's bundles, its API
or `rsconnect`. This page maps the terms and settings, and says what
`openseat init` reads from a project that was published to Connect.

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
| Publisher, viewer, administrator | The roles `publisher`, `viewer`, `admin` | |
| Collaborator, owner, viewer of a content item | The space roles `collaborator`, `owner`, `viewer` | Set with `openseat access grant`. |
| Access: "Anyone - no login required", "All users - login required", "Specific users or groups" | Visibility `public`, `all_users`, `private` with rules | Set with `openseat access visibility` and `openseat access grant`. |
| API key | Token | Created with `openseat tokens create`. A token has scopes and expires. |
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
    `X-Openseat-Groups`.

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
