// The two screens that are weighed besides the list work: a log that is
// followed, and the forms of the settings and the secrets.
//
//   node checks/samples.mjs --dir <build with list,sample-log,sample-form>
import { check, launch, open, options, serve, violations } from "./browser.mjs";

const { dir, browser: name } = options();
const server = await serve("--dir", dir);
const browser = await launch(name);
try {
  const page = await open(browser);
  const reviews = [];
  page.on("request", (r) => {
    if (r.method() === "POST" && r.url().endsWith("/api/v1/reviews")) {
      reviews.push(r.postDataJSON());
    }
  });
  await page.goto(`${server.dashboard}/#/spaces/sales/logs`);
  const log = page.getByRole("region", { name: "Log of all instances" });
  await log.getByText("a later line").waitFor();
  check("the lines arrive in their order", (await log.locator(":scope > span").count()) === 3);
  check("a control character is visible", (await log.innerText()).includes("a later line \u241b[31m"));
  await page.getByLabel("Standard error").uncheck();
  check("a stream is put away", (await log.locator(":scope > span").count()) === 2);
  await page.getByRole("textbox", { name: "Find in the loaded lines" }).fill("later");
  check("a search marks its hits", (await log.locator(".hit").innerText()) === "later");
  await page.getByRole("button", { name: "Stop following" }).click();
  await page.getByText("Stopped following.").waitFor();
  await page.getByRole("link", { name: /^k3v7abcd/ }).click();
  await page.getByRole("region", { name: "Instance k3v7abcd", exact: true }).waitFor();
  check("an instance has its header", true);

  await page.goto(`${server.dashboard}/#/spaces/sales/settings`);
  const field = page.getByLabel("New value of capacity.max_instances");
  await field.fill("many");
  await page.getByRole("button", { name: "Review the change to capacity.max_instances" }).click();
  await page.getByText("capacity.max_instances: Give a whole number.").waitFor();
  await field.fill("5");
  await page.getByRole("button", { name: "Review the change to capacity.max_instances" }).click();
  await page.getByRole("heading", { name: "A page of the Hub" }).waitFor();
  check("a setting goes to its review", reviews[0].changes[0].kind === "settings" && reviews[0].changes[0].settings.capacity.max_instances === 5);

  await page.goto(`${server.dashboard}/#/spaces/sales/settings`);
  const state = page.getByRole("group", { name: "Value of session.pass_authorization" });
  const save = page.getByRole("button", { name: "Save: Value of session.pass_authorization" });
  check("the state the Hub has is chosen, and Save cannot be used", (await state.getByRole("radio", { name: /^On/ }).isChecked()) && (await save.isDisabled()));
  await state.getByRole("radio", { name: "Off" }).check();
  check("another state can be saved", await save.isEnabled());

  await page.goto(`${server.dashboard}/#/spaces/sales/secrets`);
  await page.getByText("SECRET_KEY_BASE").waitFor();
  await page.getByText("Set a secret").click();
  await page.getByLabel("Name of the secret").fill("API_KEY");
  await page.getByLabel("Value of the secret").fill("a value");
  await page.getByRole("button", { name: "Review the change" }).click();
  await page.getByRole("heading", { name: "A page of the Hub" }).waitFor();
  check("a secret goes to its review", reviews[1].changes[0].kind === "secret_set" && reviews[1].changes[0].value === "a value");

  await page.goto(`${server.dashboard}/#/spaces/sales/secrets`);
  await page.getByText("SECRET_KEY_BASE").waitFor();
  check("foreign markup made no element", (await page.locator("img").count()) === 0);
  check("the policy refused nothing", (await violations(page)).length === 0);
  check("the page has no error", page.errors.length === 0);
} finally {
  await browser.close();
  server.stop();
}
