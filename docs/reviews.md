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
   is the session's own and still waiting, and that the secrets it touches
   are as it noted them. It then makes the settings as **one** update on the
   revision the review noted, and then each secret, through the handler of
   the ordinary route, as the person.
4. The Hub redirects to the dashboard (`303`). The dashboard reads
   `GET /api/v1/reviews/{id}` with its token: `state` is `waiting`, `running`
   (used and not finished), `done`, `begun`, `failed` or `expired`, with the
   error and, for a failed review, `changes_made` of `changes_total` (counted
   in the lines the page showed). `done` means the Hub holds every change.
   `begun` means the deployer took a change that it makes as it replaces the
   instances (a secret, or a setting that restarts): nothing was refused, it
   can still fail, and the space's page shows how it ends. A change that was
   only begun is not counted as made.

## The rules

- **One use.** A review is used once; a second press gets `review.used`
  (409).
- **A short life.** A review waits five minutes (`review.expired`, 410). It
  is kept an hour after that, to be read, and then removed.
- **The session's own.** A review belongs to the session of the token that
  prepared it. Another session cannot read or use it; a session that ends
  takes its reviews with it.
- **At most five waiting** for a session (`review.too_many`, 429).
- **What is stored is what is shown.** Only the settings that change are
  stored, with their new values. A key at its current value is not stored,
  and not shown, so it cannot overwrite another person's change. Two changes
  of one setting, or of one secret, in a review are refused when it is
  prepared (400).
- **Keys, not the whole settings (DB-28 (1)).** A change of settings goes to
  the deployer as the keys that change and their new values. Where they are
  stored, at once or after the instances were replaced (minutes), they are
  laid on the settings **as they then stand**, so a key that another person
  set meanwhile stays. This holds for the same change made through the API
  (`PATCH /spaces/{name}`).
- **A secret as noted (DB-28 (2)).** What the review noted of a secret, that
  it was there or was not, is checked again in the transaction that stores it,
  so a secret made between the check and the write stops the change
  (`conflict.revision` on the change).
- **One timer per review (DB-28 (3)).** A review that ran out is emptied at its
  end, and only the reviews that have run out; one that waits keeps its
  changes. A review whose changes were emptied cannot be confirmed: the page
  says it ran out. A review that was used and never ended (the Hub stopped)
  is emptied when a Hub starts.
- **The revision.** The review notes the space's revision, and all its
  settings are one update on it: if the space has changed since, the Hub
  makes none of the settings (`review.object_changed`, 409): prepare the
  change again. It notes the secret names the space had too; a difference in
  the names it touches refuses the review before any change. Then the
  secrets follow in order; if one fails, the ones before it stay made, the
  review is `failed`, and the page and `changes_made` say what was made.
- **Sealed values.** A secret's sealed value is emptied when the review
  ends, and when it runs out unused, not at a later sweep.
- **Dashboard off.** With `dashboard.enabled` off no review is shown,
  confirmed or read.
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
