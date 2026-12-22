// Drives a headless browser through the log screen of a space (FE-P1): the
// header of one instance and the filter by stream. The Hub's answers for the
// instances and for the log are made by this script, as dashboard_kube.cjs
// does for the pods. See e2e_dashboard_browser.rs, which decides from what
// this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   part       "header" or "streams"
//   hub        the Hub's origin
//   dashboard  the dashboard's origin
//   owner      the session cookie, "name=value", of the owner of `space`
//   admin      the session cookie of an administrator
//   space      the name of the space
//   hostile    foreign text for a pod and a node
'use strict';

const { run, watchConsole, endedByThePage, enter } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

const FIRST = '3f2a19c0-1111-4222-8333-444455556666';
const SECOND = '9c1be5aa-1111-4222-8333-444455556666';

function cors() {
  return { 'access-control-allow-origin': input.dashboard };
}

function instances(withNode) {
  return [
    {
      id: FIRST, version: 2, state: 'serving', slots_in_use: 1, slots: 4,
      started_at: '2026-12-22T10:00:00Z', spec_current: true,
      pod: { name: input.hostile, phase: 'Running', created_at: '2026-12-22T10:00:00Z', seen_at: '2026-12-22T10:01:00Z', ...(withNode ? { node: input.hostile } : {}) },
    },
    {
      id: SECOND, version: 1, state: 'draining', slots_in_use: 0, slots: 4,
      started_at: '2026-12-22T09:00:00Z', spec_current: false,
    },
  ];
}

// One line of the log, as the Hub frames it.
function frame(at, instance, stream, text) {
  return 'event: line\ndata: ' + JSON.stringify({ at, instance, stream, text }) + '\n\n';
}

async function open(browser, out, cookie, withNode, hold) {
  const context = await browser.newContext({ viewport: { width: 1000, height: 800 } });
  context.setDefaultTimeout(30000);
  const eq = cookie.indexOf('=');
  await context.addCookies([{ name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub }]);
  const page = await context.newPage();
  watchConsole(page, out);
  page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
  page.on('requestfailed', (r) => {
    const why = (r.failure() || {}).errorText;
    if (!endedByThePage(why)) out.console_errors.push('failed: ' + r.url() + ' ' + why);
  });
  out.log_requests = 0;
  await page.route(input.hub + '/api/v1/spaces/' + input.space + '/instances*', (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    return route.fulfill({ status: 200, contentType: 'application/json', headers: cors(), body: JSON.stringify({ items: instances(withNode), next: null }) });
  });
  await page.route(input.hub + '/api/v1/spaces/' + input.space + '/logs*', async (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    out.log_requests += 1;
    // A log that is still being followed: the answer does not come.
    if (hold) await new Promise((r) => setTimeout(r, 60000));
    const body = frame('2026-12-22T10:00:01Z', FIRST, 'stdout', 'alpha out')
      + frame('2026-12-22T10:00:02Z', FIRST, 'stderr', 'beta err')
      + frame('2026-12-22T10:00:03Z', FIRST, 'hub', 'gamma hub');
    return route.fulfill({ status: 200, headers: { ...cors(), 'content-type': 'text/event-stream' }, body });
  });
  await enter(page, input.dashboard + '/');
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  return { context, page };
}

// The header of the instance the page shows, as pairs of its terms.
const readHeader = (page) => page.evaluate(() => {
  const section = document.querySelector('section.instance');
  if (section === null) return null;
  const pairs = {};
  const dl = section.querySelector('dl');
  const names = Array.from(dl.querySelectorAll('dt')).map((d) => d.textContent);
  const values = Array.from(dl.querySelectorAll('dd')).map((d) => d.textContent);
  names.forEach((n, i) => { pairs[n] = values[i]; });
  return {
    label: section.getAttribute('aria-label'),
    pairs,
    in_live_region: section.closest('[aria-live]') !== null,
    images: section.querySelectorAll('img').length,
    pwned: window.__pwned === undefined ? null : window.__pwned,
  };
});

async function header(browser, out, step) {
  const owner = await open(browser, out, input.owner, false, true);
  const go = async (page, id) => {
    await page.evaluate(([space, instance]) => { window.location.hash = '#/spaces/' + space + '/logs' + (instance === null ? '' : '/' + instance); }, [input.space, id]);
    await page.getByRole('heading', { name: 'Logs', level: 2 }).waitFor();
    await page.waitForFunction(() => document.querySelector('#tab [aria-busy]') === null);
  };
  await go(owner.page, FIRST);
  await owner.page.getByText('Following the log of instance 3f2a19c0.').waitFor();
  out.owner_first = await readHeader(owner.page);
  out.note = await owner.page.evaluate(() => Array.from(document.querySelectorAll('#tab [aria-live]')).map((n) => n.textContent));
  await go(owner.page, SECOND);
  out.owner_second = await readHeader(owner.page);
  await go(owner.page, null);
  out.owner_all = await readHeader(owner.page);
  out.note_all = await owner.page.evaluate(() => Array.from(document.querySelectorAll('#tab [aria-live]')).map((n) => n.textContent));
  step('the owner');
  await owner.context.close();
  const admin = await open(browser, out, input.admin, true, true);
  await go(admin.page, FIRST);
  await admin.page.getByText('Following the log of instance 3f2a19c0.').waitFor();
  out.admin_first = await readHeader(admin.page);
  step('the administrator');
  await admin.context.close();
}

async function streams(browser, out, step) {
  const { context, page } = await open(browser, out, input.owner, false, false);
  await page.evaluate((space) => { window.location.hash = '#/spaces/' + space + '/logs'; }, input.space);
  await page.getByRole('heading', { name: 'Logs', level: 2 }).waitFor();
  await page.getByText('gamma hub').waitFor();
  const shown = () => page.evaluate(() => ({
    lines: document.querySelector('pre.log').textContent.split('\n').filter((l) => l !== '').map((l) => l.replace(/^\S+ \S+ \S+ \S+ /, '')),
    nothing: (() => { const e = Array.from(document.querySelectorAll('.empty')).find((n) => n.textContent.startsWith('Nothing to show.')); return e !== undefined && !e.hidden; })(),
    group: document.querySelector('[role="group"][aria-label="Streams to show"]') !== null,
    checked: [document.getElementById('stream-stdout').checked, document.getElementById('stream-stderr').checked],
  }));
  const search = async (text) => {
    await page.locator('#search').fill(text);
  };
  out.all = await shown();
  // Boxes are switched with the keyboard.
  await page.focus('#stream-stdout');
  await page.keyboard.press('Space');
  out.no_stdout = await shown();
  await search('beta');
  out.no_stdout_beta = await shown();
  await search('');
  await page.focus('#stream-stderr');
  await page.keyboard.press('Space');
  out.neither = await shown();
  await search('alpha');
  out.neither_alpha = await shown();
  await search('');
  await page.focus('#stream-stdout');
  await page.keyboard.press('Space');
  await page.focus('#stream-stderr');
  await page.keyboard.press('Space');
  out.both_again = await shown();
  out.log_requests_seen = out.log_requests;
  step('the streams');
  await context.close();
}

run([], async (browser, out, step) => {
  if (input.part === 'header') await header(browser, out, step);
  else if (input.part === 'streams') await streams(browser, out, step);
  else throw new Error('unknown part ' + input.part);
  out.console_errors = out.console_errors.slice().sort();
});
