// The probe's server: two origins on this machine, the dashboard's
// (dash.localhost), which serves the page and its files as §2.5 and §3.1 of the
// frontend design say, and the Hub's (localhost), a stub with fixed answers.
//
//   node serve.mjs --dir <an output of build.sh>
//     [--policy design|no-wasm-eval|no-wasm-connect] [--pad <bytes>]
//
// It prints one line of JSON with both origins. `--pad` adds a custom section of
// that many random bytes to the module, which no compression makes smaller.
import { createHash, randomBytes } from "node:crypto";
import { existsSync, readFileSync } from "node:fs";
import { createServer } from "node:http";
import { join } from "node:path";
import { parseArgs } from "node:util";
import { gzipSync } from "node:zlib";

const { values } = parseArgs({
  options: { dir: { type: "string" }, policy: { type: "string", default: "design" }, pad: { type: "string", default: "0" } },
});
const site = join(values.dir ?? "", "site");
if (values.dir === undefined || !existsSync(site)) {
  console.error(`no such directory: ${site}`);
  process.exit(1);
}
if (!["design", "no-wasm-eval", "no-wasm-connect"].includes(values.policy)) {
  console.error("--policy is design, no-wasm-eval or no-wasm-connect");
  process.exit(1);
}

// A number as WebAssembly writes it (LEB128).
function leb(n) {
  const bytes = [];
  do {
    bytes.push((n & 127) | (n > 127 ? 128 : 0));
    n >>>= 7;
  } while (n > 0);
  return Buffer.from(bytes);
}

function padded(module, bytes) {
  if (bytes === 0) {
    return module;
  }
  const name = Buffer.from("padding");
  const body = Buffer.concat([leb(name.length), name, randomBytes(bytes)]);
  return Buffer.concat([module, Buffer.from([0]), leb(body.length), body]);
}

const TYPES = { css: "text/css; charset=utf-8", js: "text/javascript; charset=utf-8", wasm: "application/wasm" };
const files = new Map();
const names = {};
for (const file of ["theme-init.js", "tokens.css", "app.css", "app.js", "app.wasm"]) {
  let raw = readFileSync(join(site, file));
  if (file === "app.wasm") {
    raw = padded(raw, Number(values.pad));
  }
  const dot = file.lastIndexOf(".");
  const hash = createHash("sha256").update(raw).digest("hex").slice(0, 16);
  names[file] = `/assets/${file.slice(0, dot)}.${hash}${file.slice(dot)}`;
  files.set(names[file], { type: TYPES[file.slice(dot + 1)], raw, gzip: gzipSync(raw, { level: 9 }) });
}

const origin = {};

function policy() {
  const evaluate = values.policy === "no-wasm-eval" ? "" : " 'wasm-unsafe-eval'";
  const module = values.policy === "no-wasm-connect" ? "" : ` ${origin.dashboard}${names["app.wasm"]}`;
  return [
    "default-src 'none'",
    `script-src 'self'${evaluate}`,
    "style-src 'self'",
    "img-src 'self'",
    "font-src 'self'",
    `connect-src ${origin.hub}${module}`,
    "base-uri 'none'",
    "form-action 'none'",
    "frame-ancestors 'none'",
    "frame-src 'none'",
    "worker-src 'none'",
    "object-src 'none'",
    "require-trusted-types-for 'script'",
    "trusted-types openseat-dash",
    "report-uri /csp-report",
  ].join("; ");
}

function send(request, response, status, headers, body) {
  const gzip = body.gzip !== undefined && /\bgzip\b/.test(request.headers["accept-encoding"] ?? "");
  const bytes = gzip ? body.gzip : body.raw;
  response.writeHead(status, {
    "x-content-type-options": "nosniff",
    "referrer-policy": "no-referrer",
    "cross-origin-resource-policy": "same-origin",
    vary: "Accept-Encoding",
    "content-length": bytes.length,
    ...(gzip ? { "content-encoding": "gzip" } : {}),
    ...headers,
  });
  response.end(request.method === "HEAD" ? undefined : bytes);
}

const dashboard = createServer((request, response) => {
  const path = request.url.split("?")[0];
  const file = files.get(path);
  if (file !== undefined) {
    send(request, response, 200, { "content-type": file.type, "cache-control": "public, max-age=31536000, immutable" }, file);
  } else if (path === "/") {
    let page = readFileSync(join(site, "index.html"), "utf8").replace("{{hub_origin}}", origin.hub);
    for (const [name, address] of Object.entries(names)) {
      page = page.replace(`{{${name}}}`, address);
    }
    const raw = Buffer.from(page);
    send(request, response, 200, {
      "content-type": TYPES.css.replace("css", "html"),
      "cache-control": "no-store",
      "content-security-policy": policy(),
      "cross-origin-opener-policy": "same-origin",
      "permissions-policy": "camera=(), microphone=(), geolocation=()",
      "x-frame-options": "DENY",
    }, { raw, gzip: gzipSync(raw, { level: 9 }) });
  } else {
    send(request, response, path === "/csp-report" ? 204 : 404, { "cache-control": "no-store" }, { raw: Buffer.alloc(0) });
  }
});

// ---- the stub of the Hub ---------------------------------------------------

const MARKUP = "<img src=x onerror=\"window.__pwned=1\">";
const uuid = (n) => `01890a5d-ac96-774b-bcce-${String(n).padStart(12, "0")}`;
const time = "2026-12-20T08:30:00.000Z";
const PERMISSIONS = ["space.open", "space.logs.read", "space.settings.read", "space.settings.edit", "space.secrets.edit", "space.deploy"];
const SPACES = [
  ["sales", "Sales", "serving", 4],
  ["markup", MARKUP, "crash_loop", 1],
  ["empty", null, "not_deployed", null],
].map(([name, title, state, version], i) => ({
  id: uuid(i + 1), name, type: "shiny-r", kind: "service", title, owner: "ada", owner_kind: "user", visibility: "private",
  url: `https://${name}.example.test/`, state, active_version: version, updated_at: time, created_at: time, revision: 1,
  my_role: "owner", my_permissions: PERMISSIONS,
}));
const INSTANCES = ["k3v7abcd2345", "m4w8bcde3456"].map((id, i) => ({
  id, version: 4, state: i === 0 ? "ready" : "draining", slots_in_use: i, slots: 20, started_at: time, spec_current: i === 0,
}));
const ANSWERS = {
  "/api/v1/users/me": {
    id: uuid(90), name: "ada", email: null, role: "admin", roles: [], disabled: false, must_change_password: false, groups: [],
    revision: 1, created_at: time, updated_at: time,
    permissions: ["server.spaces.create", "server.users.read", "server.groups.read", "server.status.read", "server.events.read"],
  },
  "/api/v1/meta": {
    server_version: "0.0.0", api_versions: ["v1"], project_schema_versions: [1], content_mode: "subdomain",
    content_domain: "example.test", features: [], galaxies: true,
  },
  "/api/v1/spaces": { items: SPACES, next: null },
  "/api/v1/spaces/sales": {
    ...SPACES[0], next_probe_at: null, unprotected: [],
    settings: { capacity: { max_instances: 3 }, session: { pass_authorization: true }, launch: { env: { REPORT_DIR: MARKUP } } },
  },
  "/api/v1/spaces/sales/instances": { items: INSTANCES, next: null },
  "/api/v1/spaces/sales/secrets": { items: [{ name: "DATABASE_URL", updated_at: time }], next: null, provided_by_hub: ["SECRET_KEY_BASE"] },
};

// What the stub gave: the code for a digest, and the tokens by their state.
const codes = new Map();
const tokens = new Map();
const digest = (secret) => createHash("sha256").update(secret).digest("base64url");

function token() {
  const value = `osd_${randomBytes(32).toString("base64url")}`;
  tokens.set(value, "good");
  return { token: value, expires_at: new Date(Date.now() + 600_000).toISOString(), expires_in: 600 };
}

async function bodyOf(request) {
  let text = "";
  for await (const chunk of request) {
    text += chunk;
  }
  return text;
}

const hub = createServer(async (request, response) => {
  const url = new URL(request.url, origin.hub);
  const cors = { "access-control-allow-origin": origin.dashboard, vary: "Origin", "cache-control": "no-store" };
  const json = (status, value) => {
    response.writeHead(status, { ...cors, "content-type": "application/json" });
    response.end(JSON.stringify(value));
  };
  const refuse = (status, code, message) => json(status, { code, message });
  if (url.pathname === "/auth/dashboard") {
    const code = randomBytes(32).toString("base64url");
    codes.set(code, url.searchParams.get("challenge"));
    const fragment = new URLSearchParams({ code, state: url.searchParams.get("state") ?? "" });
    response.writeHead(303, { location: `${origin.dashboard}/#${fragment}`, "cache-control": "no-store" });
    return response.end();
  }
  if (url.pathname.startsWith("/auth/")) {
    response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
    return response.end("<!doctype html><title>The Hub</title><h1>A page of the Hub</h1>");
  }
  if (request.headers.origin !== undefined && request.headers.origin !== origin.dashboard) {
    return refuse(403, "auth.forbidden", "Another origin.");
  }
  if (request.method === "OPTIONS") {
    response.writeHead(204, {
      ...cors,
      "access-control-allow-methods": "GET, POST",
      "access-control-allow-headers": "authorization, content-type",
      "access-control-max-age": "600",
    });
    return response.end();
  }
  if (url.pathname === "/api/v1/auth/dashboard-token") {
    const { code, secret } = JSON.parse(await bodyOf(request));
    const challenge = codes.get(code);
    codes.delete(code);
    return challenge !== undefined && digest(String(secret)) === challenge
      ? json(200, token())
      : refuse(401, "auth.unauthenticated", "The code is not good.");
  }
  const bearer = (request.headers.authorization ?? "").replace(/^Bearer /, "");
  if (tokens.get(bearer) !== "good") {
    return refuse(401, "auth.unauthenticated", "Sign in first.");
  }
  if (url.pathname === "/api/v1/auth/dashboard-token/renew") {
    tokens.set(bearer, "renewed");
    return json(200, token());
  }
  if (request.method === "POST" && url.pathname === "/api/v1/reviews") {
    const asked = JSON.parse(await bodyOf(request));
    return json(201, {
      id: "r1", space: asked.space, state: "pending", created_at: time, expires_at: time, changes: [], page: "/auth/review/r1",
      strength: "strong",
    });
  }
  if (url.pathname === "/api/v1/spaces/sales/logs") {
    response.writeHead(200, { ...cors, "content-type": "text/event-stream" });
    const line = (n, stream, text) => {
      const data = { at: time, instance: INSTANCES[n % 2].id, stream, text };
      response.write(`event: line\ndata: ${JSON.stringify(data)}\n\n`);
    };
    line(0, "stdout", "first line");
    line(1, "stderr", `an error ${MARKUP}`);
    setTimeout(() => line(0, "stdout", "a later line \u001b[31m"), 200);
    return undefined;
  }
  const answer = ANSWERS[url.pathname];
  if (answer === undefined) {
    return refuse(404, "space.not_found", `There is no such space. ${MARKUP}`);
  }
  const q = url.searchParams.get("q");
  return json(200, q === null ? answer : { ...answer, items: answer.items.filter((s) => s.name.includes(q)) });
});

const listen = (server) => new Promise((done) => server.listen(0, "127.0.0.1", () => done(server.address().port)));
origin.dashboard = `http://dash.localhost:${await listen(dashboard)}`;
origin.hub = `http://localhost:${await listen(hub)}`;
console.log(JSON.stringify(origin));
