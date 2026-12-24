# Permissions

This page is generated from `CATALOGUE` in `crates/openseat-types/src/permissions.rs` by the test `the_permissions_page_is_current` in `crates/openseat-types/tests/reference.rs`. Do not edit it. To refresh it, run `OPENSEAT_UPDATE_DOCS=1 cargo test -p openseat-types --test reference` and commit the file.

A role is a set of these permissions. The token words are the scopes of today's tokens: a token with one of the words holds the permission. `deploy:<space>` and `run:<space>` are the words limited to one space.

## space

| Permission | Class | What it allows | Given by the token words | Split from | Reserved |
| --- | --- | --- | --- | --- | --- |
| `space.open` | read | Open the space and see it in lists. | `read`, `deploy`, `deploy:<space>`, `run`, `run:<space>` |  |  |
| `space.runs.read` | read | Read the runs of the space, without their values. | `read`, `deploy`, `deploy:<space>`, `run`, `run:<space>` |  |  |
| `space.logs.read` | read | Read the logs and events of the space. | `read`, `deploy`, `deploy:<space>`, `run`, `run:<space>` |  |  |
| `space.deployments.read` | read | Read the deployments, versions and changes of the space. | `read`, `deploy`, `deploy:<space>`, `run`, `run:<space>` |  |  |
| `space.settings.read` | read | Read the settings, schedule, source and secret names of the space. | `read`, `deploy`, `deploy:<space>`, `run`, `run:<space>` |  |  |
| `space.outputs.read` | read | Read the outputs of the space and the values of its runs. | `read`, `deploy`, `deploy:<space>`, `run`, `run:<space>` |  |  |
| `space.deploy` | change | Upload, deploy, roll back and restart, and set the source. | `deploy`, `deploy:<space>` |  |  |
| `space.settings.edit` | change | Change the title and settings of the space. | `deploy`, `deploy:<space>` |  |  |
| `space.schedule.edit` | change | Set, pause and resume the schedule of the space. | `deploy`, `deploy:<space>` |  |  |
| `space.secrets.edit` | change | Set and delete the secrets of the space. | `deploy`, `deploy:<space>` |  |  |
| `space.runs.start` | change | Start and cancel runs of the space. | `run`, `run:<space>` |  |  |
| `space.access.read` | read | Read who may use the space and its addresses. | `read`, `deploy`, `deploy:<space>`, `run`, `run:<space>` |  |  |
| `space.access.manage` | change | Change the visibility and the access rules of the space. | `deploy`, `deploy:<space>` |  |  |
| `space.addresses.manage` | change | Add and remove addresses and set the primary address. | `deploy`, `deploy:<space>` |  |  |
| `space.notifications.manage` | change | Manage the mail and notification settings of the space. | `deploy`, `deploy:<space>` |  |  |
| `space.delete` | change | Delete the space. | `deploy`, `deploy:<space>` |  |  |
| `space.deploy_binary` | change | Deploy and roll back to a program that was uploaded, not built by the Hub. | `deploy`, `deploy:<space>` |  |  |

## server

| Permission | Class | What it allows | Given by the token words | Split from | Reserved |
| --- | --- | --- | --- | --- | --- |
| `server.spaces.create` | change | Create spaces. | `deploy`, `deploy:<space>` |  |  |
| `server.users.read` | read | Read the accounts and their identities. |  |  |  |
| `server.users.manage` | change | Create, change and delete accounts and their identities. |  |  |  |
| `server.groups.read` | read | Read the groups. |  |  |  |
| `server.groups.manage` | change | Create, change and delete groups. |  |  |  |
| `server.status.read` | read | Read the status of the server, its backends and nodes. |  |  |  |
| `server.events.read` | read | Read the audit log of the server. |  |  |  |
| `server.backends.manage` | change | Change the state of a backend. |  |  |  |
| `server.nodes.manage` | change | Confirm and drain nodes. |  |  |  |
| `server.rebuilds.manage` | change | Start and cancel rebuilds. |  |  |  |
| `server.integrations.manage` | change | Manage integrations and attach them to spaces as services. |  |  |  |
| `server.content_types.manage` | change | Check and reload the content types. |  |  |  |
| `server.mail.test` | change | Send a test mail. |  |  |  |
| `server.domains.attach` | change | Attach a custom domain to a space. |  |  |  |
| `server.tokens.manage` | change | List, create and revoke the tokens of other accounts. |  |  | yes |
| `server.roles.manage` | change | Create, change and delete roles. |  |  | yes |
| `server.galaxies.create` | change | Create galaxies and name their first owner. |  |  |  |
| `server.galaxies.manage` | change | Open every galaxy, set its bounds and restore its volumes. |  |  |  |

## account

| Permission | Class | What it allows | Given by the token words | Split from | Reserved |
| --- | --- | --- | --- | --- | --- |
| `account.read` | read | Read your account, the spaces list and your connections. | `read`, `deploy`, `run` |  |  |
| `account.edit` | change | Change your mail switch and withdraw your grants. | `deploy` |  |  |
| `account.tokens` | change | List, create and revoke your own tokens. | `read`, `deploy` |  |  |

## galaxy

| Permission | Class | What it allows | Given by the token words | Split from | Reserved |
| --- | --- | --- | --- | --- | --- |
| `galaxy.open` | read | Open the galaxy: its bounds, members and volumes, and the list of its spaces. | `read`, `deploy` |  |  |
| `galaxy.events.read` | read | Read the audit records of the galaxy. | `read`, `deploy` |  |  |
| `galaxy.spaces.create` | change | Create spaces in the galaxy and move spaces into it. | `deploy` |  |  |
| `galaxy.members.manage` | change | Add, change and remove the members of the galaxy. | `deploy` |  |  |
| `galaxy.volumes.manage` | change | Create, resize, delete, mount and unmount the volumes of the galaxy. | `deploy` |  |  |
| `galaxy.spaces.transfer` | change | Offer a space of the galaxy to an account, and withdraw the offer. | `deploy` |  |  |
| `galaxy.settings.edit` | change | Change the title and the description of the galaxy. | `deploy` |  |  |
| `galaxy.delete` | change | Delete the galaxy when it is empty. | `deploy` |  |  |
