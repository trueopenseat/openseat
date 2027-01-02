// The policy of §3.1 in one engine (M2), what Trusted Types stop there (M3), and
// FE-13's components under it (M4). Prints one JSON object; the exit is 1 when
// the page or a component does not pass.
//
//   node checks/policy.mjs --browser chromium|firefox|webkit
//     --dir <build with the components> --reflect <build of `reflect`>
import { launch, open, options, serve, violations } from "./browser.mjs";

const { dir, browser: name, reflect } = options({ reflect: { type: "string" } });
if (reflect === undefined) {
  throw new Error("usage: --reflect <build.sh --package reflect>");
}
const browser = await launch(name);

// Opens an address of a build under a policy, and answers what `look` sees.
async function visit(of, policy, address, look) {
  const server = await serve("--dir", of, "--policy", policy);
  const page = await open(browser);
  try {
    // The Hub is not asked: these pages need no token.
    await page.route(`${server.hub}/**`, (route) => route.fulfill({ status: 204 }));
    await page.goto(`${server.dashboard}/${address}`);
    return await look(page);
  } finally {
    await page.context().close();
    server.stop();
  }
}

// Whether the module starts, or the page says that it could not.
async function starts(page) {
  const heading = page.getByRole("heading", { name: "OpenSeat dashboard", level: 1 });
  const note = page.locator("#not-started");
  await heading.or(note).waitFor();
  return { started: await heading.isVisible(), violations: await violations(page) };
}
const said = ({ started }) => (started ? "allowed" : "refused");

const FOREIGN = '<img src=x onerror="window.__pwned=1">';
async function component(page) {
  const done = page.locator("[data-done=yes]");
  const drawn = await done.waitFor({ timeout: 5000 }).then(() => true, () => false);
  const text = drawn ? await page.locator("#view").innerText() : "";
  return {
    rendered: drawn && text.includes(FOREIGN),
    elements_from_text: await page.locator("img").count(),
    violations: await violations(page),
    errors: page.errors,
  };
}

const out = { browser: name, version: browser.version() };
try {
  const whole = await visit(dir, "design", "", starts);
  out.rendered = whole.started;
  out.violations = whole.violations;
  const noEval = await visit(dir, "no-wasm-eval", "", starts);
  out.without_wasm_eval = said(noEval);
  const noConnect = await visit(dir, "no-wasm-connect", "", starts);
  out.without_wasm_connect = said(noConnect);
  out.refused_by = { wasm_eval: noEval.violations, wasm_connect: noConnect.violations };
  out.reflect_inner_html = await visit(reflect, "design", "", async (page) => {
    const mark = page.locator("[data-reflect]");
    await mark.waitFor();
    return mark.getAttribute("data-reflect");
  });
  // The same assignment by a script of the page.
  out.inner_html = await visit(dir, "design", "", (page) =>
    page.evaluate(() => {
      try {
        document.createElement("div").innerHTML = "<b>markup</b>";
        return "allowed";
      } catch {
        return "refused";
      }
    }));
  out.components = {};
  for (const [which, address] of Object.entries({ For: "for", Show: "show", Suspense: "suspense", ErrorBoundary: "error" })) {
    out.components[which] = await visit(dir, "design", `#/c/${address}`, component);
  }
} finally {
  await browser.close();
}
console.log(JSON.stringify(out, null, 2));
const clean = (c) => c.rendered && c.violations.length === 0;
const pass = clean(out)
  && out.without_wasm_eval === "refused"
  && out.without_wasm_connect === "refused"
  && Object.values(out.components).every((c) => clean(c) && c.elements_from_text === 0 && c.errors.length === 0);
process.exitCode = pass ? 0 : 1;
