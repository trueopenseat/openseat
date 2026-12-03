# Deploying from Git

A space can have a Git source: a repository on GitHub or GitLab, a branch or
tag, and the directory of the project in it. A deployment from the source is
made on request, with the connection of the person who asks; nothing is
deployed when a branch moves.

## Setting the source

You need a connection to a `github` or `gitlab` integration
([integrations.md](integrations.md)), to be a collaborator of the space, and
a sign-in with `openseat login` within the last 15 minutes. A token made with
`openseat tokens create` is refused with `auth.recent_signin_required`: an
automation token can deploy from the source but not change it.

```bash
openseat source set --space sales --integration github \
    --repository acme/analytics --ref main --path dashboards/sales
openseat source show --space sales
openseat source clear --space sales
```

| Part | Rule |
| --- | --- |
| `repository` | GitHub: `owner/name`. GitLab: `group/project`, with any subgroups. Letters, digits, `.`, `_` and `-` in each part. |
| `ref` | A branch or tag name: letters, digits, `.`, `_`, `-` and `/`. Not beginning with `-` or `refs/`, no `..`, no empty part, and not a commit id. A branch of that name is looked for first, then a tag. |
| `path` | A directory in the repository, `.` for its root (the default). No leading `/`, no `.` or `..` part. It must hold `openseat.toml`. |

## Deploying

```bash
openseat deploy --from-source --space sales
```

The CLI shows the source and asks before it deploys. In a script, give
`--accept-source`, or better the source you expect:

```bash
openseat deploy --from-source --space sales \
    --expect-repository acme/analytics --expect-ref main \
    --expect-path dashboards/sales
```

The Hub then:

1.  Refuses with `409` `source.changed` if the space's source is not the one
    the request expected. Nothing is fetched.
2.  Resolves the ref to a commit through the service's API, with the
    caller's token: branch first, then tag; an annotated tag is followed to
    its commit.
3.  Downloads the archive of that commit, at most `limits.source_download`
    bytes. GitHub's archive is of the whole repository; GitLab is asked for
    `path` only. A redirect is followed only to the template's download
    hosts (`integrations.download_hosts`; for GitLab also the server's own
    host), at most three times, and never with the token: the token goes
    only to the API host.
4.  Drops the archive's top-level directory, keeps only `path`, and passes
    the result through the same checks as an uploaded bundle.
5.  Creates the deployment, which records the repository, ref and commit.
    `openseat versions` and the API's versions show them.

Steps 1 to 4 happen while the request waits, so their failures are answers
to the request, not failed deployments, and the active version is untouched:

| Code | Status | When |
| --- | --- | --- |
| `source.not_set` | 409 | The space has no source. |
| `source.changed` | 409 | The source is not the one expected. |
| `source.connection_missing` | 409 | You have no working connection to the integration. |
| `source.not_found` | 422 | No such branch or tag, no access to the repository, or no such directory. |
| `source.too_large` | 413 | The archive is larger than `limits.source_download`, or the bundle larger than `limits.bundle_size`. |
| `source.rejected` | 422 | An unsafe entry, a link out of the tree, an archive that unpacks to more than four times `limits.source_download`, or no `openseat.toml`. |
| `source.unavailable` | 502 | The service cannot be reached, or a redirect was not followed. |

The API: `GET`, `PUT` and `DELETE /api/v1/spaces/{name}/source`, and
`POST /api/v1/spaces/{name}/deployments` with
`{"from_source": {"repository": "...", "ref": "...", "path": "..."}}` instead
of `bundle_id`.

Events: `source.set`, `source.cleared` and `source.fetched`, each naming the
person.
