// Getting a token (design §4): the dashboard makes a secret and keeps it
// for the round trip through the Hub, sends the browser to the Hub with a
// digest of it, and, back with a one-time code in the address's fragment,
// gives the API the code and the secret. The secret and the state of the
// round trip are in the tab's session storage only for that trip, and are
// removed when they are read; the token is never stored.

const PENDING = "openseat.dashboard.pending";
const ATTEMPTS = "openseat.dashboard.attempts";
const MAX_ATTEMPTS = 3;
const SECRET_FORM = /^[A-Za-z0-9_-]{43}$/;
// A screen of the dashboard, as an address kept across the round trip.
const ROUTE_FORM = /^#\/[A-Za-z0-9._~%\/-]{0,300}$/;

function base64url(bytes: Uint8Array): string {
  let text = "";
  for (const b of bytes) {
    text += String.fromCharCode(b);
  }
  return btoa(text).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function randomText(): string {
  const bytes = new Uint8Array(32);
  crypto.getRandomValues(bytes);
  return base64url(bytes);
}

async function digestOf(secret: string): Promise<string> {
  const bytes = new TextEncoder().encode(secret);
  const digest = await crypto.subtle.digest("SHA-256", bytes);
  return base64url(new Uint8Array(digest));
}

// What the address's fragment holds after the Hub sent the browser back.
function codeFromFragment(): { code: string; state: string } | null {
  const fragment = window.location.hash.replace(/^#\/?/, "");
  if (!fragment.includes("code=")) {
    return null;
  }
  const params = new URLSearchParams(fragment);
  const code = params.get("code");
  const state = params.get("state");
  return code !== null && state !== null ? { code, state } : null;
}

// Sends the browser to the Hub to sign in (if it must) and come back with a
// code. Gives up with a message after a few tries in one tab, so that a Hub
// that keeps sending it back cannot make a loop.
async function goThroughTheHub(): Promise<boolean> {
  const tried = Number(window.sessionStorage.getItem(ATTEMPTS) ?? "0");
  if (tried >= MAX_ATTEMPTS) {
    return false;
  }
  window.sessionStorage.setItem(ATTEMPTS, String(tried + 1));
  const secret = randomText();
  const state = randomText().slice(0, 22);
  const at = window.location.hash;
  window.sessionStorage.setItem(
    PENDING,
    JSON.stringify({ secret, state, at: ROUTE_FORM.test(at) ? at : "#/" }),
  );
  const challenge = await digestOf(secret);
  const query = new URLSearchParams({ challenge, state });
  window.location.assign(getHubOrigin() + "/auth/dashboard?" + query.toString());
  return true;
}

// Gives the API the code and the secret, and keeps the token it answers.
// Answers whether the exchange worked.
async function exchange(code: string, state: string): Promise<boolean> {
  const stored = window.sessionStorage.getItem(PENDING);
  window.sessionStorage.removeItem(PENDING);
  let pending: { secret?: unknown; state?: unknown; at?: unknown } = {};
  if (stored !== null) {
    try {
      pending = JSON.parse(stored) as typeof pending;
    } catch {
      pending = {};
    }
  }
  // Out of the address at once, so that the code is in no history entry;
  // the screen the person was on comes back.
  const at = typeof pending.at === "string" && ROUTE_FORM.test(pending.at) ? pending.at : "#/";
  window.history.replaceState(null, "", window.location.pathname + at);
  if (
    typeof pending.secret !== "string" ||
    !SECRET_FORM.test(pending.secret) ||
    pending.state !== state
  ) {
    return false;
  }
  if (!(await exchangeCode(code, pending.secret))) {
    return false;
  }
  window.sessionStorage.removeItem(ATTEMPTS);
  return true;
}

function clearAttempts(): void {
  window.sessionStorage.removeItem(ATTEMPTS);
}

// The parts of the screen's address: `#/spaces/name/versions` is
// `["spaces", "name", "versions"]`.
function routeParts(): string[] {
  const path = window.location.hash.replace(/^#\/?/, "");
  return path === "" ? [] : path.split("/").map((p) => decodeURIComponent(p));
}

// The token is forgotten and the browser goes to the Hub's front page,
// where the session ends (the dashboard has no way to end it: a form that
// posts to the Hub is outside its policy). The session's end ends the token.
function signOut(): void {
  forgetToken();
  window.sessionStorage.removeItem(PENDING);
  window.location.assign(getHubOrigin() + "/");
}

// Called by `api.ts` when the Hub says the token is no good.
function onUnauthenticated(): void {
  void goThroughTheHub();
}
