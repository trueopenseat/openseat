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
  const app = document.getElementById("app");
  if (app === null) {
    return;
  }
  mount(
    app,
    h(
      "header",
      { class: "top" },
      h("a", { href: "#main", class: "skip" }, "Skip to the content"),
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
    h("main", { id: "main" }, h("div", { id: "note", role: "status" }), h("div", { id: "view" })),
  );
}

function problem(text: string, retry: boolean): void {
  const app = document.getElementById("app");
  if (app === null) {
    return;
  }
  clearAttempts();
  mount(
    app,
    h(
      "main",
      { id: "main" },
      h("h1", null, "OpenSeat dashboard"),
      h("p", { role: "alert", class: "problem" }, text),
      retry
        ? on(h("button", { type: "button" }, "Sign in again"), {
            click: () => {
              void goThroughTheHub();
            },
          })
        : null,
    ),
  );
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
  signedInName = me.name;
  frame(me.name, administrator);
  // Back from the Hub's page of a review: the screen it left, and how it ended.
  const review = takeReview();
  whenTheRouteChanges(() => {
    void show();
  });
  await show();
  if (review !== null) {
    await showReviewOutcome(review);
  }
}

void start();
