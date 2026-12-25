# The list of spaces

The Hub's front page lists the spaces you may open. The API gives the same
list at `GET /api/v1/spaces`. Both are made by the same code, so they
always agree.

## The front page

Open the Hub's own address, with nothing after it, and sign in. The page shows:

*   A line that says who you are, and a button to sign out.
*   A form to search and to narrow the list.
*   The spaces, fifty to a page.

For each space the page shows its title (or its name, if it has no title),
its type, its owner, whether it is running, your role in it, and when it
last changed. The title is a link to the space. It opens in the same tab.
The link sends no referrer, so the space does not learn which page you came
from.

If you are not signed in, the page sends you to the sign-in page. After you
sign in, you come back to the same list.

There is one exception, on a Hub whose [dashboard](./dashboard.md) is on. If
you may create spaces and asked for the front page alone, with no search in
its address, you land on the dashboard. The front page then shows you a link,
"Open the dashboard", and so does your account page. See
[Where a sign-in ends](./sign-in.md#where-a-sign-in-ends).

### Search, filters and sort

The form has four fields. It is a plain form. When you press "Show
spaces", the browser asks for the page again with the fields in the
address, such as:

```
/?q=sales&type=shiny-r&owner=me&sort=-updated
```

So you can save the address, or send it to someone. They see the spaces
they may open, not yours.

| Field | What it does |
| --- | --- |
| `q` | Shows the spaces whose name or title has this text. Capital letters do not matter. |
| `type` | Shows the spaces of one content type. |
| `owner` | Shows the spaces of one owner, by user name. `me` is you. |
| `sort` | `name` (A to Z, the default), `-name` (Z to A), `-updated` (changed last, newest first), `updated` (changed last, oldest first). |

The time of a change is the space's `updated_at`, as
`GET /api/v1/spaces/<name>` shows it.

When there are more than fifty spaces, the page ends with a "Next page"
link. It keeps your search and sort. To go back, use the back button of
your browser.

### What the page does not do

*   It has no script. Nothing on it needs one. A browser with scripts
    switched off shows it the same way.
*   It changes nothing. Its only button, besides the search, signs you out.
*   It shows only spaces you may open. A space you may not open is not
    there, and neither is a hint that it exists. Searching for its name
    finds nothing.

### A test installation

If the Hub runs a testing-only backend (the `process` backend), every page
of the Hub, this one too, starts with a warning that nothing there protects
anything, and that you must not enter real credentials.

### Addresses of spaces

Each link is the space's primary address, which the Hub made. It is a link
only if it starts with `https://`. A Hub that is reached over plain
`http://` (a test installation) also links `http://` addresses. Any other
address is shown as text, not as a link.

## The API

`GET /api/v1/spaces` takes any role and `account.read`, which the scope `read`
gives. It lists the spaces that both the account and the token may open, in a
page: `items` and `next`.

| Query | Meaning |
| --- | --- |
| `limit` | Spaces to a page, from 1 to 200. The default is 50. |
| `after` | The `next` of the page before. |
| `sort` | `name`, `-name`, `updated` or `-updated`, as above. The default is `name`. |
| `q` | Name or title contains this text. |
| `type` | Content type. |
| `owner` | User name of the owner, or `me`. |
| `name` | The space with exactly this name. |
| `role` | `collaborator`: only spaces you may deploy to. |
| `external`, `external_name`, `external_id`, `id` | As before. |

Two fields of each item are about you:

*   `my_permissions`: your permissions in that space, by name and sorted, such
    as `["space.logs.read", "space.open"]`. This is the field that says what
    you may do: a program that offers a change asks it, not `my_role`. The
    answer of `GET /api/v1/spaces/<name>` has it too. It is what your account may
    do; a token whose scope is narrower may do less. The permissions are in the
    [reference](./reference/permissions.md).
*   `my_role`: the name of your role in that space, `viewer`, `collaborator` or
    `owner`: the highest of the three whose permissions you hold, from your
    ownership, the space's rules and your server role. It is for showing. It is
    not there when you may open the space only because of its visibility
    (`all_users` or `public`), and when a custom role gives you less than any
    of the three holds. An administrator is `owner` everywhere. An account with
    the server role `viewer` is never more than `viewer`, as long as nobody
    changed that role.

(The filter is called `role`; the field is called `my_role` so that the two are
not mixed up.) A dashboard token without a fresh sign-in shows in
`my_permissions` only what it may use then; see
[dashboard-token.md](./dashboard-token.md).

### Paging

Keep the same `sort` on every page. Take `next` from one page and send it
as `after` for the next. When `next` is not there, that was the last page.

For `name` and `-name`, `next` is the name of the last space of the page.
For `updated` and `-updated`, it is the time of that space's last change in
milliseconds, a colon, and its name. The name settles the order of spaces
that changed at the same time.

The list goes on from where it stopped, even if spaces changed or were
deleted since the page before. A space that did not change is never
skipped and never shown twice. A space that changed in between moves to its
new place in the order, so you may see it again on a later page.

A value for `after` that does not fit the sort is refused with `400`
`request.invalid`. So is a `sort` that is not one of the four.

An older Hub refuses a query with `sort` (it does not know the field). The
`openseat` command does not send it.

## What a browser is told

Every answer of the Hub's own host carries these headers, so that a browser
does not run it as a page of its own making, guess its type, frame it or
keep it: `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`,
`Referrer-Policy`, `Cache-Control: no-store`, a `Content-Security-Policy`
with `default-src 'none'` and `frame-ancestors 'none'`, and the
cross-origin resource and opener policies `same-origin`. Over HTTPS, also
`Strict-Transport-Security`. The pages of the Hub send a policy of their
own that allows their style sheet and forbids all script.

The test `tests/hub_marking.rs` goes over every route of the Hub's host,
signed in and signed out, and checks each answer. Three kinds of answer are
marked less, on purpose:

| Answer | What it lacks | Why |
| --- | --- | --- |
| `/.openseat-hub/live` and `/.openseat-hub/ready` | The frame, referrer, policy and cross-origin headers. It has `nosniff` and `no-store`. | A load balancer asks for them on any host, before the Hub knows which host it is. The answer is one plain word. |
| `421`, for a host the Hub does not serve | The frame, referrer, policy and cross-origin headers. It has `nosniff` and `no-store`. | It is given before the Hub knows whose request it is. It is a short error, with no page and no one's data. |
| `/s/<space>/` with `content.mode = "same-origin"` | The frame and policy headers, and the cross-origin headers. It has `nosniff`, `no-store` and `no-referrer`. | The answer is the application's own, and an application has to run. This mode is for a development machine only. |

Answers that carry what a publisher wrote (a deployment's log, a space's
logs and outputs, and a file of a bundle) are checked on a real space with
a real deployment, so each is a `200`. Where a handler sets a header itself,
as the log stream sets its type and `no-store`, its own value stays.

## See also

*   [sign-in.md](./sign-in.md), for the sign-in page.
*   [addresses.md](./addresses.md), for the primary address of a space.
*   [performance.md](./performance.md#the-list-of-spaces), for how fast the
    list is with 4,000 spaces.
