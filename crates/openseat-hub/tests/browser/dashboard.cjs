// Drives a headless Chromium through the dashboard (order 037, D3b): the
// exchange for a token, the list, a space's page, a followed log, the
// renewal, and sign-out. See e2e_dashboard_browser.rs, which decides from
// what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub        the Hub's origin, e.g. "http://localhost:4567"
//   dashboard  the dashboard's origin, e.g. "http://dash.localhost:4567"
//   cookie     the Hub's session cookie of the signed-in person, "name=value"
//   space      the name of a space the person has
//   title      the foreign text that space has as its title
'use strict';

const { run, watchConsole, endedByThePage, enter } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

run([], async (browser, out, step) => {
  const context = await browser.newContext({ viewport: { width: 1000, height: 800 } });
  context.setDefaultTimeout(30000);
  const eq = input.cookie.indexOf('=');
  await context.addCookies([
    { name: input.cookie.slice(0, eq), value: input.cookie.slice(eq + 1), url: input.hub },
  ]);
  const page = await context.newPage();
  watchConsole(page, out);
  page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
  // A followed stream the page itself ends (a screen change, a reload) is
  // aborted by design.
  page.on('requestfailed', (r) => {
    const why = (r.failure() || {}).errorText;
    if (!endedByThePage(why)) out.console_errors.push('failed: ' + r.url() + ' ' + why);
  });
  page.on('console', (m) => out.console_all = (out.console_all || []).concat(m.type() + ': ' + m.text()));
  out.violations = [];
  await page.addInitScript(() => {
    window.__violations = [];
    document.addEventListener('securitypolicyviolation', (e) => {
      window.__violations.push(e.effectiveDirective + ' ' + e.blockedURI);
    });
  });
  out.renewals = 0;
  out.navigations = [];
  page.on('request', (r) => {
    if (r.url().endsWith('/api/v1/auth/dashboard-token/renew')) out.renewals += 1;
    if (r.isNavigationRequest() && r.frame() === page.mainFrame()) out.navigations.push(r.url());
  });

  // The exchange, then the list.
  await enter(page, input.dashboard + '/');
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  await page.getByRole('link', { name: input.space, exact: true }).waitFor();
  step('the list is shown after the exchange');
  out.landed_url = page.url();
  out.list_text = await page.evaluate(() => document.getElementById('view').innerText);
  out.title_cell = await page.evaluate((space) => {
    const link = Array.from(document.querySelectorAll('td a')).find((a) => a.textContent === space);
    return link ? link.closest('tr').children[1].textContent : null;
  }, input.space);
  out.foreign_elements = await page.evaluate(() => ({
    images: document.querySelectorAll('img').length,
    scripts_in_body: document.querySelectorAll('body script').length,
    handlers: document.querySelectorAll('[onerror],[onclick],[onload]').length,
    pwned: window.__pwned === undefined ? null : window.__pwned,
  }));
  out.storage = await page.evaluate(() => ({
    local: JSON.stringify(Object.assign({}, window.localStorage)),
    session: JSON.stringify(Object.assign({}, window.sessionStorage)),
    cookie: document.cookie,
  }));
  out.hash_after_exchange = await page.evaluate(() => window.location.hash);

  // A space's page.
  await page.getByRole('link', { name: input.space, exact: true }).click();
  await page.getByRole('heading', { name: input.space }).waitFor();
  step('the space page');
  out.status_url = page.url();
  out.status_text = await page.evaluate(() => document.getElementById('view').innerText);
  for (const tab of ['Versions', 'Deployments', 'Logs']) {
    await page.getByRole('link', { name: tab, exact: true }).click();
    await page.getByRole('heading', { name: tab === 'Logs' ? 'Logs' : tab, level: 2 }).waitFor();
    await page.waitForFunction(() => document.querySelector('#tab [aria-busy]') === null);
    out['tab_' + tab.toLowerCase()] = await page.evaluate(() => document.getElementById('tab').innerText);
    out['tab_' + tab.toLowerCase() + '_url'] = page.url();
  }
  step('the tabs');
  // The interpreter's name is text: no element is made of its markup.
  await page.getByRole('link', { name: 'Versions', exact: true }).click();
  await page.getByRole('cell', { name: '<b>3.13</b>' }).waitFor();
  out.version_bold_elements = await page.evaluate(() => document.querySelectorAll('#view b').length);
  // One deployment: its page follows the log.
  await page.getByRole('link', { name: 'Deployments', exact: true }).click();
  await page.getByRole('link', { name: 'Open', exact: true }).click();
  await page.getByText('The log has ended.').waitFor();
  out.deployment_page = await page.evaluate(() => document.getElementById('tab').innerText);
  step('the deployment page');
  await page.getByRole('link', { name: 'Logs', exact: true }).click();
  await page.getByRole('heading', { name: 'Logs', level: 2 }).waitFor();
  await page.getByText('Following.').waitFor();
  step('the log is followed');

  // A reload keeps the address, and the dashboard goes through the Hub again.
  await page.reload();
  await page.getByRole('heading', { name: 'Logs' }).waitFor();
  out.after_reload_url = page.url();
  step('reload');

  // The token is old: the next call renews it first.
  await page.evaluate(() => { endsAt = 0; });
  await page.getByRole('link', { name: 'Status', exact: true }).click();
  await page.getByRole('heading', { name: input.space }).waitFor();
  await page.getByRole('heading', { name: 'Instances' }).waitFor();
  await page.waitForFunction(() => document.querySelector('#tab [aria-busy]') === null);
  step('after a renewal the page still reads');

  // 320 pixels wide.
  await page.setViewportSize({ width: 320, height: 700 });
  out.overflow_at_320 = await page.evaluate(() => document.documentElement.scrollWidth - 320);
  await page.setViewportSize({ width: 1000, height: 800 });

  out.renewals_after_the_forced_one = out.renewals;
  out.console_errors_before_probes = out.console_errors.slice();
  // Probes of the policy, started from a timer of the page itself (DB-21),
  // not through the driver.
  out.probes = await page.evaluate(() => new Promise((resolve) => {
    setTimeout(() => {
      const tried = {};
      const probe = (name, f) => { try { f(); tried[name] = 'allowed'; } catch (e) { tried[name] = e.name; } };
      probe('innerHTML', () => { document.createElement('div').innerHTML = '<i>x</i>'; });
      probe('eval', () => { eval('1'); });
      probe('script_src', () => { document.createElement('script').src = 'http://other.test/x.js'; });
      probe('new_function', () => { new Function('return 1'); });
      resolve(tried);
    }, 0);
  }));
  out.policy_violations = await page.evaluate(() => window.__violations.filter((v) => !/eval|trusted-types/.test(v)));

  // Calls that come while a renewal is under way wait for it, and one token
  // is renewed once. The Hub's answer is held back for a while so that all
  // three calls are queued.
  const renewalPattern = '**/api/v1/auth/dashboard-token/renew';
  const renewalsBefore = out.renewals;
  await page.route(renewalPattern, async (route) => {
    await new Promise((r) => setTimeout(r, 600));
    await route.continue();
  });
  out.queued = await page.evaluate(async () => {
    endsAt = 0;
    const started = performance.now();
    const results = await Promise.allSettled([
      call('/api/v1/users/me'), call('/api/v1/spaces?limit=1'), call('/api/v1/users/me'),
    ]);
    return { statuses: results.map((r) => r.status), ms: performance.now() - started };
  });
  await page.unroute(renewalPattern);
  out.queued.renewals = out.renewals - renewalsBefore;
  step('calls queued during a renewal');

  // The answer to a renewal is lost (the Hub made the successor, the page
  // never saw it): the token is not sent again. The page goes through the
  // Hub once, whatever number of calls were waiting.
  const lostBefore = out.renewals;
  const tripsBefore = out.navigations.filter((u) => u.includes('/auth/dashboard?')).length;
  await page.route(renewalPattern, async (route) => {
    await route.fetch();
    await route.abort('failed');
  });
  const tripStarted = page.waitForRequest((r) => r.url().includes('/auth/dashboard?'));
  await page.evaluate(() => {
    endsAt = 0;
    window.__lost = Promise.allSettled([
      call('/api/v1/users/me'), call('/api/v1/spaces?limit=1'), call('/api/v1/users/me'),
    ]);
  });
  await tripStarted;
  await page.waitForFunction(() => window.__lost === undefined);
  await page.getByRole('heading', { name: input.space }).waitFor();
  await page.waitForFunction(() => document.querySelector('#tab [aria-busy]') === null);
  await page.unroute(renewalPattern);
  out.lost = {
    renewals: out.renewals - lostBefore,
    trips: out.navigations.filter((u) => u.includes('/auth/dashboard?')).length - tripsBefore,
    has_token: await page.evaluate(() => haveToken()),
    session_storage: await page.evaluate(() => JSON.stringify(Object.assign({}, window.sessionStorage))),
  };
  step('a lost renewal is not sent again');

  // The guard against a loop: the Hub keeps refusing the token, so the page
  // gives up after three trips and says so, and leaves nothing in storage.
  const second = await context.newPage();
  const trips = [];
  second.on('request', (r) => { if (r.url().includes('/auth/dashboard?')) trips.push(r.url()); });
  await second.route('**/api/v1/users/me', async (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    return route.fulfill({
      status: 401,
      contentType: 'application/json',
      headers: { 'access-control-allow-origin': input.dashboard },
      body: JSON.stringify({ code: 'auth.invalid_credentials', message: 'no' }),
    });
  });
  await enter(second, input.dashboard + '/');
  await second.locator('#view').getByText('The Hub did not give the dashboard a sign-in').waitFor();
  await second.waitForTimeout(500);
  out.loop = {
    trips: trips.length,
    again_button: await second.getByRole('button', { name: 'Sign in again' }).count(),
    session_storage: await second.evaluate(() => JSON.stringify(Object.assign({}, window.sessionStorage))),
  };
  await second.close();
  step('the loop guard');

  // An address that is not valid text is no screen; the skip link keeps its
  // target.
  await page.evaluate(() => { window.location.hash = '#/spaces/%E0'; });
  await page.getByText('There is no such screen.').waitFor();
  out.bad_route_text = await page.evaluate(() => document.getElementById('view').innerText);
  out.skip_href = await page.evaluate(() => {
    const a = document.querySelector('a.skip');
    return a === null ? null : a.getAttribute('href');
  });
  await page.evaluate(() => { window.location.hash = '#/'; });
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  step('a bad address and the skip link');

  // A log keeps one text node per line, drops the oldest, and is drawn once
  // a frame however many lines came in it.
  out.log_view = await page.evaluate(() => new Promise((resolve) => {
    const raf = window.requestAnimationFrame.bind(window);
    let frames = 0;
    window.requestAnimationFrame = (f) => { frames += 1; return raf(f); };
    const pre = h('pre', null);
    const empty = h('p', null, 'none');
    const view = logView(pre, 5, empty);
    const emptyAtStart = empty.hidden;
    for (let i = 1; i <= 12; i += 1) view.push('line ' + i);
    window.requestAnimationFrame = raf;
    raf(() => {
      const nodes = Array.from(pre.childNodes);
      view.push('line 13');
      raf(() => {
        const after = Array.from(pre.childNodes);
        resolve({
          frames,
          count: nodes.length,
          text: nodes.map((n) => n.textContent).join(''),
          only_text_nodes: nodes.every((n) => n.nodeType === 3),
          kept_nodes: after.length === 5 && after.slice(0, 4).every((n, i) => n === nodes[i + 1]),
          last: after.length > 0 ? after[after.length - 1].textContent : null,
          empty_at_start: emptyAtStart,
          empty_after: empty.hidden,
        });
      });
    });
  }));
  step('the log is appended by line');

  // Sign out: the token is forgotten and the browser goes to the Hub.
  await page.getByRole('link', { name: 'Sign out at the Hub' }).click();
  await page.waitForURL(input.hub + '/');
  out.signed_out_url = page.url();
  step('sign out');
  await context.close();
});
