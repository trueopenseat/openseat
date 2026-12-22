// The start: what the Hub is, the token (by the exchange, or by going
// through the Hub), the frame of the page, the first screen.

interface Me {
  name: string;
  role?: string;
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

function frame(user: string, admin: boolean): void {
  const top = document.getElementById("top");
  if (top === null) {
    return;
  }
  mount(
    top,
    h(
      "header",
      { class: "top" },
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
        h(
          "ul",
          { class: "bar" },
          h("li", null, "Signed in as ", bdi(user)),
          // The administration is for an administrator: no link for anyone else.
          admin ? h("li", null, link(route("admin", "users"), "Administration")) : null,
          h("li", null, link(getHubOrigin() + "/auth/account", "Account pages")),
          // The Hub's sign-out is a form that posts to the Hub; its front page
          // has the button. The token is forgotten on the way.
          h("li", null, on(link(getHubOrigin() + "/", "Sign out at the Hub"), { click: () => forgetSession() })),
        ),
      ),
    ),
  );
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
  } catch (e) {
    if ((e as Partial<ApiFailure>).status !== 401) {
      problem(failureText(e), true);
    }
    return;
  }
  administrator = me.role === "admin";
  signedInRole = me.role ?? "";
  signedInName = me.name;
  frame(me.name, administrator);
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
