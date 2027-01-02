// The page is made by the module, under the dashboard's whole policy.
import { check, launch, open, options, serve, violations } from "./browser.mjs";

const { dir, browser: name } = options();
const server = await serve("--dir", dir);
const browser = await launch(name);
try {
  const page = await open(browser);
  // The Hub is not asked: what is looked at is the page before there is a token.
  await page.route(`${server.hub}/**`, (route) => route.fulfill({ status: 204 }));
  await page.goto(`${server.dashboard}/`);
  await page.getByRole("heading", { name: "OpenSeat dashboard", level: 1 }).waitFor();
  check("the module makes the first heading", true);
  check("the policy refused nothing", (await violations(page)).length === 0);
  check("the page has no error", page.errors.length === 0);
} finally {
  await browser.close();
  server.stop();
}
