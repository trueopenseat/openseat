# Building the dashboard

The dashboard is a web application served by the Hub on its own host name
(`[dashboard]` in [configuration.md](configuration.md#dashboard)). Its source is
TypeScript in `dashboard/src/` of the repository. What a browser gets are
four files, made from it and kept in the repository so that building the Hub
needs no Node:

| File | Made from |
| --- | --- |
| `crates/openseat-hub/dashboard/app.js` | `dashboard/src/*.ts`, by `tsc` |
| `crates/openseat-hub/dashboard/tokens.css` | `dashboard/static/tokens.css`, copied |
| `crates/openseat-hub/dashboard/app.css` | `dashboard/static/app.css`, copied |
| `crates/openseat-hub/dashboard/index.html` | `dashboard/static/index.html`, copied |

The Hub embeds them in its binary and serves them under hashed names with the
policy of decision DB-21. This page is for whoever changes the dashboard.

## The theme

`dashboard/static/tokens.css` is a copy of the file of that name in the
theme repository (`site-theme`). `dashboard/static/theme.toml` records the
theme's version, the full commit and the SHA-256 of the copy, and a test
(`the_themes_tokens_are_the_release_the_record_names`) fails when the copy and
the record differ. To take a new release, copy the file, renew the three
values, and rebuild. `app.css` holds no colour of its own: every colour is a
`var(--os-...)` of the theme, which another test enforces. The dashboard
follows the system's light or dark choice.

## The page's frame

`dashboard/static/index.html` holds the frame of every screen from the first
paint: `#top` (the header, drawn after sign-in), then `main` with `#note` (a
polite region, `role="status"`), `#alert` (an assertive region, `role="alert"`,
hidden from sight) and `#view` (the screen). The code never replaces `main`,
`#note` or `#alert`; it empties them. A screen that cannot be drawn calls
`stopped(place, error)`, which shows the words in its place, with no role,
and writes them to `#alert`: a screen reader says them once. The paragraph of a
form that reports its own result stays a polite region of its own.

## Rebuilding

```
cd dashboard
npm ci --ignore-scripts
node build.mjs            # make the four files
node build.mjs --check    # fail if the files in the repository differ
```

The one tool is `typescript`, pinned to an exact version in `package.json`;
`package-lock.json` holds the hash of the package, which `npm ci` checks.
Install scripts are never run (`.npmrc`). There is no other dependency, in
the build or in the browser: no framework, no library, no bundler. The files
of `src/` are scripts, not modules; `tsc` joins them in the order of
`tsconfig.json` (`outFile`, which TypeScript 7 removes: the version is pinned
until a decision replaces the joining). A change of the pinned version is
reviewed as a diff of what changed in the package.

The build is checked in CI (`node build.mjs --check`), so a change of `src/`
without its built files fails.

## The rule for foreign text

Everything a publisher, an application, a user or an external service wrote
(names and titles of spaces, log lines, error messages, versions' labels,
commit messages, settings' values) reaches the page as **text only**
(decision DB-20, design §6). Two barriers keep it so:

1. **The build rule.**
   `crates/openseat-hub/tests/dashboard_build_rule.rs` reads
   `dashboard/src/*.ts` and the served `app.js`, cuts them into tokens (so that
   spacing, line breaks and comments between the parts of a call change
   nothing) and fails on: the bare words of the calls that make markup, code
   or handlers (`eval`, `Function`, `Reflect`, `constructor`,
   `setAttributeNS`, `defineProperty`, timers, `Worker`, sockets,
   `localStorage`, and any word with `HTML` in it but the element types); the
   forms `document.write`, `Object.assign`, `window.open`, `document.cookie`,
   `.style`; the assignment of `.href`, `.src`, `.action`, `location` and a
   handler by name; computed member access by a string, a template or a
   concatenation (`x["in" + "ner"]`) outside `dom.ts`; and two literals joined
   by `+` (a word cannot be built from parts). It also limits where a call may
   be made: only `dom.ts` makes elements and sets attributes; only `api.ts`
   calls `fetch`; only `session.ts` moves the browser or touches the session
   storage. The rule has a table of evasions that each must be refused, and
   the real sources must pass; `dom.ts`' lists of tags and attributes are fixed
   by it. It needs no Node and no network.
2. **The page's policy.** `require-trusted-types-for 'script'`,
   `script-src 'self'`, no inline script or style, `connect-src` the Hub
   alone (see `docs/security-review.md`). A browser test starts probes from the
   page itself.

How to write a screen: build nodes with `h(tag, attributes, ...children)`;
strings are text nodes, whatever they hold. A link is `link(href, ...)`
and its address is checked (`#/...` or `https`), so a space's address is made
a link only when it is an `https` address with no credentials. Show a name with
`bdi(text)` (cut, control characters and characters that turn the text round
made visible), a log line with `visible(cut(line, n))`. Do not add a library.

## What the dashboard keeps

The token is in the memory of the page and nowhere else. A reload goes
through the Hub again (`/auth/dashboard`), without the person noticing if they
are still signed in. During that round trip the page keeps the secret of the
exchange, the state and the screen it was on in the tab's session storage, and
removes them when it reads them; the code arrives in the address's fragment
and is taken out of the address at once. A call waits while the token is
renewed, and a refusal as unauthenticated sends the browser through the Hub
again; after three tries in a tab it shows a message instead of going on.

The dashboard needs a secure context (`https`; `localhost` and `*.localhost`
count) because it hashes the secret with the browser's `crypto.subtle`.

Sign-out forgets the token and goes to the Hub's front page, where the person
signs out (a form that posts to the Hub is outside the dashboard's policy);
the end of the session ends its tokens.

## The screens of this release

The list of spaces, the page of a space, the person's tokens and the
administration. [dashboard.md](dashboard.md) says what each shows, and which
changes go through a review. Every screen has an address under `#/`.

A part or a button follows a **permission**, never the name of a role: a custom
role has a name the dashboard does not know. `permissions.ts` holds what the
screens use for this: `may("server.users.read")` for a permission of the server,
`can(space, "space.deploy")` for one in a space, the roles and the catalogue as
the Hub answers them, and `rolePicker`, the radio buttons that choose a role.
`roles.ts` holds the Roles screens and `tokens.ts` the token list. The build rule
refuses a source that decides by the name of a role, and a permission that is
not in the Hub's catalogue.

Tests: `tests/dashboard_build_rule.rs` (no browser), and two programs that
drive a browser (through Playwright; Chromium by default;
`OPENSEAT_SKIP_BROWSER_TESTS=1` skips them and says so):
`tests/e2e_dashboard_browser.rs`, and `tests/e2e_dashboard_roles/` for what the
roles of the Hub change (one module for each part, with its script
`tests/browser/roles_*.cjs`). `tests/e2e_dashboard_axe.rs` checks the
accessibility ([dashboard-accessibility.md](dashboard-accessibility.md)).

The dashboard supports Chromium, Firefox and WebKit (DB-21), and its browser
tests run in all three. `OPENSEAT_TEST_BROWSER=chromium|firefox|webkit`
chooses the browser the scripts in `tests/browser/` drive (default
`chromium`; any other value fails the script). The browsers need installing
once: `npx playwright install --with-deps firefox webkit`. The workflow
`browsers.yml` runs the dashboard tests in Firefox and WebKit weekly, not on
every push. WebKit cannot map host names, so a test that needs names
(host mode, sign-in against Keycloak) runs in Chromium.

The other browser programs (`g5.cjs`, `host_mode.cjs`, `sign_in.cjs`,
`saml_keycloak.cjs`) choose their browser the same way. Where a program
needs host names (the subdomain test of `e2e_browser`, host mode, Keycloak),
WebKit is refused with a message and its Rust test is skipped aloud; `saml_keycloak.cjs`
trusts the Hub's certificate by its key in Chromium (a Chromium-only
switch) and ignores certificate errors in the other browsers.

## Icons

`dom.ts` draws the dashboard's icons (`icon(name)`) from a table of fixed shapes
(`circle`, `path`, `rect`) and attributes. It is the one file that may call
`createElementNS`; the build rule counts the calls and a test fixes the lists.
An icon is hidden from screen readers and always stands beside a word.
