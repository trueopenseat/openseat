// Drives a headless browser through the frame of the dashboard (FE-P1): the
// name and the wordmark, the title of each screen, and the live regions.
// See e2e_dashboard_browser.rs, which decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   part       "names" (the wordmark and the titles) "regions" (the live regions) "errors" (a refusal with its code) or "empty" (empty lists)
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
  else if (input.part === 'title') await service_title(browser, out, step);
  else throw new Error('unknown part ' + input.part);
});
