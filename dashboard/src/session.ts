// Getting a token (design §4): the dashboard makes a secret and keeps it
// for the round trip through the Hub, sends the browser to the Hub with a
// digest of it, and, back with a one-time code in the address's fragment,
// gives the API the code and the secret. The secret and the state of the
// round trip are in the tab's session storage only for that trip (a reload
// on the Hub's sign-in page must survive it), for a few minutes at most, and
// are removed when they are read, when the trip ends, and, if it was
// abandoned, when the page next loads. The token is never stored.

const PENDING = "openseat.dashboard.pending";
const ATTEMPTS = "openseat.dashboard.attempts";
const MAX_ATTEMPTS = 3;
// How long a trip through the Hub may take before what it left is dropped.
const TRIP_LIMIT_MS = 5 * 60_000;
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

// The session storage, which may be refused (a private window, blocked data).
function stored(key: string): string | null {
  try {
    return window.sessionStorage.getItem(key);
  } catch {
    return null;
  }
}

function store(key: string, value: string): boolean {
  try {
    window.sessionStorage.setItem(key, value);
    return true;
  } catch {
    return false;
  }
}

function unstore(key: string): void {
  try {
    window.sessionStorage.removeItem(key);
  } catch {
    // Nothing to remove.
  }
}

// Whether a time kept with a record is from this trip and not too old.
function recent(made: unknown): boolean {
  if (typeof made !== "number") {
    return false;
  }
  const age = Date.now() - made;
  return age >= 0 && age <= TRIP_LIMIT_MS;
}

// How many trips this tab has made without one authenticated call working.
function attemptsMade(): number {
  const text = stored(ATTEMPTS);
  if (text === null) {
    return 0;
  }
  try {
    const record = JSON.parse(text) as { n?: unknown; made?: unknown };
    return typeof record.n === "number" && recent(record.made) ? record.n : 0;
  } catch {
    return 0;
  }
}

// On load: what an abandoned trip left (older than the limit) is removed.
function dropStaleTrip(): void {
  const text = stored(PENDING);
  if (text !== null) {
    let made: unknown = null;
    try {
      made = (JSON.parse(text) as { made?: unknown }).made;
    } catch {
      made = null;
    }
    if (!recent(made)) {
      unstore(PENDING);
    }
  }
  if (stored(ATTEMPTS) !== null && attemptsMade() === 0) {
    unstore(ATTEMPTS);
  }
}

// The trip that is under way, if any: one at a time, however many calls the
// Hub refused together.
let trip: Promise<boolean> | null = null;

// Sends the browser to the Hub to sign in (if it must) and come back with a
// code. Gives up (answers false) after a few tries in one tab, so that a Hub
// that keeps sending it back cannot make a loop.
function goThroughTheHub(): Promise<boolean> {
  if (trip === null) {
    trip = makeTrip().then((going) => {
      if (!going) {
        trip = null;
      }
      return going;
    });
  }
  return trip;
}

async function makeTrip(): Promise<boolean> {
  const tried = attemptsMade();
  if (tried >= MAX_ATTEMPTS) {
    return false;
  }
  const secret = randomText();
  const state = randomText().slice(0, 22);
  const at = window.location.hash;
  const kept =
    store(ATTEMPTS, JSON.stringify({ n: tried + 1, made: Date.now() })) &&
    store(
      PENDING,
      JSON.stringify({ secret, state, at: ROUTE_FORM.test(at) ? at : "#/", made: Date.now() }),
    );
  if (!kept) {
    return false;
  }
  const challenge = await digestOf(secret);
  const query = new URLSearchParams({ challenge, state });
  window.location.assign(getHubOrigin() + "/auth/dashboard?" + query.toString());
  return true;
}

// Gives the API the code and the secret, and keeps the token it answers.
// Answers whether the exchange worked. The count of trips stays until a call
// with the token has worked (`onCallSucceeded`).
async function exchange(code: string, state: string): Promise<boolean> {
  const text = stored(PENDING);
  unstore(PENDING);
  let pending: { secret?: unknown; state?: unknown; at?: unknown; made?: unknown } = {};
  if (text !== null) {
    try {
      pending = JSON.parse(text) as typeof pending;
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
    pending.state !== state ||
    !recent(pending.made)
  ) {
    return false;
  }
  return exchangeCode(code, pending.secret);
}

// Ends the memory of trips: the trip is over (it worked, or was given up).
function clearAttempts(): void {
  unstore(ATTEMPTS);
  unstore(PENDING);
  trip = null;
}

// Called by `api.ts` when a call with the token worked: the Hub's answer to
// the exchange was good for something, so the guard against a loop is cleared.
let proven = false;
function onCallSucceeded(): void {
  if (!proven) {
    proven = true;
    clearAttempts();
  }
}

// The parts of the screen's address: `#/spaces/name/versions` is
// `["spaces", "name", "versions"]`. A part that is not valid text (`%E0`)
// makes the address one no screen has: `null`.
function routeParts(): string[] | null {
  const path = window.location.hash.replace(/^#\/?/, "");
  if (path === "") {
    return [];
  }
  try {
    return path.split("/").map((p) => decodeURIComponent(p));
  } catch {
    return null;
  }
}

// The token is forgotten when the person leaves for the Hub's page to sign
// out: the dashboard cannot end the session itself (the Hub's sign-out is a
// form that posts to the Hub, which is outside the dashboard's policy). The
// session's end ends the token.
function forgetSession(): void {
  forgetToken();
  clearAttempts();
}

// Called by `api.ts` when the Hub says the token is no good, or a renewal
// failed. One trip through the Hub, whatever number of calls ask for it.
function onUnauthenticated(): void {
  void goThroughTheHub().then((going) => {
    if (!going) {
      problem("The Hub did not give the dashboard a sign-in. Try again.", true);
    }
  });
}
