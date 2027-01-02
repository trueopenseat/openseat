// The way through the Hub to the list of spaces, and M13: a test can wrap
// `fetch` before the page's own code runs, as `dashboard_token_life.cjs` does.
import { check, launch, open, options, serve, violations } from "./browser.mjs";

const { dir, browser: name } = options();
const server = await serve("--dir", dir);
const browser = await launch(name);

// Opens the dashboard at `address` and waits for the list. `life` is written
// over `expires_in` in the exchange's answer; `null` takes it out.
async function signIn(address, life) {
  const page = await open(browser);
  page.renewals = [];
  page.on("request", (r) => {
    if (r.url().endsWith("/api/v1/auth/dashboard-token/renew") && r.method() === "POST") {
      page.renewals.push(r.url());
    }
  });
  if (life !== undefined) {
    await page.addInitScript((life) => {
      const original = window.fetch;
      window.fetch = async (...args) => {
        const response = await original(...args);
        const url = typeof args[0] === "string" ? args[0] : args[0].url;
        if (!url.endsWith("/api/v1/auth/dashboard-token")) {
          return response;
        }
        const body = await response.json();
        window.__exchange = body.expires_in;
        if (life === null) {
          delete body.expires_in;
        } else {
          body.expires_in = life;
        }
        return new Response(JSON.stringify(body), { status: response.status, headers: { "Content-Type": "application/json" } });
      };
    }, life);
  }
  // Firefox calls the page's own trip an interruption of this navigation.
  await page.goto(`${server.dashboard}/${address}`).catch((e) => {
    if (!/interrupted/.test(String(e))) throw e;
  });
  return page;
}

// Makes one call, seven seconds after the exchange.
async function callLater(page) {
  await page.getByRole("heading", { name: "Spaces", level: 1 }).waitFor();
  check("the exchange's answer went through the wrapped fetch", (await page.evaluate(() => window.__exchange)) === 600);
  await page.waitForTimeout(7000);
  await page.getByRole("textbox", { name: "Search spaces" }).fill("sales");
  await page.locator("#view li.row").nth(1).waitFor({ state: "detached" });
  await page.getByText("1 space.").waitFor();
}

try {
  const page = await signIn("");
  await page.getByRole("heading", { name: "Spaces", level: 1 }).waitFor();
  await page.locator("#view li.row").nth(2).waitFor();
  check("the address holds no code", /\/#\/$/.test(page.url()));
  const kept = await page.evaluate(() => JSON.stringify([{ ...sessionStorage }, { ...localStorage }, document.cookie]));
  check("the storage and the cookies hold no token and no trip", kept === '[{},{},""]');
  check("a title with markup is text", (await page.evaluate(() => document.querySelectorAll("img").length)) === 0);
  check("the title is shown as it is", await page.getByText("<img src=x onerror=", { exact: false }).first().isVisible());
  check("the list says what it holds", (await page.locator("p.sub[aria-live]").innerText()) === "3 spaces. 1 needs attention.");
  await page.getByRole("button", { name: "Needs attention" }).click();
  await page.locator("#view li.row").nth(1).waitFor({ state: "detached" });
  check("a filter chooses among the rows", (await page.locator("#view li.row").count()) === 1);
  check("the sidebar marks the list", (await page.locator("#top a[aria-current]").innerText()) === "Spaces");
  check("an ordinary token is not renewed", page.renewals.length === 0);
  check("the policy refused nothing", (await violations(page)).length === 0);
  check("the page has no error", page.errors.length === 0);

  const other = await signIn("#/nowhere");
  await other.getByRole("heading", { name: "Not found", level: 1 }).waitFor();
  check("the trip comes back to the screen it left", other.url().endsWith("#/nowhere"));

  const short = await signIn("", 125);
  await callLater(short);
  check("a token that lives 125 seconds is renewed once", short.renewals.length === 1);
  const unsaid = await signIn("", null);
  await callLater(unsaid);
  check("a token that says nothing of its life is not renewed", unsaid.renewals.length === 0);
} finally {
  await browser.close();
  server.stop();
}
