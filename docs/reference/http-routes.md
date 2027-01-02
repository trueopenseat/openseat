# HTTP routes

This page is generated from `ROUTES` in `crates/openseat-types/src/api/mod.rs` by the test `the_http_routes_page_is_current` in `crates/openseat-types/tests/reference.rs`. Do not edit it. To refresh it, run `OPENSEAT_UPDATE_DOCS=1 cargo test -p openseat-types --test reference` and commit the file.

Every path begins with `/api/v1`. A route that needs `If-Match` takes the expected revision of the resource in that header.

## meta

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/meta` |  |

## auth

| Method | Path | If-Match |
| --- | --- | --- |
| POST | `/api/v1/auth/token` |  |
| POST | `/api/v1/auth/password` |  |
| POST | `/api/v1/auth/dashboard-token` |  |
| POST | `/api/v1/auth/dashboard-token/renew` |  |
| POST | `/api/v1/auth/device` |  |
| POST | `/api/v1/auth/device/token` |  |

## reviews

| Method | Path | If-Match |
| --- | --- | --- |
| POST | `/api/v1/reviews` |  |
| GET | `/api/v1/reviews/{id}` |  |

## users

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/users/me` |  |
| GET | `/api/v1/users` |  |
| POST | `/api/v1/users` |  |
| GET | `/api/v1/users/{name}` |  |
| PATCH | `/api/v1/users/{name}` | yes |
| DELETE | `/api/v1/users/{name}` |  |
| GET | `/api/v1/users/{name}/identities` |  |
| POST | `/api/v1/users/{name}/identities` |  |
| DELETE | `/api/v1/users/{name}/identities/{id}` |  |
| GET | `/api/v1/users/me/connections` |  |
| DELETE | `/api/v1/users/me/connections/{integration}` |  |
| DELETE | `/api/v1/users/{name}/connections/{integration}` |  |
| PUT | `/api/v1/users/me/mail` |  |
| GET | `/api/v1/users/me/grants` |  |
| DELETE | `/api/v1/users/me/grants/{id}` |  |

## spaces

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/spaces` |  |
| POST | `/api/v1/spaces` |  |
| GET | `/api/v1/spaces/{name}` |  |
| PATCH | `/api/v1/spaces/{name}` | yes |
| DELETE | `/api/v1/spaces/{name}` |  |
| POST | `/api/v1/spaces/{name}/bundles` |  |
| POST | `/api/v1/spaces/{name}/deployments` |  |
| GET | `/api/v1/spaces/{name}/deployments` |  |
| GET | `/api/v1/spaces/{name}/versions` |  |
| POST | `/api/v1/spaces/{name}/versions/{number}/activate` |  |
| POST | `/api/v1/spaces/{name}/runs` |  |
| GET | `/api/v1/spaces/{name}/runs` |  |
| GET | `/api/v1/spaces/{name}/outputs` |  |
| GET | `/api/v1/spaces/{name}/instances` |  |
| POST | `/api/v1/spaces/{name}/restart` |  |
| POST | `/api/v1/spaces/{name}/cache/clear` |  |
| GET | `/api/v1/spaces/{name}/logs` |  |
| GET | `/api/v1/spaces/{name}/events` |  |
| GET | `/api/v1/spaces/{name}/access` |  |
| PUT | `/api/v1/spaces/{name}/access` | yes |
| GET | `/api/v1/spaces/{name}/secrets` |  |
| PUT | `/api/v1/spaces/{name}/secrets/{secret}` |  |
| DELETE | `/api/v1/spaces/{name}/secrets/{secret}` |  |
| GET | `/api/v1/spaces/{name}/addresses` |  |
| POST | `/api/v1/spaces/{name}/addresses` |  |
| DELETE | `/api/v1/spaces/{name}/addresses/{value}` |  |
| POST | `/api/v1/spaces/{name}/addresses/{value}/primary` |  |
| GET | `/api/v1/spaces/{name}/source` |  |
| PUT | `/api/v1/spaces/{name}/source` |  |
| DELETE | `/api/v1/spaces/{name}/source` |  |
| GET | `/api/v1/spaces/{name}/schedule` |  |
| PUT | `/api/v1/spaces/{name}/schedule` |  |
| DELETE | `/api/v1/spaces/{name}/schedule` |  |
| POST | `/api/v1/spaces/{name}/schedule/pause` |  |
| POST | `/api/v1/spaces/{name}/schedule/resume` |  |
| GET | `/api/v1/spaces/{name}/mail` |  |
| PUT | `/api/v1/spaces/{name}/mail` | yes |
| PUT | `/api/v1/spaces/{name}/secrets` |  |
| POST | `/api/v1/spaces/{name}/foreign-bundles` |  |
| GET | `/api/v1/spaces/{name}/params` |  |
| GET | `/api/v1/spaces/{name}/variants` |  |
| DELETE | `/api/v1/spaces/{name}/source/follow` |  |
| GET | `/api/v1/spaces/{name}/integrations` |  |
| PUT | `/api/v1/spaces/{name}/integrations/{integration}` |  |
| DELETE | `/api/v1/spaces/{name}/integrations/{integration}` |  |
| POST | `/api/v1/spaces/{name}/owner-approval` |  |
| GET | `/api/v1/spaces/{name}/notify` |  |
| PUT | `/api/v1/spaces/{name}/notify` | yes |
| POST | `/api/v1/spaces/{name}/notify/rotate` |  |
| POST | `/api/v1/spaces/{name}/notify/test` |  |
| DELETE | `/api/v1/spaces/{name}/notify` |  |
| POST | `/api/v1/spaces/{name}/accept` |  |
| POST | `/api/v1/spaces/{name}/decline` |  |

## deployments

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/deployments/{id}` |  |
| POST | `/api/v1/deployments/{id}/cancel` |  |
| GET | `/api/v1/deployments/{id}/log` |  |

## runs

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/runs/{id}` |  |
| POST | `/api/v1/runs/{id}/cancel` |  |
| GET | `/api/v1/runs/{id}/log` |  |

## changes

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/changes/{id}` |  |

## events

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/events` |  |

## content-types

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/content-types` |  |
| POST | `/api/v1/content-types/detect` |  |
| POST | `/api/v1/content-types/check` |  |
| POST | `/api/v1/content-types/reload` |  |

## groups

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/groups` |  |
| POST | `/api/v1/groups` |  |
| GET | `/api/v1/groups/{name}` |  |
| PUT | `/api/v1/groups/{name}` | yes |
| DELETE | `/api/v1/groups/{name}` |  |

## permissions

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/permissions` |  |

## roles

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/roles` |  |
| GET | `/api/v1/roles/{kind}/{name}` |  |
| POST | `/api/v1/roles` |  |
| PATCH | `/api/v1/roles/{kind}/{name}` | yes |
| DELETE | `/api/v1/roles/{kind}/{name}` |  |

## tokens

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/tokens` |  |
| GET | `/api/v1/tokens/{id}` |  |
| POST | `/api/v1/tokens` |  |
| DELETE | `/api/v1/tokens/{id}` |  |

## admin

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/admin/status` |  |
| GET | `/api/v1/admin/binaries` |  |
| POST | `/api/v1/admin/mail/test` |  |
| GET | `/api/v1/admin/backends` |  |
| POST | `/api/v1/admin/backends/{name}/state` |  |
| POST | `/api/v1/admin/rebuilds` |  |
| GET | `/api/v1/admin/rebuilds/{id}` |  |
| POST | `/api/v1/admin/rebuilds/{id}/cancel` |  |
| GET | `/api/v1/admin/images` |  |
| GET | `/api/v1/admin/nodes` |  |
| GET | `/api/v1/admin/nodes/confirmation` |  |
| POST | `/api/v1/admin/nodes/confirmation` |  |
| POST | `/api/v1/admin/nodes/{name}/drain` |  |

## integrations

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/integrations` |  |
| POST | `/api/v1/integrations` |  |
| GET | `/api/v1/integrations/{name}` |  |
| PATCH | `/api/v1/integrations/{name}` |  |
| DELETE | `/api/v1/integrations/{name}` |  |

## integration-discovery

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/integration-discovery` |  |

## interpreters

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/interpreters` |  |

## galaxies

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/galaxies` |  |
| POST | `/api/v1/galaxies` |  |
| GET | `/api/v1/galaxies/{galaxy}` |  |
| PATCH | `/api/v1/galaxies/{galaxy}` | yes |
| DELETE | `/api/v1/galaxies/{galaxy}` | yes |
| GET | `/api/v1/galaxies/{galaxy}/members` |  |
| PUT | `/api/v1/galaxies/{galaxy}/members/{kind}/{name}` | yes |
| DELETE | `/api/v1/galaxies/{galaxy}/members/{kind}/{name}` | yes |
| GET | `/api/v1/galaxies/{galaxy}/events` |  |
| PUT | `/api/v1/galaxies/{galaxy}/bounds` | yes |
| GET | `/api/v1/galaxies/{galaxy}/spaces` |  |
| POST | `/api/v1/galaxies/{galaxy}/spaces` |  |
| POST | `/api/v1/galaxies/{galaxy}/spaces/{space}/adopt` |  |
| PUT | `/api/v1/galaxies/{galaxy}/spaces/{space}/offer` |  |
| DELETE | `/api/v1/galaxies/{galaxy}/spaces/{space}/offer` |  |
| GET | `/api/v1/galaxies/{galaxy}/offers` |  |
| GET | `/api/v1/galaxies/{galaxy}/volumes` |  |
| GET | `/api/v1/galaxies/{galaxy}/volumes/{volume}` |  |
| POST | `/api/v1/galaxies/{galaxy}/volumes` |  |
| PATCH | `/api/v1/galaxies/{galaxy}/volumes/{volume}` | yes |
| DELETE | `/api/v1/galaxies/{galaxy}/volumes/{volume}` | yes |
| POST | `/api/v1/galaxies/{galaxy}/volumes/{volume}/restore` |  |
| PUT | `/api/v1/galaxies/{galaxy}/volumes/{volume}/mounts/{space}` |  |
| DELETE | `/api/v1/galaxies/{galaxy}/volumes/{volume}/mounts/{space}` |  |

## offers

| Method | Path | If-Match |
| --- | --- | --- |
| GET | `/api/v1/offers` |  |

The request and response types of these routes are in [the source](../../crates/openseat-types/src/api/). On the documentation website they are also in the Rust API page, made by rustdoc.
