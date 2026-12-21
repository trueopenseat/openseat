// Search check of the built site, in a real browser, with no network (the theme's serve.mjs).
// Run after `site/build.sh` (which runs Pagefind):
//   NODE_PATH="$(npm root -g)" node site/checks/search.mjs --dir <out>/dev
// <out>/dev is the built site of the version `dev`, built for the address https://docs.example.test/dev/.
import { createRequire } from "node:module";
import { resolve } from "node:path";
import { CHECK_ROOT, open } from "../themes/site-theme/checks/serve.mjs";

const require = createRequire(import.meta.url);
const { chromium } = require("playwright");

const argDir = process.argv.indexOf("--dir");
if (argDir < 0 || !process.argv[argDir + 1]) {
  console.error("usage: node site/checks/search.mjs --dir <built site of dev>");
  process.exit(2);
}
const dir = resolve(process.argv[argDir + 1]);

const checks = [];
const check = (name, fn) => checks.push([name, fn]);
const expect = (cond, detail) => { if (!cond) throw new Error(detail); };

let browser;
async function results(page, query) {
  page.setDefaultTimeout(8000);
  await page.locator("#q").fill(query);
  await page.waitForSelector("#search-results a");
  return page.locator("#search-results a").evaluateAll((as) => as.map((a) => a.getAttribute("href")));
}

// `first`: the address of the page that must come first. `within`: an address that must be among
// the first `n` results (the pages that say the most about the word come before the page that
// uses it once).
function expectFirst(query, first, within = [], n = 5) {
  check(`"${query}" finds ${first} first`, async () => {
    const s = await open(browser, { dir });
    await s.page.goto(`${CHECK_ROOT}dev/`);
    const hrefs = await results(s.page, query);
    expect(hrefs[0] === first, `the first result is ${hrefs[0]}; all: ${hrefs.slice(0, n).join(" ")}`);
    for (const w of within) {
      expect(hrefs.slice(0, n).includes(w), `${w} is not in the first ${n} results: ${hrefs.slice(0, n).join(" ")}`);
    }
    expect(s.outside.length === 0, `a request left the site: ${s.outside.join(" ")}`);
    await s.context.close();
  });
}

expectFirst("init-admin", "/dev/reference/cli/", ["/dev/start/install/"]);
// `restore.lockfile_outdated` has no entry in docs/troubleshooting.md yet; `auth.forbidden` has.
expectFirst("auth.forbidden", "/dev/reference/error-codes/", ["/dev/reference/troubleshooting/#authforbidden"]);

check("search works at 320 px with the keyboard alone", async () => {
  const s = await open(browser, { dir, width: 320 });
  const { page } = s;
  await page.goto(`${CHECK_ROOT}dev/start/install/`);
  await page.keyboard.press("/");
  expect(await page.evaluate(() => document.activeElement.id === "q"), "/ did not focus the field");
  await page.keyboard.type("init-admin");
  await page.waitForSelector("#search-results a");
  await page.keyboard.press("ArrowDown");
  expect(await page.evaluate(() => document.activeElement.closest("#search-results") !== null), "ArrowDown did not reach the results");
  const before = page.url();
  await Promise.all([page.waitForURL((u) => u.href !== before), page.keyboard.press("Enter")]);
  await page.waitForLoadState("load");
  expect(page.url().startsWith(CHECK_ROOT + "dev/"), `Enter went to ${page.url()}`);
  expect(!(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth)), "the page scrolls sideways");
  await s.context.close();
});

browser = await chromium.launch();
let failed = 0;
for (const [name, fn] of checks) {
  try { await fn(); console.log(`ok   ${name}`); }
  catch (e) { failed++; console.log(`FAIL ${name}: ${e.message}`); }
}
await browser.close();
if (failed) { console.log(`${failed} check(s) failed`); process.exit(1); }
console.log("All checks passed");
