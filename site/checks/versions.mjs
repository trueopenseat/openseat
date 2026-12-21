// Versions check of an assembled site, in a real browser, with no network (the theme's serve.mjs).
// <out> holds the built versions `dev` and `0.1` (built for https://docs.example.test/) and the files
// of `cargo xtask site-assemble`:
//   NODE_PATH="$(npm root -g)" node site/checks/versions.mjs --dir <out> [--release 0.1]
// `--release` names the one built release (default 0.1).
import { createRequire } from "node:module";
import { cpSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { CHECK_ROOT, open } from "../themes/site-theme/checks/serve.mjs";

const require = createRequire(import.meta.url);
const { chromium } = require("playwright");

const argDir = process.argv.indexOf("--dir");
if (argDir < 0 || !process.argv[argDir + 1]) {
  console.error("usage: node site/checks/versions.mjs --dir <assembled site>");
  process.exit(2);
}
const argRel = process.argv.indexOf("--release");
const REL = argRel > 0 ? process.argv[argRel + 1] : "0.1";
const source = resolve(process.argv[argDir + 1]);
// A copy in which the page `start/install/` is missing from version 0.1.
const dir = mkdtempSync(join(tmpdir(), "versions-check-"));
cpSync(source, dir, { recursive: true });
rmSync(join(dir, REL, "start/install"), { recursive: true });

const checks = [];
const check = (name, fn) => checks.push([name, fn]);
const expect = (cond, detail) => { if (!cond) throw new Error(detail); };
const eq = (a, b, what) => expect(a === b, `${what}: expected ${JSON.stringify(b)}, got ${JSON.stringify(a)}`);

let browser;
const visit = async (url, opts = {}) => {
  const s = await open(browser, { dir, mount: "", ...opts });
  s.page.setDefaultTimeout(8000);
  await s.page.goto(url);
  return s;
};

check("versions.json lists dev and 0.1, and the root sends to the newest release", async () => {
  const j = JSON.parse(readFileSync(join(dir, "versions.json"), "utf8"));
  eq(j.newest, REL, "newest");
  eq(j.versions.map((v) => v.id).join(","), `dev,${REL}`, "versions");
  const root = readFileSync(join(dir, "index.html"), "utf8");
  expect(root.includes(`url=${CHECK_ROOT}${REL}/"`), "the root does not refresh to 0.1");
  eq(readFileSync(join(dir, "latest/index.html"), "utf8"), root, "latest");
});

check("the switcher lists the versions and keeps the path", async () => {
  // A page that both versions have.
  const { page, context } = await visit(`${CHECK_ROOT}dev/start/known-limitations/`);
  await page.waitForFunction((rel) => [...document.querySelectorAll("#version option")].some((o) => o.textContent === rel), REL);
  await page.selectOption("#version", { label: REL });
  await page.locator(".version-go").click();
  await page.waitForURL(`${CHECK_ROOT}${REL}/start/known-limitations/`);
  await context.close();
});

check("a page missing in the chosen version offers that version's home", async () => {
  const { page, context } = await visit(`${CHECK_ROOT}dev/start/install/`);
  await page.waitForFunction((rel) => [...document.querySelectorAll("#version option")].some((o) => o.textContent === rel), REL);
  await page.selectOption("#version", { label: REL });
  await page.locator(".version-go").click();
  await page.waitForURL(`${CHECK_ROOT}${REL}/start/install/`);
  const note = page.locator("#not-in-version");
  await note.waitFor({ state: "visible" });
  expect((await note.textContent()).includes(`This page is not in version ${REL}`), `the note does not name ${REL}`);
  eq(await note.locator("a").getAttribute("href"), `${CHECK_ROOT}${REL}/`, "the link to the home of 0.1");
  await context.close();
});

check("the 404 lists every version without scripts", async () => {
  const { page, context } = await visit(`${CHECK_ROOT}${REL}/start/install/`, { scripts: false });
  const hrefs = await page.locator("main a").evaluateAll((as) => as.map((a) => a.getAttribute("href")));
  for (const v of ["dev", REL]) expect(hrefs.includes(`${CHECK_ROOT}${v}/`), `no link to ${v}: ${hrefs.join(" ")}`);
  await context.close();
});

check("a version's own page is not served by the root 404", async () => {
  const { page, context, failed } = await visit(`${CHECK_ROOT}${REL}/start/known-limitations/`);
  eq(await page.locator("#not-in-version").count(), 0, "the 404 note on a page that exists");
  eq(failed.length, 0, `failed requests ${failed.join(" ")}`);
  await context.close();
});

browser = await chromium.launch();
let failed = 0;
for (const [name, fn] of checks) {
  try { await fn(); console.log(`ok   ${name}`); }
  catch (e) { failed++; console.log(`FAIL ${name}: ${e.message}`); }
}
await browser.close();
rmSync(dir, { recursive: true, force: true });
if (failed) { console.log(`${failed} check(s) failed`); process.exit(1); }
console.log("All checks passed");
