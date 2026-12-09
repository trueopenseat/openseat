// Runs the spikes in every browser this machine has (order 028).
//   SPIKE_SITE=<a name> SPIKE_OTHER_SITE=<another name> node run.mjs [chromium|chrome|firefox|webkit ...]
// The names are only mapped to this machine by the browser; give two names
// that are not under one registrable domain. CHROME_BIN names an installed
// Chrome for the kind `chrome`.
import { createRequire } from "node:module";
const { chromium, firefox, webkit } = createRequire(import.meta.url)("playwright");
import { spawn } from "node:child_process";
import { dirname } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const [H, D, O] = [18081, 18082, 18083];
const SITE = process.env.SPIKE_SITE, OTHER = process.env.SPIKE_OTHER_SITE;
if (!SITE || !OTHER) throw new Error("set SPIKE_SITE and SPIKE_OTHER_SITE");
const direct = `http://localhost:${H}`; // the runner itself uses no names
const hub = `http://hub.${SITE}:${H}`, dash = `http://dash.${SITE}:${D}`;
const other = `http://${OTHER}:${O}`;
const server = spawn("python3", [`${here}/servers.py`, H, D, O, SITE, OTHER], { stdio: ["ignore", "pipe", "inherit"] });
await new Promise((r) => server.stdout.once("data", r));

const rules = [`hub.${SITE}`, `dash.${SITE}`, OTHER].map((n) => `MAP ${n} localhost`).join(", ");
const wanted = process.argv.slice(2);
const kinds = [
  { name: "chromium", launch: () => chromium.launch({ args: [`--host-resolver-rules=${rules}`] }) },
  { name: "chrome", exe: process.env.CHROME_BIN,
    launch: () => chromium.launch({ executablePath: process.env.CHROME_BIN, args: ["--no-sandbox", `--host-resolver-rules=${rules}`] }) },
  { name: "firefox", launch: () => firefox.launch({ firefoxUserPrefs: { "network.dns.localDomains": `hub.${SITE},dash.${SITE},${OTHER}` } }) },
  { name: "webkit", launch: () => webkit.launch() },
].filter((k) => !wanted.length || wanted.includes(k.name));

const out = {};
for (const kind of kinds) {
  let browser;
  try { browser = await kind.launch(); } catch (e) {
    out[kind.name] = { notRun: String(e.message).split("\n")[0] }; continue; }
  await fetch(`${direct}/__reset`);
  const res = { version: browser.version() };
  const ctx = await browser.newContext();
  await ctx.addCookies([{ name: "session", value: "abc", url: hub }]); // signed in at the Hub
  const page = await ctx.newPage();
  await page.goto(`${dash}/#${hub}`);
  const call = (name, ...a) => page.evaluate(([n, a]) => window.spike[n](...a), [name, a]);
  // Q51
  res.q51 = { trustedTypes: await call("trustedTypesAvailable") };
  for (const n of ["routine", "badAttribute", "badLink", "innerHTML", "insertAdjacent", "outerHTML",
    "scriptText", "scriptSrc", "evaluate", "newFunction", "setTimeoutString", "otherPolicy",
    "declaredPolicy", "worker", "frame", "javascriptUrl", "connectElsewhere"]) res.q51[n] = await call(n);
  res.q51.stream = await call("stream");
  await page.waitForTimeout(500);
  res.q51.reports = await (await fetch(`${direct}/__reports`).catch(() => null))?.json().catch(() => "n/a");
  res.q51.injected = await page.evaluate(() => ({ ran: window.__ran, t: window.__t, j: window.__j, foreign: window.__foreign_script_ran }));
  // Q52, from the dashboard's origin
  res.q52 = {
    token: await call("ping", { headers: { Authorization: "Bearer t" }, credentials: "omit" }),
    tokenJsonHeader: await call("ping", { headers: { Authorization: "Bearer t", "Content-Type": "application/json" }, method: "POST", body: "{}", credentials: "omit" }),
    withCredentials: await call("ping", { headers: { Authorization: "Bearer t" }, credentials: "include" }),
    credentialsSimple: await call("ping", { credentials: "include" }),
    noCredentialsNoHeader: await call("ping", { credentials: "omit" }),
    consentByScript: await call("consent"),
  };
  // Q52, from a foreign origin
  const foreign = await ctx.newPage();
  await foreign.goto(`${other}/`);
  const f = (init) => foreign.evaluate((a) => window.spike.call(a[0], a[1]), [`${hub}/api/v1/ping`, init]);
  res.q52.foreign = {
    token: await f({ headers: { Authorization: "Bearer t" }, credentials: "omit" }),
    simple: await f({ credentials: "omit" }),
    withCredentials: await f({ credentials: "include" }),
  };
  // Framing
  await foreign.setContent(`<iframe id=a src="${dash}/"></iframe><iframe id=b src="${hub}/auth/form"></iframe>`);
  await foreign.waitForTimeout(600);
  // A refused frame is shown by the browser as an error page of its own.
  res.q52.framing = foreign.frames().slice(1).map((fr) => fr.url().replace(/:\d+/, ""));
  // What the Hub saw
  const seen = await (await fetch(`${direct}/__seen`)).json();
  res.q52.hubSaw = seen.filter((s) => s.path !== "/__seen" && s.path !== "/__reports").map((s) =>
    `${s.method} ${s.path} origin=${s.origin ? s.origin.replace(/:\d+/, "") : "-"} cookie=${s.cookie ? "yes" : "no"} auth=${s.authorization ? "yes" : "no"}${s.answered ? " answered=" + s.answered : ""}`);
  out[kind.name] = res;
  await browser.close();
}
server.kill();
console.log(JSON.stringify(out, null, 1));
