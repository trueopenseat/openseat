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

let token: string | null = null;
let expiresAt = 0;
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

function setToken(value: string, expires: string): void {
  token = value;
  const at = Date.parse(expires);
  expiresAt = Number.isNaN(at) ? Date.now() + 600_000 : at;
}

function forgetToken(): void {
  token = null;
  expiresAt = 0;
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
  const text = await response.text();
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
// that comes meanwhile waits for it.
function renew(): Promise<void> {
  if (renewing !== null) {
    return renewing;
  }
  const current = token;
  const run = async (): Promise<void> => {
    if (current === null) {
      return;
    }
    const response = await fetch(hubOrigin + "/api/v1/auth/dashboard-token/renew", {
      method: "POST",
      credentials: "omit",
      headers: { Authorization: "Bearer " + current },
    });
    const body = await readBody(response);
    if (!response.ok) {
      forgetToken();
      throw failure(response.status, body);
    }
    const answer = body as { token?: unknown; expires_at?: unknown };
    if (typeof answer.token !== "string" || typeof answer.expires_at !== "string") {
      forgetToken();
      throw failure(response.status, null);
    }
    setToken(answer.token, answer.expires_at);
  };
  renewing = run().finally(() => {
    renewing = null;
  });
  return renewing;
}

async function fresh(): Promise<string> {
  if (renewing !== null) {
    await renewing;
  } else if (token !== null && Date.now() > expiresAt - RENEW_BEFORE_MS) {
    await renew();
  }
  if (token === null) {
    throw failure(401, null);
  }
  return token;
}

// A call. Answers the body of a success; throws an `ApiFailure` otherwise.
async function call<T>(path: string): Promise<T> {
  let bearer: string;
  try {
    bearer = await fresh();
  } catch (e) {
    return unauthenticated(e);
  }
  const response = await fetch(hubOrigin + path, {
    method: "GET",
    credentials: "omit",
    headers: { Authorization: "Bearer " + bearer },
  });
  const body = await readBody(response);
  if (response.status === 401) {
    return unauthenticated(failure(401, body));
  }
  if (!response.ok) {
    throw failure(response.status, body);
  }
  return body as T;
}

function unauthenticated(e: unknown): never {
  forgetToken();
  onUnauthenticated();
  throw e;
}

// Frames of a followed stream (server-sent events, read from the body
// because an `EventSource` cannot send a header). Calls `onFrame` for each
// frame until the stream ends or `signal` is aborted.
async function follow(
  path: string,
  signal: AbortSignal,
  onFrame: (frame: StreamFrame) => void,
): Promise<void> {
  const bearer = await fresh();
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
  const response = await fetch(hubOrigin + "/api/v1/auth/dashboard-token", {
    method: "POST",
    credentials: "omit",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ code, secret }),
  });
  if (!response.ok) {
    return false;
  }
  const body = (await response.json()) as { token?: unknown; expires_at?: unknown };
  if (typeof body.token !== "string" || typeof body.expires_at !== "string") {
    return false;
  }
  setToken(body.token, body.expires_at);
  return true;
}
