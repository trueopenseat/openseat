// What the checks share: the options, the server of the probe, and a browser.
import { spawn } from "node:child_process";
import { createRequire } from "node:module";
import { once } from "node:events";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";

// Playwright is not a dependency of the repository: it is found by NODE_PATH.
export const playwright = createRequire(import.meta.url)("playwright");

// The options `--dir` (an output of build.sh) and those of the check.
export function options(more = {}) {
  const { values } = parseArgs({ options: { dir: { type: "string" }, browser: { type: "string", default: "chromium" }, ...more } });
  if (values.dir === undefined) {
    throw new Error("usage: --dir <an output of build.sh>");
  }
  if (!["chromium", "firefox", "webkit"].includes(values.browser)) {
    throw new Error("--browser is chromium, firefox or webkit");
  }
  return values;
}

// Starts serve.mjs; answers its two origins and how to end it.
export async function serve(...args) {
  const child = spawn(process.execPath, [fileURLToPath(new URL("../serve.mjs", import.meta.url)), ...args], {
    stdio: ["ignore", "pipe", "inherit"],
  });
  const line = await Promise.race([
    once(child.stdout, "data").then(([data]) => String(data)),
    once(child, "exit").then(([code]) => {
      throw new Error(`serve.mjs ended with ${code}`);
    }),
  ]);
  return { ...JSON.parse(line), stop: () => child.kill() };
}

// Starts a browser that knows the dashboard's name as this machine. Chromium
// resolves names under `localhost` itself; WebKit asks the system.
export async function launch(name) {
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !/^(https?|all)_proxy$/i.test(key)));
  if (name === "chromium") {
    // Chromium refuses its sandbox when it runs as root.
    const args = ["--no-proxy-server", ...(process.getuid() === 0 ? ["--no-sandbox"] : [])];
    return playwright.chromium.launch({ env, args });
  }
  const firefoxUserPrefs = { "network.proxy.type": 0, "network.dns.localDomains": "dash.localhost" };
  return playwright[name].launch(name === "firefox" ? { env, firefoxUserPrefs } : { env });
}

// A page that keeps what the policy refused, as the browser reports it.
export async function open(browser) {
  const context = await browser.newContext({ viewport: { width: 1280, height: 800 } });
  context.setDefaultTimeout(15_000);
  const page = await context.newPage();
  await page.addInitScript(() => {
    window.__violations = [];
    document.addEventListener("securitypolicyviolation", (e) => {
      window.__violations.push(`${e.violatedDirective} ${e.blockedURI} ${e.sample}`);
    });
  });
  page.errors = [];
  page.on("pageerror", (e) => page.errors.push(String(e)));
  return page;
}

export const violations = (page) => page.evaluate(() => window.__violations);

export function check(what, holds) {
  if (!holds) {
    throw new Error(`failed: ${what}`);
  }
  console.log(`ok ${what}`);
}
