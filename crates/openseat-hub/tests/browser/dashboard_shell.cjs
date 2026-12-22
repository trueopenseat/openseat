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

const { run, watchConsole, endedByThePage, enter } = require('./common.cjs');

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
    const link = document.querySelector('header a.wordmark');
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
  await page.getByRole('link', { name: input.space, exact: true }).waitFor();
  await page.evaluate(() => {
    window.__note = document.getElementById('note');
    window.__alert = document.getElementById('alert');
  });
  await page.getByRole('link', { name: input.space, exact: true }).click();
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
    return route.fulfill(answer(200, { state: 'completed', changes_made: 1, changes_total: 1 }));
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
}

async function empty(browser, out, step) {
  const read = async (page) => page.evaluate(() => Array.from(document.querySelectorAll('#view .empty')).map((e) => ({
    text: Array.from(e.querySelectorAll('p')).map((p) => p.textContent).join(' | '),
    commands: Array.from(e.querySelectorAll('code')).map((c) => c.textContent),
  })));
  const list = async (cookie, key) => {
    const context = await signedIn(browser, cookie);
    const page = await context.newPage();
    watch(page, out);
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
    await page.locator('#view .empty').first().waitFor();
    out['tab_' + (tab === '' ? 'status' : tab)] = await read(page);
  }
  step('the empty parts of a space');
  await context.close();
}

run([], async (browser, out, step) => {
  if (input.part === 'names') await names(browser, out, step);
  else if (input.part === 'regions') await regions(browser, out, step);
  else if (input.part === 'errors') await errors(browser, out, step);
  else if (input.part === 'empty') await empty(browser, out, step);
  else throw new Error('unknown part ' + input.part);
});
