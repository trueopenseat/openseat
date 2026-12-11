# The dashboard

The dashboard is the Hub's web application on its own host name (see
[dashboard-token.md](dashboard-token.md) for how it signs in and
[dashboard-build.md](dashboard-build.md) for how it is built). This page notes
what the first screens leave undone.

## Owed

*   **Sign in again, and back to the same screen.** A call that needs a fresh
    sign-in (an administrator's reads, `403 auth.fresh_signin_required`) shows
    words that say what to do: sign in again at the Hub, then reload. The Hub
    has no page that does it and returns to the dashboard: its "sign in again"
    is a form on the tokens page (`/auth/account/tokens`) that posts to the Hub
    and returns to that page. The dashboard links to the tokens page. A page
    of the Hub that starts a fresh sign-in and returns to the dashboard's
    address is owed; the dashboard then sends the browser to it and back to
    the same screen.
*   **Reviews.** `403 auth.review_required` shows "This change needs a review;
    not built in this screen yet." The screens are read only.
*   **The Hub's `Date` header and an `expires_in`.** The dashboard counts a
    token's life from its arrival. The Hub does not expose `Date` to the
    dashboard's origin and its answer has no `expires_in`, so the dashboard
    assumes five minutes. Either, from the Hub, makes it exact.
*   **Firefox and WebKit** for the browser tests (DB-21).
