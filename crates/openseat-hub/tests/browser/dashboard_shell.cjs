// Drives a headless browser through the frame of the dashboard (FE-P1): the
// name and the wordmark, the title of each screen, and the live regions.
// See e2e_dashboard_browser.rs, which decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   part       "names" (the wordmark and the titles) "regions" (the live regions) "errors" (a refusal with its code) "empty" (empty lists) "deployment" (the screen of a deployment that migrates) or "deployment ends" (how that screen ends)
//   hub        the Hub's origin
//   dashboard  the dashboard's origin
//   cookie     the Hub's session cookie of a publisher, "name=value"
//   admin      the Hub's session cookie of an administrator
//   space      the name of a space the publisher has
'use strict';

const { run, watchConsole, endedByThePage, enter, spaceLink } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

async function signedIn(browser, cookie) {
  const context = await browser.newContext({ viewport: { width: 1000, height: 800 } });
  context.setDefaultTimeout(30000);
  const eq = cookie.indexOf('=');
  await context.addCookies([{ name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub }]);
  return context;
}

function watch(page, out) {
  watchConsole(page, out);
  page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
  page.on('requestfailed', (r) => {
    const why = (r.failure() || {}).errorText;
    if (!endedByThePage(why)) out.console_errors.push('failed: ' + r.url() + ' ' + why);
  });
}

async function names(browser, out, step) {
  const context = await signedIn(browser, input.cookie);
  const page = await context.newPage();
  watch(page, out);
  await enter(page, input.dashboard + '/');
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  // The wordmark: one link, three spans, in this order.
  out.wordmark = await page.evaluate(() => {
    const link = document.querySelector('#top a.wordmark');
    if (link === null) return null;
    return {
      href: link.getAttribute('href'),
      children: Array.from(link.children).map((c) => ({
        tag: c.tagName,
        class: c.getAttribute('class'),
        role: c.getAttribute('role'),
        label: c.getAttribute('aria-label'),
        text: c.textContent,
      })),
      text_nodes: Array.from(link.childNodes).filter((n) => n.nodeType === 3).length,
    };
  });
  // The name and how it is said stand apart (a rule for the header's links once
  // took the gap away).
  out.wordmark_gap = await page.evaluate(() => {
    const at = (c) => document.querySelector('.wordmark ' + c).getBoundingClientRect();
    // Side by side, or one under the other (the sidebar): the larger gap.
    const [name, ipa] = [at('.wordmark-name'), at('.wordmark-ipa')];
    return Math.max(ipa.left - name.right, ipa.top - name.bottom);
  });
  step('the wordmark');
  const titles = {};
  const title = async (hash, heading) => {
    await page.evaluate((h) => { window.location.hash = h; }, hash);
    if (heading !== null) await page.getByRole('heading', { name: heading }).first().waitFor();
    titles[hash] = await page.title();
  };
  await title('#/', 'Spaces');
  await title('#/spaces/report/logs', 'report');
  await title('#/nowhere/at/all', 'Not found');
  await title('#/spaces/%1b%5b31m', null);
  await page.waitForFunction(() => document.title.includes('\u241b'));
  titles['#/spaces/%1b%5b31m'] = await page.title();
  out.titles = titles;
  step('the titles');
  // 320 px: the pronunciation is hidden from sight and stays for readers.
  await page.evaluate(() => { window.location.hash = '#/'; });
  await page.setViewportSize({ width: 320, height: 700 });
  out.at_320 = await page.evaluate(() => {
    const ipa = document.querySelector('.wordmark-ipa');
    const box = ipa.getBoundingClientRect();
    const product = document.querySelector('.wordmark .product').getBoundingClientRect();
    return {
      ipa_width: box.width,
      ipa_label: ipa.getAttribute('aria-label'),
      product_width: product.width,
      overflow: document.documentElement.scrollWidth - 320,
    };
  });
  step('320 pixels');
  await context.close();

  // An administrator's title.
  const admin = await signedIn(browser, input.admin);
  const apage = await admin.newPage();
  watch(apage, out);
  await enter(apage, input.dashboard + '/');
  await apage.getByRole('heading', { name: 'Spaces' }).waitFor();
  await apage.evaluate(() => { window.location.hash = '#/admin/groups'; });
  await apage.getByRole('heading', { name: 'Administration' }).waitFor();
  out.titles['#/admin/groups'] = await apage.title();
  step('the administrator\'s title');
  // Nothing in the sidebar lies over anything else, and its end can be reached.
  out.sidebar = {};
  for (const height of [800, 600]) {
    await apage.setViewportSize({ width: 1280, height });
    out.sidebar[height] = await apage.evaluate(() => {
      const side = document.querySelector('#top');
      const items = Array.from(side.querySelectorAll('.wordmark > span, .label, a.n, .who'));
      const at = items.map((e) => ({ name: e.textContent, box: e.getBoundingClientRect() }));
      const over = [];
      at.forEach((a, i) => at.slice(i + 1).forEach((b) => {
        const high = Math.min(a.box.bottom, b.box.bottom) - Math.max(a.box.top, b.box.top);
        const wide = Math.min(a.box.right, b.box.right) - Math.max(a.box.left, b.box.left);
        if (high > 0.5 && wide > 0.5) over.push(a.name + ' / ' + b.name);
      }));
      side.scrollTop = side.scrollHeight;
      const last = items[items.length - 1].getBoundingClientRect();
      const end = last.bottom <= window.innerHeight;
      side.scrollTop = 0;
      return { links: side.querySelectorAll('a.n').length, over, end, sideways: side.scrollWidth - side.clientWidth };
    });
  }
  step('the administrator\'s sidebar');
  await admin.close();
  normalised(out);
}

// The answer of the Hub to a call of the dashboard, made by the script. The
// dashboard's origin is the one that may call.
function answer(status, body) {
  return {
    status,
    contentType: 'application/json',
    headers: { 'access-control-allow-origin': input.dashboard },
    body: JSON.stringify(body),
  };
}

async function regions(browser, out, step) {
  const context = await signedIn(browser, input.cookie);
  const page = await context.newPage();
  watch(page, out);
  // The shell is in the page before the script runs: block the script.
  await page.route('**/assets/app.*.js', (route) => route.abort());
  await enter(page, input.dashboard + '/');
  out.shell_without_script = await page.evaluate(() => ({
    note_role: document.getElementById('note') && document.getElementById('note').getAttribute('role'),
    alert_role: document.getElementById('alert') && document.getElementById('alert').getAttribute('role'),
    view_heading: document.querySelector('#view h1') && document.querySelector('#view h1').textContent,
  }));
  step('the shell without the script');
  await page.unroute('**/assets/app.*.js');
  // With the script: the exchange, then the list.
  await enter(page, input.dashboard + '/');
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  await spaceLink(page, input.space).waitFor();
  await page.evaluate(() => {
    window.__note = document.getElementById('note');
    window.__alert = document.getElementById('alert');
  });
  await spaceLink(page, input.space).click();
  await page.getByRole('heading', { name: input.space, level: 1 }).waitFor();
  await page.evaluate(() => { window.location.hash = '#/spaces/' + 'x'; });
  await page.evaluate(() => { window.location.hash = '#/'; });
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  out.kept = await page.evaluate(() => ({
    note: document.getElementById('note') === window.__note,
    alert: document.getElementById('alert') === window.__alert,
  }));
  step('the same two nodes after three screens');
  // The Hub refuses to list the versions: the words are in the alert region,
  // and in the tab once, with no role of its own.
  await page.route('**/api/v1/spaces/' + input.space + '/versions*', (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    return route.fulfill(answer(503, { code: 'server.unavailable', message: 'The Hub is resting.' }));
  });
  await page.evaluate((space) => { window.location.hash = '#/spaces/' + space + '/versions'; }, input.space);
  await page.getByText('The Hub is resting.').first().waitFor();
  await page.waitForFunction(() => document.getElementById('alert').textContent.includes('The Hub is resting.'));
  out.refused = await page.evaluate(() => {
    const tab = document.getElementById('tab');
    return {
      alert_text: document.getElementById('alert').textContent,
      alert_role: document.getElementById('alert').getAttribute('role'),
      tab_occurrences: tab.textContent.split('The Hub is resting.').length - 1,
      tab_alerts: tab.querySelectorAll('[role="alert"]').length,
      page_alerts: document.querySelectorAll('[role="alert"]').length,
    };
  });
  await page.evaluate(() => { window.location.hash = '#/'; });
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  out.after_next_screen = await page.evaluate(() => ({
    alert_text: document.getElementById('alert').textContent,
    page_text: document.body.innerText.includes('The Hub is resting.'),
    note_text: document.getElementById('note').textContent,
  }));
  step('a refusal is said once');
  await page.unroute('**/api/v1/spaces/' + input.space + '/versions*');
  // Back from a review: its outcome is in the status region, and the keyboard
  // is there.
  await page.route('**/api/v1/reviews/*', (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    return route.fulfill(answer(200, { state: 'done' }));
  });
  await page.evaluate(() => {
    window.sessionStorage.setItem('openseat.dashboard.review', JSON.stringify({ id: 'back1', at: '#/', made: Date.now() }));
  });
  await enter(page, input.dashboard + '/');
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  await page.waitForFunction(() => document.getElementById('note').textContent !== '');
  out.back_from_review = await page.evaluate(() => ({
    active: document.activeElement && document.activeElement.id,
    note_tabindex: document.getElementById('note').getAttribute('tabindex'),
    note_text: document.getElementById('note').textContent,
  }));
  step('back from a review');
  await context.close();
  normalised(out);
}

async function errors(browser, out, step) {
  const context = await signedIn(browser, input.cookie);
  const page = await context.newPage();
  watch(page, out);
  await enter(page, input.dashboard + '/');
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  // The Hub's answer to the versions of the space is made by this script.
  let next = null;
  await page.route('**/api/v1/spaces/' + input.space + '/versions*', (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    return route.fulfill(answer(next.status, next.body));
  });
  const seeIt = async (what, status, body) => {
    next = { status, body };
    await page.evaluate(() => { window.location.hash = '#/'; });
    await page.getByRole('heading', { name: 'Spaces' }).waitFor();
    await page.evaluate((space) => { window.location.hash = '#/spaces/' + space + '/versions'; }, input.space);
    await page.waitForFunction(() => document.querySelector('#tab .problem') !== null);
    out[what] = await page.evaluate(() => {
      const place = document.querySelector('#tab .problem');
      return {
        text: place.textContent,
        links: Array.from(place.querySelectorAll('a')).map((a) => ({
          text: a.textContent, href: a.getAttribute('href'), rel: a.getAttribute('rel'),
        })),
        buttons: Array.from(place.querySelectorAll('button')).map((b) => b.textContent),
        images: place.querySelectorAll('img').length,
      };
    });
  };
  await seeIt('forbidden', 403, { code: 'auth.forbidden', message: 'You may not do that.' });
  await seeIt('unknown', 500, { code: 'future.code', message: 'Something new.' });
  await seeIt('hostile', 500, { code: '<img src=x>', message: 'A code of markup.' });
  await seeIt('fresh', 403, { code: 'auth.fresh_signin_required', message: 'Sign in first.' });
  step('refusals with their codes');
  await context.close();
  normalised(out);
}

async function empty(browser, out, step) {
  out.refusals = [];
  const note = (page) => page.on('response', (r) => {
    if (r.status() >= 400) out.refusals.push(r.status() + ' ' + new URL(r.url()).pathname);
  });
  const read = async (page) => page.evaluate(() => Array.from(document.querySelectorAll('#view .empty')).map((e) => ({
    text: Array.from(e.querySelectorAll('p')).map((p) => p.textContent).join(' | '),
    commands: Array.from(e.querySelectorAll('code')).map((c) => c.textContent),
  })));
  const list = async (cookie, key) => {
    const context = await signedIn(browser, cookie);
    const page = await context.newPage();
    watch(page, out);
    note(page);
    if (key !== null) {
      // The space every user may read (made for the parts below) is left out,
      // so that these people have none.
      await page.route(/\/api\/v1\/spaces\?/, async (route) => {
        const res = await route.fetch();
        const body = await res.json();
        body.items = body.items.filter((row) => row.name !== 'shared');
        await route.fulfill({ response: res, json: body });
      });
    }
    await enter(page, input.dashboard + '/');
    await page.getByRole('heading', { name: 'Spaces' }).waitFor();
    if (key !== null) {
      await page.locator('#view .empty').first().waitFor();
      out[key] = await read(page);
    }
    return { context, page };
  };
  // A publisher with no space is told how to make one; a viewer, whom to ask.
  await (await list(input.publisher, 'publisher_list')).context.close();
  await (await list(input.viewer, 'viewer_list')).context.close();
  step('the empty list of spaces');
  // The owner of a space with nothing in it.
  const { context, page } = await list(input.owner, null);
  for (const tab of ['', 'versions', 'deployments', 'access', 'secrets', 'settings', 'integrations', 'source']) {
    await page.evaluate((t) => { window.location.hash = '#/spaces/' + 'report' + (t === '' ? '' : '/' + t); }, tab);
    await page.getByRole('heading', { name: input.space, level: 1 }).waitFor();
    await page.waitForFunction(() => document.querySelector('#view [aria-busy]') === null);
    await page.locator('#view .empty').first().waitFor().catch((e) => { throw new Error('tab ' + tab + ': ' + e.message); });
    out['tab_' + (tab === '' ? 'status' : tab)] = await read(page);
  }
  step('the empty parts of a space');
  // The header says the state once: the chip alone for failed, the chip and a
  // sentence for a state that needs one.
  const states = { failed: 'failed', starting: 'starting' };
  await page.route(/\/api\/v1\/spaces\/report$/, async (route) => {
    const res = await route.fetch();
    const body = await res.json();
    body.state = states.current;
    states.url = body.url;
    await route.fulfill({ response: res, json: body });
  });
  for (const state of ['failed', 'starting', 'serving']) {
    states.current = state;
    await page.evaluate(() => { window.location.hash = '#/spaces/report/settings'; });
    await page.getByRole('heading', { name: input.space, level: 1 }).waitFor();
    await page.evaluate(() => { window.location.hash = '#/spaces/report'; });
    await page.getByRole('heading', { name: input.space, level: 1 }).waitFor();
    await page.waitForFunction(() => document.querySelector('#view [aria-busy]') === null);
    const header = await page.evaluate(() => {
      const line = document.querySelector('#view h1 + p');
      const open = document.querySelector('#view .top a.btn');
      const address = line.querySelector('span.m:last-child');
      return {
        line: line.textContent.replace(/\s+/g, ' ').trim(),
        address: address === null ? null : address.textContent,
        open_href: open === null ? null : open.getAttribute('href'),
      };
    });
    header.host = new URL(states.url).host;
    header.href = new URL(states.url).href;
    out['header_' + state] = header;
  }
  step('the header of a space');
  await context.close();
  // A person who may only read a space is offered nothing to do in it.
  const viewing = await list(input.reader, null);
  for (const tab of ['', 'versions', 'deployments', 'source']) {
    await viewing.page.evaluate((t) => { window.location.hash = '#/spaces/shared' + (t === '' ? '' : '/' + t); }, tab);
    await viewing.page.getByRole('heading', { name: 'shared', level: 1 }).waitFor();
    await viewing.page.waitForFunction(() => document.querySelector('#view [aria-busy]') === null);
    await viewing.page.waitForTimeout(500);
    out['viewer_' + (tab === '' ? 'status' : tab)] = await read(viewing.page);
    out['viewer_text_' + (tab === '' ? 'status' : tab)] = await viewing.page.evaluate(() => document.querySelector('#view').innerText);
  }
  step('the empty parts of a space, for a viewer');
  await viewing.context.close();
  normalised(out);
}

// The console's complaints without what changes from run to run: the port of
// the dashboard and the hash in the name of its script.
function normalised(out) {
  out.console_errors = out.console_errors
    .map((e) => e.replace(/https?:\/\/[^/\s]+/g, '').replace(/app\.[0-9a-f]+\.js/, 'app.js'))
    .sort();
}

async function openList(browser, out, cookie) {
  const context = await signedIn(browser, cookie || input.cookie);
  const page = await context.newPage();
  watch(page, out);
  await enter(page, input.dashboard + '/');
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  await spaceLink(page, input.space).waitFor();
  return { context, page };
}

// Puts the keyboard on the skip link and presses Enter on it.
async function skipByKeyboard(page) {
  await page.evaluate(() => window.scrollTo(0, 0));
  await page.focus('a.skip');
  const reached = await page.evaluate(() => document.activeElement.className);
  await page.keyboard.press('Enter');
  return page.evaluate((reached_) => ({
    reached: reached_,
    hash: window.location.hash,
    heading: document.querySelector('h1').textContent,
    active: document.activeElement.id,
  }), reached);
}

async function skip(browser, out, step) {
  const { context, page } = await openList(browser, out);
  out.skip_list = await skipByKeyboard(page);
  await page.evaluate(() => { window.location.hash = '#/spaces/report/versions'; });
  await page.getByRole('heading', { name: 'Versions', level: 2 }).waitFor();
  out.skip_versions = await skipByKeyboard(page);
  step('the skip link');
  await context.close();
  normalised(out);
}

async function loading(browser, out, step) {
  const { context, page } = await openList(browser, out);
  await page.route('**/api/v1/spaces/' + input.space, async (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    await new Promise((r) => setTimeout(r, 1500));
    return route.continue();
  });
  await page.evaluate((space) => { window.location.hash = '#/spaces/' + space; }, input.space);
  await page.waitForTimeout(300);
  await page.evaluate(() => problem('Stopped for the test.', false));
  await page.waitForTimeout(2500);
  out.after_problem = await page.evaluate(() => ({
    view: document.getElementById('view').innerText,
    title: document.title,
    alert: document.getElementById('alert').textContent,
  }));
  step('a problem is not drawn over');
  await context.close();
  normalised(out);
}

async function review(browser, out, step) {
  const { context, page } = await openList(browser, out);
  const outcome = (delay) => async (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    if (delay > 0) await new Promise((r) => setTimeout(r, delay));
    return route.fulfill(answer(200, { state: 'done' }));
  };
  const back = () => page.evaluate(() => {
    window.sessionStorage.setItem('openseat.dashboard.review', JSON.stringify({ id: 'back1', at: '#/', made: Date.now() }));
  });
  // The outcome comes at once: it is said, and the keyboard is there.
  await page.route('**/api/v1/reviews/*', outcome(0));
  await back();
  await enter(page, input.dashboard + '/');
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  await page.getByText('The change was made.').waitFor();
  out.review_now = await page.evaluate(() => ({ active: document.activeElement.id, note: document.getElementById('note').textContent }));
  await page.unroute('**/api/v1/reviews/*');
  // The outcome comes late, after the person moved on: it is not shown, and
  // the keyboard stays where the new screen put it.
  await page.route('**/api/v1/reviews/*', outcome(1500));
  // The list is slow, so that the person moves on while it still loads.
  await page.route('**/api/v1/spaces?*', async (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    await new Promise((r) => setTimeout(r, 1000));
    return route.continue();
  });
  await back();
  await enter(page, input.dashboard + '/');
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  await page.evaluate((space) => { window.location.hash = '#/spaces/' + space; }, input.space);
  await page.getByRole('heading', { name: input.space, level: 1 }).waitFor();
  await page.waitForTimeout(2500);
  out.review_late = await page.evaluate(() => ({
    active: document.activeElement.tagName + ':' + document.activeElement.id,
    note: document.getElementById('note').textContent,
    heading: document.querySelector('h1').textContent,
  }));
  step('a review outcome');
  await context.close();
  normalised(out);
}

async function alerts(browser, out, step) {
  const { context, page } = await openList(browser, out);
  const refuse = (pattern, text) => page.route(pattern, (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    return route.fulfill(answer(503, { code: 'server.unavailable', message: text }));
  });
  await refuse('**/api/v1/spaces/' + input.space + '/notify', 'Notify is resting.');
  await page.evaluate((space) => { window.location.hash = '#/spaces/' + space + '/notify'; }, input.space);
  await page.waitForFunction(() => document.getElementById('alert').textContent.includes('Notify is resting.'));
  out.notify_alert = await page.evaluate(() => document.getElementById('alert').textContent);
  // A job's parameters and variants fail together: both are said.
  await page.route('**/api/v1/spaces/' + input.space, async (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    const response = await route.fetch();
    const body = await response.json();
    body.kind = 'job';
    return route.fulfill({ response, json: body });
  });
  await refuse('**/api/v1/spaces/' + input.space + '/params', 'Parameters are resting.');
  await refuse('**/api/v1/spaces/' + input.space + '/variants', 'Variants are resting.');
  await page.evaluate(() => { window.location.hash = '#/'; });
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  await page.evaluate((space) => { window.location.hash = '#/spaces/' + space + '/params'; }, input.space);
  await page.waitForFunction(() => {
    const t = document.getElementById('alert').textContent;
    return t.includes('Parameters are resting.') && t.includes('Variants are resting.');
  });
  out.params_alert = await page.evaluate(() => Array.from(document.querySelectorAll('#alert p')).map((p) => p.textContent));
  step('refusals are announced');
  // The two cards of the Overview that ask the Hub fail: both are said, and
  // each card shows its own words.
  await refuse('**/api/v1/spaces/' + input.space + '/instances*', 'Instances are resting.');
  await refuse('**/api/v1/spaces/' + input.space + '/logs*', 'Lines are resting.');
  await page.evaluate(() => { window.location.hash = '#/'; });
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  await page.evaluate((space) => { window.location.hash = '#/spaces/' + space; }, input.space);
  await page.waitForFunction(() => {
    const t = document.getElementById('alert').textContent;
    return t.includes('Instances are resting.') && t.includes('Lines are resting.');
  });
  out.overview_alert = await page.evaluate(() => Array.from(document.querySelectorAll('#alert p')).map((p) => p.textContent));
  out.overview_cards = await page.evaluate(() => Array.from(document.querySelectorAll('#tab .card .problem')).map((p) => p.textContent));
  step('the overview announces its refusals');
  await context.close();
  normalised(out);
}

async function long(browser, out, step) {
  const { context, page } = await openList(browser, out);
  const code = 'a'.repeat(40) + '.' + 'b'.repeat(40);
  await page.route('**/api/v1/spaces/' + input.space + '/versions*', (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    return route.fulfill(answer(500, { code, message: 'x'.repeat(300) }));
  });
  await page.setViewportSize({ width: 320, height: 700 });
  await page.evaluate((space) => { window.location.hash = '#/spaces/' + space + '/versions'; }, input.space);
  await page.waitForFunction(() => document.querySelector('#tab .problem') !== null);
  out.long_code = await page.evaluate(() => ({ overflow: document.documentElement.scrollWidth - 320, links: document.querySelectorAll('#tab .problem a').length }));
  step('a long code at 320 pixels');
  await context.close();
  normalised(out);
}

async function service_title(browser, out, step) {
  const { context, page } = await openList(browser, out);
  await page.evaluate((space) => { window.location.hash = '#/spaces/' + space + '/runs'; }, input.space);
  await page.getByRole('heading', { name: input.space, level: 1 }).waitFor();
  await page.waitForFunction(() => document.querySelector('#tab h2') !== null);
  out.service_runs = await page.evaluate(() => ({ title: document.title, tab: document.querySelector('#tab h2').textContent }));
  step('the title of the part that is shown');
  await context.close();
  normalised(out);
}

const LINES = 'if socket = System.get_env("OPENSEAT_SOCKET") do\n  config :hello, HelloWeb.Endpoint,\n    http: [ip: {:local, socket}, port: 0],\n    server: true\nend\n';
const HINT = 'The instance was not ready in time. <img src=x onerror="window.__pwned=1"> ' + 'An Elixir application must listen on its socket. '.repeat(9) + 'Add these lines:\n\n' + LINES;

// A page for the screen of one deployment (EL5). The Hub's answers are made
// here: the record, the answer to a cancel, and the log, to which `push` adds a
// frame. `now.hold`, a promise, holds the answer to a cancel until it is done.
async function deploymentPage(browser, out) {
  const context = await signedIn(browser, input.cookie);
  // The log is a stream that this script feeds.
  await context.addInitScript(() => {
    const real = window.fetch;
    window.fetch = (address, options) => {
      if (!/\/(deployments\/[^/]+|runs\/r9)\/log/.test(String(address))) return real(address, options);
      const body = new ReadableStream({
        start(controller) {
          window.__push = (event, data) => controller.enqueue(new TextEncoder().encode('event: ' + event + '\ndata: ' + JSON.stringify(data) + '\n\n'));
          window.__end = () => controller.close();
          options.signal.addEventListener('abort', () => controller.error(new DOMException('ended', 'AbortError')));
        },
      });
      return Promise.resolve(new Response(body, { status: 200 }));
    };
  });
  const page = await context.newPage();
  watch(page, out);
  const row = (state, more) => ({
    id: 'd1', space: input.space, state, phase: null, version: null, user: 'alice', trigger: 'request',
    created_at: '2026-12-31T08:00:00.000Z', finished_at: null, error: null, ...more,
  });
  const ended = { finished_at: '2026-12-31T08:01:00.000Z' };
  const now = { row: row('queued'), cancel: null, asked: 0, may: true, kind: 'service', active: undefined, record: null, hold: null };
  const stub = (pattern, body) => page.route(pattern, async (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    return route.fulfill(await body(route));
  });
  await stub('**/api/v1/deployments/d1', () => now.record || answer(200, now.row));
  await stub('**/api/v1/deployments/d1/cancel', async () => {
    now.asked += 1;
    await now.hold;
    return now.cancel;
  });
  await page.route('**/api/v1/spaces/' + input.space, async (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    const response = await route.fetch();
    const body = await response.json();
    body.kind = now.kind;
    if (now.active !== undefined) body.active_version = now.active;
    if (!now.may) body.my_permissions = body.my_permissions.filter((p) => p !== 'space.deploy');
    return route.fulfill({ response, json: body });
  });
  await enter(page, input.dashboard + '/');
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  const see = (tab) => page.evaluate((t) => { window.location.hash = t; }, '#/spaces/' + input.space + '/' + tab);
  const open = async (state, more) => {
    now.row = row(state, more);
    await see('settings');
    await page.getByRole('heading', { name: 'Settings', level: 2 }).waitFor();
    await page.evaluate(() => { window.__push = undefined; });
    await see('deployments/d1');
    await page.waitForFunction(() => window.__push !== undefined);
  };
  const push = async (event, data) => {
    await page.evaluate(([e, d]) => window.__push(e, d), [event, data]);
    await page.waitForTimeout(100);
  };
  const phase = (name, status) => push('phase', { name, status });
  const read = () => page.evaluate(() => ({
    text: document.querySelector('#tab').innerText,
    state: document.querySelector('#tab .state') === null ? null : document.querySelector('#tab .state').textContent,
    phases: Array.from(document.querySelectorAll('.phases li')).map((l) => l.textContent),
    buttons: Array.from(document.querySelectorAll('#tab button')).map((b) => b.textContent),
    active: document.activeElement.textContent,
    asks: document.querySelector('.ask p') === null ? null : document.querySelector('.ask p').textContent,
  }));
  const press = async (name) => {
    await page.getByRole('button', { name, exact: true }).focus();
    await page.keyboard.press('Enter');
  };

  return { context, page, row, ended, now, stub, see, open, push, phase, read, press };
}

// What ends a deployment's screen, in every order it may come.
async function deploymentEnds(browser, out, step) {
  const { context, page, row, ended, now, stub, see, open, push, phase, read, press } = await deploymentPage(browser, out);
  const resting = answer(503, { code: 'server.unavailable', message: 'The Hub is resting.' });
  // Asks for the cancel; the answer comes when the returned function is called.
  const asking = async () => {
    let release;
    now.hold = new Promise((done) => { release = done; });
    const before = now.asked;
    await press('Cancel the deployment');
    await press('Cancel the deployment');
    while (now.asked === before) await page.waitForTimeout(20);
    return async () => {
      release();
      now.hold = null;
      await page.waitForTimeout(500);
    };
  };
  const details = () => page.evaluate(() => Array.from(document.querySelectorAll('#tab details.message')).map((d) => d.open));

  // The end comes while the cancel is asked, and the answer after it.
  await open('migrating');
  let release = await asking();
  now.cancel = answer(202, row('migrating'));
  await push('result', { state: 'succeeded', error: null });
  await release();
  out.late = await read();
  await open('migrating');
  release = await asking();
  now.cancel = resting;
  now.record = resting;
  await push('result', { state: 'cancelled', error: { message: 'It was cancelled.' } });
  await release();
  out.late_failure = await read();
  // Without an end, it can be asked again.
  now.record = null;
  await open('migrating');
  release = await asking();
  now.record = resting;
  await release();
  out.both_failed = await read();
  step('a late answer');

  // The same end twice, and the message that was opened.
  now.record = null;
  await open('starting');
  const end = { state: 'failed', error: { message: HINT } };
  await push('result', end);
  await page.locator('#tab details.message summary').click();
  await push('result', end);
  out.same_end = await details();
  // The record cannot be read: the log's first phase says enough.
  await see('settings');
  now.record = resting;
  await open('starting');
  out.no_record = await read();
  await phase('migrate', 'started');
  out.no_record_phase = await read();
  now.record = null;
  // A state this dashboard does not know, while it asks; and then one it does.
  await open('starting');
  await press('Cancel the deployment');
  await phase('rehearse', 'started');
  out.cannot_tell = await read();
  await phase('start', 'started');
  out.can_again = await read();
  // The log ends without the result.
  await open('starting');
  now.row = row('failed', { ...ended, error: { message: 'It fell over.' } });
  await page.evaluate(() => window.__end());
  await page.waitForTimeout(500);
  out.no_result = await read();
  await open('starting');
  await page.evaluate(() => window.__end());
  await page.waitForTimeout(500);
  out.no_end = await read();
  // The log ends after a cancel, and the deployment goes on.
  await open('starting');
  release = await asking();
  now.cancel = answer(202, row('starting'));
  await release();
  await page.evaluate(() => window.__end());
  await page.waitForTimeout(500);
  out.no_end_asked = await read();
  // The end takes the keyboard from the cancel, and leaves the page where the
  // person has it.
  await page.setViewportSize({ width: 1000, height: 300 });
  await open('starting');
  release = await asking();
  await page.evaluate(() => window.scrollTo(0, document.documentElement.scrollHeight));
  const before = await page.evaluate(() => window.scrollY);
  await push('result', { state: 'cancelled', error: { message: 'It was cancelled.' } });
  out.scroll = { before, after: await page.evaluate(() => window.scrollY), active: (await read()).active };
  await release();
  await page.setViewportSize({ width: 1000, height: 800 });
  step('the ends');

  // A run: its message stays open when its end draws the facts again.
  const run = { id: 'r9', version: 1, trigger: 'api', attempt: 1, requested_by: 'alice', state: 'failed', exit_code: 1, reason: 'run.failed', message: HINT, created_at: '2026-12-31T08:00:00.000Z', started_at: null, finished_at: null };
  await stub('**/api/v1/runs/r9', () => answer(200, run));
  now.kind = 'job';
  await see('settings');
  await page.getByRole('heading', { name: 'Settings', level: 2 }).waitFor();
  await page.evaluate(() => { window.__push = undefined; });
  await see('runs/r9');
  await page.waitForFunction(() => window.__push !== undefined);
  await page.locator('#tab dl details.message summary').click();
  // The keyboard is in the message, and has scrolled it.
  await page.evaluate(() => {
    const message = document.querySelector('#tab dl details.message pre');
    message.style.maxHeight = '60px';
    message.focus();
    message.scrollTop = 40;
  });
  await push('result', { state: 'failed', message: HINT });
  await page.waitForTimeout(500);
  out.run_open = await details();
  out.run_focus = await page.evaluate(() => {
    const message = document.querySelector('#tab dl details.message pre');
    return { held: document.activeElement === message, at: message.scrollTop };
  });
  step('a run');
  await context.close();
  normalised(out);
}

// The screen of a deployment that migrates, and the words of the lists.
async function deployment(browser, out, step) {
  const { context, page, row, ended, now, stub, see, open, push, phase, read, press } = await deploymentPage(browser, out);

  // From the wait to the migration, and asked with the keyboard alone.
  await open('queued');
  out.queued = await read();
  await phase('restore', 'started');
  await press('Cancel the deployment');
  out.asks_early = await read();
  await phase('restore', 'succeeded');
  await phase('migrate', 'started');
  out.asks_migrating = await read();
  await page.keyboard.press('Tab');
  await page.keyboard.press('Tab');
  await page.keyboard.press('Enter');
  out.let_go = await read();
  out.asked_before = now.asked;
  await press('Cancel the deployment');
  now.cancel = answer(202, row('migrating'));
  await page.keyboard.press('Tab');
  await page.keyboard.press('Enter');
  await page.getByText('Cancel asked.').waitFor();
  out.asked = await read();
  out.asked_times = now.asked;
  await push('result', { state: 'cancelled', error: { code: 'deploy.cancelled', message: 'the deployment was cancelled during its migration.' } });
  out.cancelled = await read();
  step('a cancel during the migration');

  // It ends, and it is too late, between the click and the call.
  await open('migrating');
  await press('Cancel the deployment');
  now.cancel = answer(202, row('succeeded', { version: 5, ...ended }));
  await page.keyboard.press('Tab');
  await page.keyboard.press('Enter');
  await page.getByText('Ended: succeeded.').waitFor();
  out.ended_first = await read();
  await open('starting');
  await press('Cancel the deployment');
  now.cancel = answer(503, { code: 'server.unavailable', message: 'The Hub is resting.' });
  now.row = row('failed', { ...ended, error: { message: 'It had failed already.' } });
  await page.keyboard.press('Tab');
  await page.keyboard.press('Enter');
  await page.getByText('Ended: failed.').waitFor();
  out.refused_after_its_end = await read();
  await open('starting');
  await phase('migrate', 'succeeded');
  await phase('start', 'started');
  await press('Cancel the deployment');
  out.asks_after = await read();
  await phase('activate', 'started');
  out.too_late = await read();
  step('a deployment that ends first');

  // A cancel the Hub refuses, and one that is over, waits or is unknown.
  await open('migrating');
  await press('Cancel the deployment');
  now.cancel = answer(503, { code: 'server.unavailable', message: 'The Hub is resting.' });
  await page.keyboard.press('Tab');
  await page.keyboard.press('Enter');
  await page.getByText('The Hub is resting.').waitFor();
  out.refused = await read();
  await open('succeeded', ended);
  await phase('migrate', 'started');
  out.over = await read();
  await open('rehearsing');
  await phase('rehearse', 'started');
  out.unknown = await read();
  now.may = false;
  await open('migrating');
  out.may_not = await read();
  now.may = true;
  step('what is not offered');

  // A long message: its beginning, and the whole on demand, by the keyboard.
  await page.setViewportSize({ width: 320, height: 700 });
  await open('starting');
  await push('result', { state: 'failed', error: { code: 'instance.readiness_timeout', message: HINT } });
  const message = () => page.evaluate(() => {
    const details = document.querySelector('#tab details.message');
    const pre = details.querySelector('pre');
    return {
      open: details.open,
      seen: pre.checkVisibility(),
      text: pre.textContent,
      line: details.parentNode.firstChild.textContent,
      images: document.querySelectorAll('#tab img').length,
      pwned: window.__pwned === undefined ? null : window.__pwned,
      note: details.querySelector('p') === null ? null : details.querySelector('p').textContent,
      overflow: document.documentElement.scrollWidth - 320,
    };
  });
  out.long_closed = await message();
  await page.locator('#tab details.message summary').focus();
  await page.keyboard.press('Enter');
  out.long_open = await message();
  await page.keyboard.press('Tab');
  out.long_focus = await page.evaluate(() => document.activeElement.tagName);
  out.hint = HINT;
  await open('starting');
  await push('result', { state: 'failed', error: { message: 'x'.repeat(30000) } });
  const longest = await message();
  out.longest = { length: longest.text.length, note: longest.note, overflow: longest.overflow };
  await open('starting');
  await push('result', { state: 'failed', error: { message: 'Two lines:\n  the second\u202e' } });
  out.short_lines = await message();
  await page.setViewportSize({ width: 1000, height: 800 });
  step('a long message');

  // The lists: words that are known and words that are not.
  await stub('**/api/v1/spaces/' + input.space + '/deployments*', () => answer(200, { items: [row('migrating', { phase: 'migrate' }), row('rehearsing', { phase: 'rehearse' })], next: null }));
  const cells = async (tab, heading) => {
    await see('settings');
    await page.getByRole('heading', { name: 'Settings', level: 2 }).waitFor();
    await see(tab);
    await page.getByRole('heading', { name: heading, level: 2 }).waitFor();
    await page.locator('#tab tbody tr, #tab .empty').first().waitFor();
    return page.evaluate(() => Array.from(document.querySelectorAll('#tab tbody tr')).map((r) => Array.from(r.cells).map((c) => c.textContent)));
  };
  out.deployments = await cells('deployments', 'Deployments');
  const version = (number, interpreter_version, program) => ({ number, active: false, interpreter_version, program, trigger: 'request', created_at: '2026-12-31T08:00:00.000Z' });
  await stub('**/api/v1/spaces/' + input.space + '/versions*', () => answer(200, { next: null, items: [
    version(6, '1.18.4 (Erlang/OTP 27.3.4)', { kind: 'elixir', elixir: '1.18.4', otp: '27.3.4' }),
    version(5, '1.18.4', { kind: 'elixir', elixir: '1.18.4', otp: null }),
    version(4, null, { kind: 'elixir', elixir: null, otp: null }),
    version(3, '1.97.0', { kind: 'built', toolchain: '1.97.0' }),
    version(2, '9.9', { kind: 'conjured' }),
    version(1, '3.13.1'),
  ] }));
  out.versions = await cells('versions', 'Versions');
  let items = [{ name: 'API_KEY', updated_at: '2026-12-31T08:00:00.000Z' }];
  await stub('**/api/v1/spaces/' + input.space + '/secrets*', () => answer(200, { items, next: null, provided_by_hub: ['SECRET_KEY_BASE'] }));
  const secrets = async () => {
    const rows = await cells('secrets', 'Secrets');
    return page.evaluate((r) => ({
      rows: r,
      provided: Array.from(document.querySelectorAll('#tab .provided')).map((p) => p.textContent),
      controls: document.querySelectorAll('#tab .provided button, #tab .provided a, #tab .provided input').length,
    }), rows);
  };
  out.secrets = await secrets();
  items = [];
  out.no_secrets = await secrets();
  now.kind = 'job';
  const one = (id, trigger, state) => ({ id, version: 1, trigger, attempt: 1, requested_by: 'alice', state, exit_code: null, reason: null, created_at: '2026-12-31T08:00:00.000Z', started_at: null, finished_at: null });
  await stub('**/api/v1/spaces/' + input.space + '/runs*', () => answer(200, { items: [one('r1', 'migrate', 'running'), one('r2', 'api', 'eclipsed')], next: null }));
  out.runs = await cells('runs', 'Runs');
  await stub('**/api/v1/runs/r1', () => answer(200, one('r1', 'migrate', 'running')));
  await stub('**/api/v1/runs/r1/log*', () => ({ ...answer(200, null), contentType: 'text/event-stream', body: '' }));
  await see('runs/r1');
  await page.getByText('It is a step of a deployment').waitFor();
  out.run = await page.evaluate(() => ({ text: document.querySelector('#tab').innerText, buttons: Array.from(document.querySelectorAll('#tab button')).map((b) => b.textContent) }));
  step('the lists');
  await context.close();
  normalised(out);
}

// RS7: where the program of a version came from, in the list of the versions
// and on the Overview of the space.
async function programs(browser, out, step) {
  const { context, page, now, stub, see } = await deploymentPage(browser, out);
  const sha = '0123456789ab' + 'c'.repeat(52);
  const marked = '<b onclick="x">bold</b>';
  const version = (number, interpreter_version, program) => ({ number, active: number === now.active, interpreter_version, program, trigger: 'request', created_at: '2026-12-31T08:00:00.000Z' });
  const uploaded = (sha256) => ({ kind: 'uploaded', sha256, size: 6501171, arch: 'x86_64', linking: 'static', glibc: null });
  const asked = [];
  let list = () => answer(200, { next: null, items: [
    version(5, null, uploaded(marked)),
    version(4, null, uploaded(sha)),
    version(3, '1.97.0', { kind: 'built', toolchain: '1.97.0' }),
    version(2, '1.18.4 (Erlang/OTP 27.3.4)', { kind: 'elixir', elixir: '1.18.4', otp: '27.3.4' }),
    version(1, '3.13.1'),
  ] });
  await stub('**/api/v1/spaces/' + input.space + '/versions*', (route) => { asked.push(route.request().url()); return list(); });
  now.active = 4;
  await see('versions');
  await page.locator('#tab tbody tr').first().waitFor();
  out.rows = await page.evaluate(() => Array.from(document.querySelectorAll('#tab tbody tr')).map((r) => {
    const cell = r.cells[5];
    return {
      // What is seen, what a screen reader gets, and what hovering says.
      seen: Array.from(cell.querySelectorAll('.visually-hidden')).reduce((t, e) => t.replace(e.textContent, ''), cell.textContent),
      read: Array.from(cell.querySelectorAll('[aria-hidden="true"]')).reduce((t, e) => t.replace(e.textContent, ''), cell.textContent),
      titles: Array.from(cell.querySelectorAll('[title]')).map((e) => e.title),
      bold: cell.querySelectorAll('b').length,
      controls: cell.querySelectorAll('button, a').length,
    };
  }));
  step('the list of the versions');

  // The Overview speaks of the version that serves, and of nothing else.
  const overview = async (active, kind) => {
    now.active = active;
    now.kind = kind || 'service';
    await see('settings');
    await page.getByRole('heading', { name: 'Settings', level: 2 }).waitFor();
    asked.length = 0;
    await see('status');
    await page.getByRole('heading', { name: 'Running now' }).waitFor();
    for (let i = 0; i < 50 && active !== null && asked.length === 0; i += 1) await page.waitForTimeout(100);
    await page.waitForFunction(() => document.querySelector('[aria-busy="true"]') === null);
    await page.waitForTimeout(200);
    return { text: await page.evaluate(() => document.querySelector('#tab').innerText), asked: asked.length };
  };
  out.serves_uploaded = await overview(4);
  out.runs_uploaded = await overview(4, 'job');
  out.serves_built = await overview(3);
  out.serves_interpreter = await overview(1);
  out.nothing = await overview(null);
  list = () => answer(503, { code: 'server.unavailable', message: 'The Hub is resting.' });
  out.unread = await overview(4);
  step('the Overview');
  await context.close();
  normalised(out);
}

// The card of the instances counts those that run and names the others.
async function instances(browser, out, step) {
  const { context, page, stub, see } = await deploymentPage(browser, out);
  let states = [];
  await stub('**/api/v1/spaces/' + input.space + '/instances*', () => answer(200, { next: null, items: states.map((state, i) => ({
    id: 'inst' + String(i).padStart(22, '0'), version: 1, state, slots_in_use: 0, slots: 4, started_at: '2026-12-31T08:00:00.000Z', spec_current: true,
  })) }));
  out.counts = [];
  for (const given of input.states) {
    states = given;
    await see('settings');
    await page.getByRole('heading', { name: 'Settings', level: 2 }).waitFor();
    await see('status');
    await page.getByRole('heading', { name: 'Instances' }).waitFor();
    await page.waitForFunction(() => document.querySelector('[aria-busy="true"]') === null);
    out.counts.push(await page.evaluate(() => {
      const card = Array.from(document.querySelectorAll('#tab .card')).find((c) => c.querySelector('h2, h3').textContent === 'Instances');
      return {
        says: card.querySelector('.mt').textContent,
        rows: Array.from(card.querySelectorAll('li .state')).map((e) => e.textContent),
        none: card.textContent.includes('No instance runs.'),
      };
    }));
  }
  step('the counts');
  await context.close();
  normalised(out);
}

run([], async (browser, out, step) => {
  if (input.part === 'names') await names(browser, out, step);
  else if (input.part === 'regions') await regions(browser, out, step);
  else if (input.part === 'errors') await errors(browser, out, step);
  else if (input.part === 'empty') await empty(browser, out, step);
  else if (input.part === 'skip') await skip(browser, out, step);
  else if (input.part === 'loading') await loading(browser, out, step);
  else if (input.part === 'review') await review(browser, out, step);
  else if (input.part === 'alerts') await alerts(browser, out, step);
  else if (input.part === 'long') await long(browser, out, step);
  else if (input.part === 'deployment') await deployment(browser, out, step);
  else if (input.part === 'deployment ends') await deploymentEnds(browser, out, step);
  else if (input.part === 'programs') await programs(browser, out, step);
  else if (input.part === 'instances') await instances(browser, out, step);
  else if (input.part === 'title') await service_title(browser, out, step);
  else throw new Error('unknown part ' + input.part);
});
