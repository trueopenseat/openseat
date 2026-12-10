# Reviews

A dashboard's token may not change a setting or a secret by itself. It
**prepares a review** of the change instead. The person reads the change in
words the Hub wrote, on a page of the Hub's own, and presses the button. The
Hub then makes the change **as the person, by their sign-in session**. This
page is for operators and for whoever writes a client of the dashboard; people
who use the dashboard need none of it. For the token, see
[dashboard-token.md](dashboard-token.md).

## What a review may hold

Only two kinds of change have words yet. Every other change still gets
`403 auth.review_required` from the dashboard's token, and no review can be
made for it.

| Change | Words | Strength |
| --- | --- | --- |
| Settings of the first strength | "Change *name* from *old* to *new*" | Confirm |
| Setting or deleting a secret | The name of the secret, and that its value is kept sealed and is never shown | Confirm |

Settings of the first strength are `capacity.*`, `retention.*`,
`session.session_idle_timeout`, `session.session_confirm_timeout`,
`session.max_sessions_per_user`, `resources.cpu`, `resources.memory`,
`resources.pids`, `job.run_timeout`, `job.concurrency` and `job.retries`.
The others (launch, the network, the identity a space passes on, the
compatibility settings, a job's schedule) are of a higher strength; their
words and the strong kind of review come with a later piece.

A secret's name is checked, and a name with odd characters is shown with them
made visible. The value of a secret is sealed in the review's row with the
Hub's key, and the row's changes are emptied once the review ends.

## The steps

1. The dashboard calls `POST /api/v1/reviews` with its token:
   `{"space": ..., "changes": [...], "return_to": "/..."}`, one to twenty
   changes, made in this order. The Hub answers `{"id": ..., "page": ...}`.
   `return_to` is a path on the dashboard (200 bytes at most); the Hub
   sends the person there when it is done.
2. The dashboard sends the browser to the `page`, `/auth/review/<id>` on the
   Hub's host. The page says what changes, in the Hub's words, and who the
   person is. It is a page of the Hub: the person is signed in by the
   session cookie, and the dashboard has no say in what is written.
3. The person presses "Confirm". The Hub checks the session, that the review
   is the session's own and still waiting, and that the space still has the
   revision the review noted. It then makes each change through the handler
   of the ordinary route, as the person.
4. The Hub redirects to the dashboard (`303`). The dashboard reads
   `GET /api/v1/reviews/{id}` with its token: `state` is `done`, `failed` or
   `expired`, with the error, if any.

## The rules

- **One use.** A review is used once; a second press gets `review.used`
  (409).
- **A short life.** A review waits five minutes (`review.expired`, 410). It
  is kept an hour after that, to be read, and then removed.
- **The session's own.** A review belongs to the session of the token that
  prepared it. Another session cannot read or use it; a session that ends
  takes its reviews with it.
- **At most five waiting** for a session (`review.too_many`, 429).
- **The revision.** The review notes the space's revision. If the space has
  changed since, the Hub makes none of the changes (`review.object_changed`,
  409): prepare the change again. Once it starts, the changes follow in
  order; if one fails, the ones before it stay made and the review is
  `failed`.
- **As the person.** What the person may not do, the review does not do
  either; a person with no role in the space cannot prepare a review.
- **Not a sign-in.** A review reads the session and never writes it: it does
  not make the session, or any token, "recently signed in" (DB-5). A change
  that needs a fresh sign-in still needs one.
- **Only the dashboard's token** prepares a review.
- The review's pages carry no script and no cross-origin permission, and
  are not cached.

## What the Hub records

The events are those of the ordinary changes, made by the person. A review
adds no event of its own, and no event holds a secret's value.
