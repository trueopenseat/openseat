// The start: what the Hub is, the token (by the exchange, or by going
// through the Hub), the frame of the page, the first screen.

interface Me {
  name: string;
  permissions?: string[];
}

function hubFromPage(): string | null {
  const meta = document.querySelector('meta[name="openseat-hub"]');
  const content = meta === null ? null : meta.getAttribute("content");
  if (content === null) {
    return null;
  }
  try {
    const url = new URL(content);
    return url.origin === content ? content : null;
  } catch {
    return null;
  }
}

// The name, as the theme's wordmark makes it: a link to the first screen with
// the name, its pronunciation (read out in words) and the product's label.
function wordmark(): HTMLElement {
  return h(
    "a",
    { href: route(), class: "wordmark" },
    h("span", { class: "wordmark-name" }, "OpenSeat"),
    h("span", { class: "wordmark-ipa", role: "img", "aria-label": "pronounced open seat" }, "/əu.pən'si:t/"),
    h("span", { class: "product" }, "Dashboard"),
  );
}

// A link of the sidebar: an icon beside the word. The icon is for the eye; the
// link's name is its word.
function sideLink(href: string, iconName: IconName, text: string): HTMLElement {
  return h("a", { href, class: "n", "aria-label": text }, icon(iconName), h("span", null, text));
}

// Marks the link of the screen that is shown (`aria-current`).
function markSide(): void {
  // Only a screen that exists marks its entry: "Not found" marks none.
  const parts = routeParts() ?? ["?"];
  const first = parts[0] ?? "";
  const place = first === "admin" ? route("admin", adminPart(parts[1])?.[0] ?? "") : route(first === "spaces" ? "" : first);
  const links = document.querySelectorAll("#top a.n");
  links.forEach((el) => {
    if (el instanceof HTMLElement) {
      const href = el.getAttribute("href");
      markCurrent(el, href === place);
    }
  });
}

function frame(user: string): void {
  const admin = ADMIN_PARTS.filter(([, , , perm]) => may(perm));
  const top = document.getElementById("top");
  if (top === null) {
    return;
  }
  mount(
    top,
    // The skip link moves the keyboard to the main part. It leaves the address
    // alone: `#main` is no screen.
    on(h("a", { href: "#main", class: "skip" }, "Skip to the content"), {
      click: (event) => {
        event.preventDefault();
        const main = document.getElementById("main");
        if (main !== null) {
          focusNode(main);
        }
      },
    }),
    wordmark(),
    h(
      "nav",
      { "aria-label": "The dashboard" },
      sideLink(route(), "grid", "Spaces"),
      hasGalaxies ? sideLink(route("galaxies"), "galaxy", "Galaxies") : null,
      sideLink(route("tokens"), "link", "Tokens"),
      // The parts of the administration the person may read: no link to another.
      admin[0] ? h("p", { class: "label" }, "Administration") : null,
      ...admin.map(([key, name, text]) => sideLink(route("admin", key), name, text)),
    ),
    h(
      "div",
      { class: "me" },
      h("div", { class: "who" }, h("span", { class: "av", "aria-hidden": "true" }, initials(user).slice(0, 1) || "?"), h("span", { class: "name" }, "Signed in as ", bdi(user))),
      h(
        "nav",
        { "aria-label": "Your account" },
        sideLink(getHubOrigin() + "/auth/account", "user", "Account pages"),
        // The Hub's sign-out is a form that posts to the Hub; its front page
        // has the button. The token is forgotten on the way.
        on(sideLink(getHubOrigin() + "/", "out", "Sign out at the Hub"), { click: () => forgetSession() }),
      ),
    ),
  );
  markSide();
}

function problem(text: string, retry: boolean): void {
  const view = document.getElementById("view");
  if (view === null) {
    return;
  }
  clearAttempts();
  // The problem takes the place of whatever screen was drawing: one that is
  // still waiting for the Hub must not draw over it.
  screenCount += 1;
  if (stopCurrent !== null) {
    stopCurrent();
    stopCurrent = null;
  }
  const note = document.getElementById("note");
  if (note !== null) {
    mount(note);
  }
  setTitle();
  mount(
    view,
    h("h1", null, "OpenSeat dashboard"),
    h("p", { class: "problem" }, text),
    retry
      ? on(h("button", { type: "button" }, "Sign in again"), {
          click: () => {
            void goThroughTheHub();
          },
        })
      : null,
  );
  const alert = document.getElementById("alert");
  if (alert !== null) {
    mount(alert, text);
  }
}

async function start(): Promise<void> {
  const origin = hubFromPage();
  if (origin === null) {
    problem("The page does not say where the Hub is.", false);
    return;
  }
  if (!window.isSecureContext) {
    problem("The dashboard needs a secure connection (https) to sign in.", false);
    return;
  }
  setHubOrigin(origin);
  dropStaleTrip();
  const back = codeFromFragment();
  if (back !== null) {
    const worked = await exchange(back.code, back.state);
    if (!worked) {
      problem("The sign-in did not complete.", true);
      return;
    }
  }
  if (!haveToken()) {
    const going = await goThroughTheHub();
    if (!going) {
      problem("The Hub did not give the dashboard a sign-in. Try again.", true);
    }
    return;
  }
  let me: Me;
  try {
    me = await call<Me>("/api/v1/users/me");
    // Only then: the Hub answers this one whatever the token is, and an answer
    // ends the guard against a loop of sign-ins.
    hasGalaxies = (await call<{ galaxies?: boolean }>("/api/v1/meta")).galaxies !== false;
  } catch (e) {
    if ((e as Partial<ApiFailure>).status !== 401) {
      problem(failureText(e), true);
    }
    return;
  }
  mine = new Set(me.permissions);
  signedInName = me.name;
  frame(me.name);
  // Back from the Hub's page of a review: the screen it left, and how it ended.
  const review = takeReview();
  whenTheRouteChanges(() => {
    void show();
  });
  // The outcome belongs to the screen the browser came back to. A person who
  // moves on while it still loads has left that screen, and the outcome is not
  // shown on another.
  const shown = show();
  const first = screenCount;
  await shown;
  if (review !== null) {
    await showReviewOutcome(review, first);
  }
}

void start();
