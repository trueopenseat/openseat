// The dashboard's calls to the Hub's API. The token is held here, in the
// memory of the page, and nowhere else: not in storage, not in the address.
// Calls wait while the token is being renewed (design §4), and a call the
// Hub refuses as unauthenticated sends the browser through the Hub again.

interface ApiFailure {
  status: number;
  code: string;
  message: string;
}

interface Page<T> {
  items: T[];
  next: string | null;
}

interface StreamFrame {
  event: string;
  data: string;
  id: string | null;
}

// How long before its end a token is replaced.
const RENEW_BEFORE_MS = 120_000;
// The most a followed stream keeps unread in its buffer.
const MAX_FRAME_BYTES = 1_000_000;

// What a token's life is taken to be when the Hub's answer does not say
// (the Hub's `Date` header is not readable from the dashboard's origin
// unless the Hub exposes it): half of the ten minutes it lives.
const ASSUMED_LIFE_MS = 300_000;

let token: string | null = null;
// When the token ends, on the page's own clock (`performance.now()`), counted
// from the moment its answer arrived. The Hub's `expires_at` is the Hub's
// time and is never compared with the browser's.
let endsAt = 0;
// The token that was sent for renewal. Whatever became of the answer, that
// token is never sent again: a second renewal of one token is taken by the
// Hub for a theft (DB-27 (3), DB-29 (6)).
let sentForRenewal: string | null = null;
let renewing: Promise<void> | null = null;
let hubOrigin = "";

function setHubOrigin(origin: string): void {
  hubOrigin = origin;
}

function getHubOrigin(): string {
  return hubOrigin;
}

function haveToken(): boolean {
  return token !== null;
}

// How long a token lives, from the Hub's answer: its `expires_in` (seconds)
// if it has one, else `expires_at` less the time the answer says (its `Date`
// header), both the Hub's, so that the two clocks never meet; else a fixed
// part of the usual life.
function lifeOf(response: Response, answer: { expires_at?: unknown; expires_in?: unknown }): number {
  if (typeof answer.expires_in === "number" && Number.isFinite(answer.expires_in)) {
    return Math.max(0, answer.expires_in * 1000);
  }
  const date = response.headers.get("Date");
  if (date !== null && typeof answer.expires_at === "string") {
    const hubNow = Date.parse(date);
    const hubEnd = Date.parse(answer.expires_at);
    if (!Number.isNaN(hubNow) && !Number.isNaN(hubEnd)) {
      return Math.max(0, hubEnd - hubNow);
    }
  }
  return ASSUMED_LIFE_MS;
}

// Keeps the token a Hub's answer gave, with its life counted from `arrived`.
function setToken(value: string, life: number, arrived: number): void {
  token = value;
  endsAt = arrived + life;
}

function forgetToken(): void {
  token = null;
  endsAt = 0;
  sentForRenewal = null;
}

function failure(status: number, body: unknown): ApiFailure {
  const parsed = (body ?? {}) as { code?: unknown; message?: unknown };
  return {
    status,
    code: typeof parsed.code === "string" ? parsed.code : "",
    message: typeof parsed.message === "string" ? parsed.message : "The request failed.",
  };
}

async function readBody(response: Response): Promise<unknown> {
  let text: string;
  try {
    text = await response.text();
  } catch {
    return null;
  }
  if (text === "") {
    return null;
  }
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

// Asks for a successor of the token. One renewal at a time: every call
// that comes meanwhile waits for it. Any failure (a refusal, an answer that
// is lost, an answer that is no token) forgets the token; the callers then go
// back through the Hub, once.
function renew(): Promise<void> {
  if (renewing !== null) {
    return renewing;
  }
  const current = token;
  const run = async (): Promise<void> => {
    if (current === null) {
      return;
    }
    if (current === sentForRenewal) {
      forgetToken();
      throw failure(401, null);
    }
    sentForRenewal = current;
    let response: Response;
    try {
      response = await fetch(hubOrigin + "/api/v1/auth/dashboard-token/renew", {
        method: "POST",
        credentials: "omit",
        headers: { Authorization: "Bearer " + current },
      });
    } catch {
      forgetToken();
      throw failure(0, null);
    }
    const arrived = performance.now();
    const body = await readBody(response);
    if (!response.ok) {
      forgetToken();
      throw failure(response.status, body);
    }
    const answer = (body ?? {}) as { token?: unknown; expires_at?: unknown; expires_in?: unknown };
    if (typeof answer.token !== "string") {
      forgetToken();
      throw failure(response.status, null);
    }
    setToken(answer.token, lifeOf(response, answer), arrived);
  };
  renewing = run().finally(() => {
    renewing = null;
  });
  return renewing;
}

async function fresh(): Promise<string> {
  if (renewing !== null) {
    await renewing;
  } else if (token !== null && performance.now() > endsAt - RENEW_BEFORE_MS) {
    await renew();
  }
  if (token === null) {
    throw failure(401, null);
  }
  return token;
}

// A call. Answers the body of a success; throws an `ApiFailure` otherwise.
async function call<T>(path: string): Promise<T> {
  return request<T>("GET", path, null);
}

// A request that does something. Only what the Hub lets a dashboard's token
// do arrives (design §4): starting and cancelling a run, pausing and
// resuming a schedule, and preparing a review; the Hub refuses the rest with
// `auth.review_required`. `body` is sent as JSON, if there is one.
async function send<T>(path: string, body: unknown): Promise<T> {
  return request<T>("POST", path, body);
}

async function request<T>(method: "GET" | "POST", path: string, body: unknown): Promise<T> {
  let bearer: string;
  try {
    bearer = await fresh();
  } catch (e) {
    return unauthenticated(e);
  }
  const headers = new Headers({ Authorization: "Bearer " + bearer });
  if (body !== null) {
    headers.set("Content-Type", "application/json");
  }
  const response = await fetch(hubOrigin + path, {
    method,
    credentials: "omit",
    headers,
    body: body === null ? null : JSON.stringify(body),
  }).catch(() => {
    throw failure(0, { message: "The Hub did not answer. Check your connection and try again." });
  });
  const answer = await readBody(response);
  if (response.status === 401) {
    return unauthenticated(failure(401, answer));
  }
  if (!response.ok) {
    throw failure(response.status, answer);
  }
  onCallSucceeded();
  return answer as T;
}

// The token is no good (the Hub said so, or a renewal failed): forget it and
// go back through the Hub, once. Throws a 401 either way, so that the screen
// that asked does not show a second message over the trip.
function unauthenticated(e: unknown): never {
  forgetToken();
  onUnauthenticated();
  if ((e as Partial<ApiFailure>).status === 401) {
    throw e;
  }
  throw failure(401, null);
}

// Frames of a followed stream (server-sent events, read from the body
// because an `EventSource` cannot send a header). Calls `onFrame` for each
// frame until the stream ends or `signal` is aborted.
async function follow(
  path: string,
  signal: AbortSignal,
  onFrame: (frame: StreamFrame) => void,
): Promise<void> {
  let bearer: string;
  try {
    bearer = await fresh();
  } catch (e) {
    return unauthenticated(e);
  }
  const response = await fetch(hubOrigin + path, {
    method: "GET",
    credentials: "omit",
    headers: { Authorization: "Bearer " + bearer, Accept: "text/event-stream" },
    signal,
  });
  if (!response.ok || response.body === null) {
    const body = await readBody(response);
    if (response.status === 401) {
      unauthenticated(failure(401, body));
    }
    throw failure(response.status, body);
  }
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let buffer = "";
  for (;;) {
    const { done, value } = await reader.read();
    if (done) {
      return;
    }
    buffer += decoder.decode(value, { stream: true }).replace(/\r\n?/g, "\n");
    if (buffer.length > MAX_FRAME_BYTES) {
      throw failure(0, null);
    }
    let end = buffer.indexOf("\n\n");
    while (end >= 0) {
      const frame = parseFrame(buffer.slice(0, end));
      buffer = buffer.slice(end + 2);
      if (frame !== null) {
        onFrame(frame);
      }
      end = buffer.indexOf("\n\n");
    }
  }
}

function parseFrame(block: string): StreamFrame | null {
  let event = "message";
  let id: string | null = null;
  const data: string[] = [];
  for (const line of block.split("\n")) {
    if (line === "" || line.startsWith(":")) {
      continue;
    }
    const colon = line.indexOf(":");
    const field = colon < 0 ? line : line.slice(0, colon);
    let value = colon < 0 ? "" : line.slice(colon + 1);
    if (value.startsWith(" ")) {
      value = value.slice(1);
    }
    if (field === "event") {
      event = value;
    } else if (field === "data") {
      data.push(value);
    } else if (field === "id") {
      id = value;
    }
  }
  return data.length === 0 ? null : { event, data: data.join("\n"), id };
}

// What a list answers: a page, or the bare list.
function itemsOf<T>(answer: Page<T> | T[]): T[] {
  return Array.isArray(answer) ? answer : answer.items;
}

// The exchange: the code and the secret for a token. Answers whether the
// Hub gave one, and keeps it.
async function exchangeCode(code: string, secret: string): Promise<boolean> {
  let response: Response;
  try {
    response = await fetch(hubOrigin + "/api/v1/auth/dashboard-token", {
      method: "POST",
      credentials: "omit",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ code, secret }),
    });
  } catch {
    return false;
  }
  const arrived = performance.now();
  if (!response.ok) {
    return false;
  }
  const body = (await readBody(response)) as {
    token?: unknown;
    expires_at?: unknown;
    expires_in?: unknown;
  } | null;
  if (body === null || typeof body !== "object" || typeof body.token !== "string") {
    return false;
  }
  setToken(body.token, lifeOf(response, body), arrived);
  return true;
}
