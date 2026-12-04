// What the driver scripts of the stage 2a browser tests share: starting
// Chromium, and printing what was observed as one JSON object whatever
// happens. The Rust test decides; a script only observes.
'use strict';

const { chromium } = require('playwright');

// Starts Chromium. `hosts` are names to resolve to 127.0.0.1, and
// `extraArgs` more switches for Chromium. No name of
// the test resolves; all of them are this machine. A proxy named by the
// environment must not be asked for them: Chromium sends WebSockets to
// such a proxy even when it is told to use none, so the variables are
// kept from it as well.
async function launch(hosts, out, extraArgs = []) {
  const args = ['--no-proxy-server', ...extraArgs];
  if (hosts.length > 0) {
    args.push(`--host-resolver-rules=${hosts.map((h) => `MAP ${h} 127.0.0.1`).join(', ')}`);
  }
  const env = Object.fromEntries(Object.entries(process.env)
    .filter(([name]) => !/^(https?|all)_proxy$/i.test(name)));
  try {
    return await chromium.launch({ args, env });
  } catch (error) {
    // Chromium refuses its sandbox when it runs as root.
    out.launched_without_sandbox = String(error).split('\n')[0];
    return await chromium.launch({ args: [...args, '--no-sandbox'], env });
  }
}

// Runs `body(browser, out, step)` and prints `out`. On a failure it adds
// the error and where each page was.
function run(hosts, body, extraArgs = []) {
  const out = { steps: [], console_errors: [] };
  const step = (name) => out.steps.push(name);
  (async () => {
    const browser = await launch(hosts, out, extraArgs);
    try {
      out.browser = browser.version();
      await body(browser, out, step);
      out.ok = true;
    } catch (error) {
      out.ok = false;
      out.error = String(error && error.stack ? error.stack : error);
      out.pages = [];
      for (const context of browser.contexts()) {
        for (const page of context.pages()) {
          const text = await page.evaluate(() => document.body.innerText).catch(() => '');
          out.pages.push({ url: page.url(), text: text.slice(0, 600) });
        }
      }
    } finally {
      await browser.close();
    }
    process.stdout.write(JSON.stringify(out));
    process.exit(out.ok ? 0 : 1);
  })();
}

// Collects what the browser itself objects to, which it says on the
// console only.
function watchConsole(page, out) {
  page.on('console', (message) => {
    if (message.type() === 'error') {
      out.console_errors.push(message.text());
    }
  });
}

// The cookies as the browser holds them.
async function cookies(context) {
  return (await context.cookies()).map((c) => ({
    name: c.name,
    domain: c.domain,
    path: c.path,
    httpOnly: c.httpOnly,
    secure: c.secure,
    sameSite: c.sameSite,
  }));
}

module.exports = { run, watchConsole, cookies };
