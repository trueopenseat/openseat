# Deploying from Git

A space can have a Git source: a repository on GitHub or GitLab, a branch or
tag, and the directory of the project in it. A deployment from the source is
made on request, with the connection of the person who asks, or, when the
space follows the source, whenever the branch moves
([Following a branch](#following-a-branch)).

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
| `ref` | A branch or tag name: letters, digits, `.`, `_`, `-` and `/`. Not beginning with `-` or `refs/`, no `..`, no empty part, no part `.`, and not a commit id. A branch of that name is looked for first, then a tag. |
| `path` | A directory in the repository, `.` for its root (the default). No leading `/`, no `.` or `..` part. It must hold `openseat.toml`. |

## Deploying

```bash
openseat deploy --from-source --space sales
```

The CLI reads the source, shows it and sends it as the source it expects.
It asks you to confirm first only if someone else set the source since you
last deployed from it: it remembers, per profile and space, the source you
last deployed from and who set it when, in `deployed-sources.toml` beside
the CLI's configuration. A source you set yourself is not asked about.
Without a terminal, such a deployment needs `--accept-source`.

In CI and scripts, give the source you expect instead. Nothing is asked,
nothing is remembered, and a source that differs in any part is refused:

```bash
openseat deploy --from-source --space sales \
    --expect-integration github --expect-repository acme/analytics \
    --expect-ref main --expect-path dashboards/sales
```

Passing `--accept-source` in a script turns the check off: whoever can
change the source then chooses what is fetched with the script's account.

The Hub then:

1.  Refuses with `409` `source.changed` if the space's source is not the one
    the request expected: the integration, the repository, the ref and the
    path. Nothing is fetched. A request that names no integration, as an
    older CLI sends, is refused with `400` `request.invalid`: install the
    CLI release that matches the Hub. A deployment without `wait` is refused
    with `409` `deploy.in_progress` before anything is fetched while the
    space has a deployment in progress.
2.  Resolves the ref to a commit through the service's API, with the
    caller's token: branch first, then tag; an annotated tag is followed to
    its commit.
3.  Downloads the archive of that commit, at most `limits.source_download`
    bytes, within `limits.source_download_time` (default 10 minutes) from
    start to end. GitHub's archive is of the whole repository; GitLab is
    asked for `path` only. A redirect is followed only to the template's
    download hosts (`integrations.download_hosts`; for GitLab also the
    server's own host), at most three times, and never with the token: the
    token goes with the first request, to the API host, only; a redirect
    back to the API host gets no token either.
4.  Drops the archive's top-level directory, keeps only `path`, and passes
    the result through the same checks as an uploaded bundle.
5.  Creates the deployment, which records the repository, ref and commit
    in the same write. `openseat versions` and the API's versions show
    them. If the deployment cannot be created, the bundle fetched for it is
    removed.

Steps 1 to 4 happen while the request waits, so their failures are answers
to the request, not failed deployments, and the active version is untouched.
The CLI waits up to 45 minutes for the answer. The fetch works in
`<data_dir>/tmp/source-*`, removed when the request ends, also when the CLI
gives up or its connection drops, and at the next start if the Hub stopped
meanwhile.

| Code | Status | When |
| --- | --- | --- |
| `source.not_set` | 409 | The space has no source. |
| `source.changed` | 409 | The source is not the one expected. |
| `source.connection_missing` | 409 | You have no working connection to the integration. |
| `source.not_found` | 422 | No such branch or tag, no access to the repository, or no such directory. |
| `source.too_large` | 413 | The archive is larger than `limits.source_download`, or the bundle larger than `limits.bundle_size`. |
| `source.rejected` | 422 | An unsafe entry, a link out of the tree, a hard link, a device or other special file, an archive that unpacks to more than four times `limits.source_download`, or no `openseat.toml`. |
| `source.unavailable` | 502 | The service cannot be reached, a redirect was not followed, or the download took longer than `limits.source_download_time`. |
| `deploy.in_progress` | 409 | Without `wait`: the space has a deployment in progress. |
| `request.invalid` | 400 | `from_source` names no `integration` (an older CLI). |

The API: `GET`, `PUT` and `DELETE /api/v1/spaces/{name}/source`, and
`POST /api/v1/spaces/{name}/deployments` with
`{"from_source": {"integration": "...", "repository": "...", "ref": "...",
"path": "..."}}` instead of `bundle_id`.

Events: `source.set`, `source.cleared` and `source.fetched`, each naming the
person.

## Following a branch

A space can follow its source: the Hub looks at the ref every few minutes
and deploys each new commit it points at, with the account of the person
who turned following on. That person is the *source owner*.

```bash
openseat source set --space sales --integration github \
    --repository acme/analytics --ref main --follow
openseat source show --space sales
openseat source unfollow --space sales
```

**Whoever can push to the ref can deploy the space.** A followed deployment
runs what was pushed, as the source owner, with the space's secrets.
Protecting the branch is protecting the space: turn following on only for
a branch whose pushers you would also let deploy, and protect it in the
Git service as you would the space. A branch rewritten to an older commit
(a force push, a revert of the ref) is deployed like any other move.

Turning it on has the rules of setting a source: you are a collaborator of
the space, have a working connection to the integration, and signed in
with `openseat login` within the last 15 minutes. Further:

*   Setting the source without `--follow` turns following off. Whoever sets
    the source with `--follow` becomes the source owner; nobody can become
    the account that polls without naming what is polled.
*   It is refused with `409` `source.follow_disabled` when the operator
    has set `sources.follow = false`.
*   It is refused with `409` `source.follow_owner_integration` when an
    integration is attached to the space as the owner's
    ([hub-socket.md](hub-socket.md)). Attaching one as the owner's to a
    followed space is refused with the same code. A followed deployment is
    put in place by whoever pushed, so it would hand the owner's token to
    every pusher. For the same reason a followed deployment never counts
    as the owner's approval, even when the owner is the source owner.
*   `openseat source unfollow` turns it off. Any collaborator may. The
    stopped reason is then `unfollowed`.

### Polling

The Hub polls each followed source once every `sources.poll_interval`
(default 5 minutes, at least 1 minute), at a moment of the interval that
depends on the space, so that many spaces do not poll at once. A source
whose following was just turned on is polled within one interval. Polling
runs on the Hub that holds the lease `scheduler`.

Before each poll the Hub checks the source owner. Nothing is asked of the
Git service unless all of these hold; otherwise following stops:

| Condition | Otherwise following stops with |
| --- | --- |
| The account is enabled and may deploy to the space: its owner, a collaborator (directly or through a group), or an administrator | `owner_lost_access` |
| It has a connection in state `ok` to the source's integration | `connection_missing` |
| It signed in, in person, within `sources.follow_max_idle` (default 90 days) | `owner_inactive` |

Administrators count as people who may deploy, also on a space where they
have no role. The third condition is for a person who left but whose
account nobody disabled. A sign-in in person is a password or provider
sign-in in the browser, or `openseat login`; a token made with `openseat
tokens create` does not count. Turning following on needs such a sign-in
within 15 minutes, and that sign-in counts as the source owner's last one,
also when it came before the upgrade that brought following.

The owner is checked again when a followed deployment reaches its start
phase: a source owner disabled, removed from the space or otherwise no
longer able to deploy while the commit was fetched and built stops
following there, with the same reasons, and the deployment ends
`cancelled` without changing what the space runs.

The poll asks where the ref points, with the source owner's token, under
the rules of the Hub's calls to services ([integrations.md](integrations.md)):

*   An answer `403` or `429` stops polls with that connection, for every
    space it follows, for as long as `Retry-After` says (in seconds, at
    most a day), or for an hour without it.
*   A service that cannot be reached, does not answer within 30 seconds,
    refuses as above, or says the repository or ref does not exist, is
    asked again at the next poll. After an hour of this, one
    `source.unreachable` event is recorded and following stays on.
*   A token that the service refuses (`401`), or that must be refreshed
    and cannot be, stops following with `connection_missing`.

What polling knows of refusals and failures is kept in memory; a restart
forgets it.

### What a new commit does

When the ref points at a commit that is neither the active version's (if
that came from this source) nor the commit last tried:

1.  If the space has a deployment in progress, nothing happens; the commit
    is looked at again at the next poll, and deployed after it.
2.  The commit is recorded on the source as the one tried, with the
    number of tries.
3.  That commit, by its id, is fetched as in [Deploying](#deploying), with
    the source owner's token, and a deployment is created with the source
    owner as its user and the trigger `follow`. It is created only if the
    source is still followed by the same person with that commit as the
    one tried, and no deployment of the space started meanwhile; if not,
    the try does not count. The fetch runs apart from the polls: at most
    one per space and four at once on the Hub, so a large repository
    holds back no other space. A space whose new commit finds no room is
    polled again a few seconds later.
4.  The deployment proceeds as any other. When it reaches the start phase
    it checks once more that the space still follows the source with that
    commit, and that the source owner may still deploy; if a person rolled
    back, deployed an upload, set the source again or turned following off
    meanwhile, it ends `cancelled` and the space keeps what it has.

`openseat versions` shows each version's commit (`COMMIT`) and whether a
person (`request`) or following (`follow`) made it (`BY`). A deployment from
the source by a person records its commit as the one tried as well, once
the deployment exists, so following does not deploy it again; one that is
refused records nothing.

### When a followed commit fails

| The failure's fault is | Then |
| --- | --- |
| `bundle` or `caller`: the commit cannot be deployed | It is not tried again. A person can, with `openseat deploy --from-source`. |
| `operator` or `hub`: the service, the Hub or the host | It is tried again at the next poll, up to three tries in all. |
| `caller`, with the code `deploy.in_progress`: another deployment or change of the space, or an earlier migration, did not end in time, or there was no free place for the migration | The same as for `operator` or `hub`. |

Either way the event `source.follow_failed` records the commit, the error
and whether it will be tried again. When it will not and mail is on
([mail.md](mail.md)), the source owner gets one mail saying so, unless they
switched mail off or may no longer deploy to the space. A followed
deployment that was cancelled is not tried again and mails nobody. A
followed deployment cut off by a restart of the Hub is a failed try like
any other (`deploy.interrupted`), and a commit whose third try was cut off
before its deployment existed is given up at the next poll, with the
event and the mail. `openseat source show` shows the commit last tried, its
tries, and whether it is given up. The next commit pushed is tried as
usual.

### When following stops

Following is turned off, with the event `source.follow_stopped` and the
reason kept on the source, when:

*   a condition on the source owner fails (`owner_lost_access`,
    `connection_missing`, `owner_inactive`);
*   a person rolls the space back, or deploys an uploaded bundle to it
    (`superseded`). The next push would otherwise undo what they chose.
    `openseat rollback` and the deployment's log say so. A rollback that
    is refused leaves following on;
*   a person runs `openseat source unfollow` (`unfollowed`).

Only setting the source again with `--follow` turns it back on. With
`sources.follow = false` the Hub polls nothing and stops nothing; sources
that were followed stay so, and polling resumes when it is set to `true`
again.

| Code | Status | When |
| --- | --- | --- |
| `source.follow_disabled` | 409 | `sources.follow = false`. |
| `source.follow_owner_integration` | 409 | An integration is attached as the owner's, or following is on when one is attached so. |
| `auth.recent_signin_required` | 403 | Turning following on without a sign-in within 15 minutes. |

The API: `PUT /api/v1/spaces/{name}/source` with `"follow": true`, and
`DELETE /api/v1/spaces/{name}/source/follow`, which answers the source.
The source carries `follow`, `tried_commit`, `tries`, `tried_given_up` and
`stopped_reason`; a deployment and a version carry `trigger`.

Events: `source.follow_failed`, `source.follow_stopped` (with `reason`) and
`source.unreachable`. A followed deployment's events name the source owner,
as does its `source.fetched`.
