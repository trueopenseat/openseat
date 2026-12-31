// Drives a headless browser through a Phoenix LiveView project on a Hub that
// serves TLS with a certificate of the test's. See common/phoenix.rs, which
// decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   part      "counts": the counter over a WebSocket, and in a second browser
//             profile by long polling
//             "visit": one visit, by the browser profile kept in `state`
//             "path": the links, files and cookies of the project, which
//             all belong below the path of `space`
//             "held": a page that stays open until its LiveView is in another
//             version, by the same profile
//   space     the application's origin
//   user, password   an account of the Hub
//   hosts     the names to resolve to 127.0.0.1
//   state     the file with the cookies of the visitor
//   opened    a file to write when the page of "held" is open
//   stop      a file that ends the browser as soon as it is there
'use strict';

const fs = require('fs');
const { run, watchConsole } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);
const COUNTER = input.space + '/counter';

async function newContext(browser, options = {}) {
  const context = await browser.newContext({ ignoreHTTPSErrors: true, ...options });
  context.setDefaultTimeout(60000);
  return context;
}

// The generated app.js gives up a WebSocket after 2.5 seconds and begins to
// poll, which a busy machine reaches. Raises that limit alone, and counts in
// `out.raised` how often it was set.
async function patientWithWebSockets(context, out) {
  out.raised = 0;
  await context.exposeFunction('openseatRaised', () => { out.raised += 1; });
  await context.addInitScript(() => {
    const set = window.setTimeout;
    window.setTimeout = (action, after, ...rest) => {
      if (after === 2500) {
        window.openseatRaised();
        return set(action, 60000, ...rest);
      }
      return set(action, after, ...rest);
    };
  });
}

// Opens the counter, signing in at the Hub when it asks, and waits until
// LiveView is connected: only then does the page show the visits.
async function open(page) {
  await page.goto(COUNTER);
  if (page.url() !== COUNTER) {
    await page.fill('#username', input.user);
    await page.fill('#password', input.password);
    await page.click('button[type=submit]');
    await page.waitForURL(COUNTER);
  }
  await page.locator('#visits').waitFor();
}

async function shown(page) {
  const seen = {};
  for (const name of ['count', 'visitor', 'visits', 'version', 'instance']) {
    seen[name] = await page.locator('#' + name).innerText();
  }
  // Only a version that a test made has this one.
  const madeIn = page.locator('#made_in');
  if (await madeIn.count()) seen.made_in = await madeIn.innerText();
  return seen;
}

async function countTo(page, count) {
  await page.click('#up');
  await page.locator('#count').filter({ hasText: new RegExp(`^${count}$`) }).waitFor();
}

async function counts(browser, out, sockets) {
  const context = await newContext(browser);
  if (sockets) {
    await patientWithWebSockets(context, out);
  } else {
    // A network between the visitor and the Hub that lets no WebSocket
    // through: LiveView falls back by itself.
    await context.addInitScript(() => {
      window.WebSocket = class {
        constructor() { setTimeout(() => this.onerror && this.onerror(new Event('error')), 0); }
        close() {}
        send() {}
      };
    });
  }
  const page = await context.newPage();
  watchConsole(page, out);
  const seen = { sockets: [], polls: 0, failed: [], instances: [] };
  page.on('websocket', (ws) => seen.sockets.push(ws.url()));
  page.on('request', (r) => { if (r.url().includes('/live/longpoll')) seen.polls += 1; });
  page.on('response', (r) => { if (r.status() >= 400) seen.failed.push([r.status(), r.url()]); });
  const since = Date.now();
  await open(page);
  seen.opened_after_ms = Date.now() - since;
  Object.assign(seen, { before: (await shown(page)).count });
  for (const count of [1, 2, 3]) await countTo(page, count);
  const last = await shown(page);
  seen.after = last.count;
  seen.instances.push(last.instance);
  for (let i = 0; i < 5; i += 1) {
    await open(page);
    seen.instances.push((await shown(page)).instance);
  }
  // The page stays open: its instance is not the emptiest for the next one.
  return seen;
}

run(input.hosts, async (browser, out, step) => {
  // The test failed meanwhile: whatever is waited for here ends with an error.
  setInterval(() => { if (fs.existsSync(input.stop)) browser.close(); }, 250).unref();
  if (input.part === 'counts') {
    out.websocket = await counts(browser, out, true);
    step('counted over a WebSocket');
    out.longpoll = await counts(browser, out, false);
    step('counted by long polling');
    return;
  }
  const known = fs.existsSync(input.state) ? { storageState: input.state } : {};
  const context = await newContext(browser, known);
  await patientWithWebSockets(context, out);
  const page = await context.newPage();
  watchConsole(page, out);
  await open(page);
  step('opened the counter');
  if (input.part === 'path') {
    out.outside = [];
    page.on('request', (r) => {
      if (!r.url().startsWith(input.space + '/') && !r.url().startsWith('data:')) out.outside.push(r.url());
    });
    await page.reload();
    await page.locator('#visits').waitFor();
    out.broken_images = await page.locator('img').evaluateAll(
      (all) => all.filter((i) => !i.naturalWidth).map((i) => i.src));
    await page.locator('header a').first().click();
    await page.waitForLoadState('load');
    out.home = page.url();
    out.cookies = (await context.cookies()).map(({ name, path }) => ({ name, path }));
  } else if (input.part === 'visit') {
    await countTo(page, 1);
    Object.assign(out, await shown(page));
  } else {
    await countTo(page, 1);
    out.before = await shown(page);
    fs.writeFileSync(input.opened, '');
    // Nobody touches the page: LiveView finds the new version by itself.
    await page.locator('#version').filter({ hasNotText: out.before.version }).waitFor({ timeout: 900000 });
    step('the page is in another version');
    out.after = await shown(page);
    await countTo(page, 1);
    out.counted = (await shown(page)).count;
  }
  await context.storageState({ path: input.state });
});
