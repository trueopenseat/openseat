// What the driver scripts of the stage 2a browser tests share: starting
// the browser (Chromium unless chosen otherwise), and printing what was observed as one JSON object whatever
// happens. The Rust test decides; a script only observes.
'use strict';

const playwright = require('playwright');

// Which browser the scripts drive: OPENSEAT_TEST_BROWSER is chromium (the
// default), firefox or webkit. Any other value is an error, not a fallback.
function browserName() {
  const name = process.env.OPENSEAT_TEST_BROWSER || 'chromium';
  if (!['chromium', 'firefox', 'webkit'].includes(name)) {
    throw new Error(`OPENSEAT_TEST_BROWSER=${name}: expected chromium, firefox or webkit`);
  }
  return name;
}

// Starts the chosen browser. `hosts` are names to resolve to 127.0.0.1,
// and `extraArgs` more switches for Chromium (the others ignore them). No
// name of the test resolves; all of them are this machine. A proxy named
// by the environment must not be asked for them: Chromium sends WebSockets
// to such a proxy even when it is told to use none, so the variables are
// kept from every browser. Firefox maps names through its own preference;
// WebKit has no such switch, so a test that needs names fails there.
async function launch(hosts, out, extraArgs = []) {
  const name = browserName();
  const env = Object.fromEntries(Object.entries(process.env)
    .filter(([key]) => !/^(https?|all)_proxy$/i.test(key)));
  if (name === 'firefox') {
    return await playwright.firefox.launch({
      env,
      firefoxUserPrefs: {
        'network.proxy.type': 0,
        'network.dns.localDomains': hosts.join(','),
      },
    });
  }
  if (name === 'webkit') {
    if (hosts.length > 0) {
      throw new Error('WebKit cannot map host names to this machine; run this test in chromium or firefox');
    }
    return await playwright.webkit.launch({ env });
  }
  const args = ['--no-proxy-server', ...extraArgs];
  if (hosts.length > 0) {
    args.push(`--host-resolver-rules=${hosts.map((h) => `MAP ${h} 127.0.0.1`).join(', ')}`);
  }
  try {
    return await playwright.chromium.launch({ args, env });
  } catch (error) {
    // Chromium refuses its sandbox when it runs as root.
    out.launched_without_sandbox = String(error).split('\n')[0];
    return await playwright.chromium.launch({ args: [...args, '--no-sandbox'], env });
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
      out.browser_name = browserName();
      await body(browser, out, step);
      out.ok = true;
    } catch (error) {
      out.ok = false;
      out.error = String(error && error.stack ? error.stack : error);
      out.pages = [];
      for (const context of browser.contexts()) {
        for (const page of context.pages()) {
          const text = await page.evaluate(() => document.body.innerText).catch(() => '');
          out.pages.push({ url: page.url(), text: text.slice(0, 4000) });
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
    // Firefox reports, as an error of the page, that the page's policy
    // (default-src 'none') refused the favicon its own browser asked for.
    // The page asked for nothing; that is not what these tests look for.
    if (message.type() === 'error' && !message.text().includes('FaviconLoader')) {
      out.console_errors.push(message.text());
    }
  });
}

// Whether a failed request was ended by the page or the browser itself (a
// followed stream a screen change or a reload stops), as each browser says
// it: Chromium ERR_ABORTED, Firefox NS_BINDING_ABORTED, WebKit "cancelled"
// or "interrupted".
function endedByThePage(why) {
  return /ERR_ABORTED|NS_BINDING_ABORTED|cancelled|interrupted/i.test(String(why));
}

// Opens the dashboard's first address. The page sends the browser to the
// Hub and back at once (the sign-in exchange), which Firefox reports as the
// first navigation being interrupted by another; that is the page working,
// and the caller waits for what it needs to see.
async function enter(page, url) {
  try {
    await page.goto(url);
  } catch (error) {
    if (!/interrupted by another navigation/.test(String(error))) throw error;
  }
}

// The first visit of a signed-in person to the dashboard: `enter`, then wait
// until the sign-in return (`#code=...&state=...`) has landed and the dashboard
// has put its own address (`#/...`) in its place, so that the next navigation
// is not taken for the interruption of this one.
async function signedInVisit(page, url) {
  await enter(page, url);
  await page.waitForFunction(() => window.location.hash.startsWith('#/'));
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

// The link to a space in the list: the row whose second line holds the name.
function spaceLink(page, name) {
  const row = page.locator('#view li.row').filter({ has: page.locator('bdi', { hasText: new RegExp('^' + name.replace(/[.*+?^${}()|[\]\\]/g, '\\$&') + '$') }) });
  return row.locator('a.nm-link');
}

// A part or a screen of a space, by the word on its link. A screen of the
// second row is reached through its part.
const PART_OF = {
  Status: 'Overview', Versions: 'Deploys', Deployments: 'Deploys', Source: 'Deploys', Runs: 'Deploys', Schedule: 'Deploys',
  Addresses: 'Access', Parameters: 'Settings', Secrets: 'Settings', Integrations: 'Settings', Mail: 'Settings', Notifications: 'Settings',
};
async function openTab(page, label) {
  const parts = page.locator('nav[aria-label="Parts of the space"]');
  const part = PART_OF[label];
  if (part === undefined) {
    await parts.getByRole('link', { name: label, exact: true }).click();
    return;
  }
  const row = page.locator('nav.more:not([hidden])').getByRole('link', { name: label, exact: true });
  if (!(await row.count())) {
    await parts.getByRole('link', { name: part, exact: true }).click();
    await parts.locator('a[aria-current]').filter({ hasText: part }).waitFor();
  }
  // A part with one screen has no second row: the part was the screen. Any
  // other part has the row, and the link must be in it.
  if (await page.locator('nav.more:not([hidden])').count()) {
    await row.waitFor();
    await row.click();
  }
}

// The parts of a space, and, apart from them, the screens each holds (the
// links of the second rows, those of the parts not shown included). A part may
// share its name with a screen (Access, Settings, Logs): the two lists keep them
// apart.
function partsOfSpace(page) {
  return page.evaluate(() => Array.from(document.querySelectorAll('nav[aria-label="Parts of the space"] a')).map((a) => a.textContent));
}
function screensOfSpace(page) {
  return page.evaluate(() => Array.from(document.querySelectorAll('nav.more a')).map((a) => a.textContent));
}

// The control of a state that lasts (FE-43), by its legend. It is as the design
// has it: the state `now` is chosen and is the only one named as current, and
// Save cannot be used. The page says the outcome of a change before it has drawn
// the control again, so this waits for it, at most ten seconds.
async function stateShown(page, legend, now) {
  const group = page.getByRole('group', { name: legend, exact: true });
  const save = page.getByRole('button', { name: 'Save: ' + legend, exact: true });
  const wanted = JSON.stringify({ marked: [now], chosen: [now], save: false });
  const until = Date.now() + 10000;
  for (;;) {
    await group.waitFor();
    // Read in one go, for the page can draw the control again at any time.
    const seen = JSON.stringify(await page.evaluate((name) => {
      const sets = Array.from(document.querySelectorAll('fieldset')).filter((f) => f.querySelector('legend')?.textContent === name);
      const named = (selector) => sets.flatMap((f) => Array.from(f.querySelectorAll(selector))).map((l) => l.querySelector('.nm').firstChild.textContent);
      const button = Array.from(document.querySelectorAll('button')).find((b) => b.getAttribute('aria-label') === 'Save: ' + name);
      return { marked: named('label:has(.now)'), chosen: named('label:has(:checked)'), save: button ? !button.disabled : null };
    }, legend));
    if (seen === wanted) return { group, save };
    if (Date.now() > until) throw new Error(`${legend}: expected ${now} as the state the Hub has, seen ${seen}`);
    await page.waitForTimeout(50);
  }
}

// Chooses another state and saves it. Until then the state the Hub has keeps its
// mark, and going back to it takes the use of Save away again.
async function setState(page, legend, now, next) {
  const { group, save } = await stateShown(page, legend, now);
  const radio = (title) => group.getByRole('radio', { name: new RegExp('^' + title + '( current)?( |$)') });
  await radio(next).check();
  if (!(await save.isEnabled())) throw new Error(`${legend}: Save cannot be used after ${next} was chosen`);
  await radio(now).check();
  await stateShown(page, legend, now);
  await radio(next).check();
  const marked = await group.locator('label:has(.now) .nm').evaluateAll((all) => all.map((n) => n.firstChild.textContent));
  if (marked.join() !== now) throw new Error(`${legend}: ${marked} is marked, not ${now}`);
  await save.click();
}

// Makes the Hub refuse one call, as it refuses a change that cannot be made.
async function refuse(page, address) {
  await page.route(address, (route) => (route.request().method() !== 'POST' ? route.continue() : route.fulfill({
    status: 409,
    headers: { 'access-control-allow-origin': '*' },
    contentType: 'application/json',
    body: JSON.stringify({ code: 'conflict.revision', message: 'Refused by the test.' }),
  })));
}

module.exports = { stateShown, setState, refuse, signedInVisit, openTab, partsOfSpace, screensOfSpace, spaceLink, browserName, run, watchConsole, cookies, endedByThePage, enter };
