// Runs axe-core over the screens of the dashboard (FE-P1, K9), in both colour
// schemes, at 320 and at 1280 pixels. It reports; the Rust test decides. See
// e2e_dashboard_axe.rs. The policy is not what is tested here, so the browser
// is told to leave the page's policy aside (`bypassCSP`) for axe's own script.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub        the Hub's origin
//   dashboard  the dashboard's origin
//   admin      the session cookie, "name=value", of an administrator who owns
//              the spaces `service` and `job` and has an API token
//   reader     the session cookie of a person with no space
//   other      the name of that person
//   service    the name of a service space with a version and a deployment
//   job        the name of a job space with a run
'use strict';

const fs = require('fs');
const { run, watchConsole, endedByThePage, enter } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);
const AXE = fs.readFileSync(require.resolve('axe-core/axe.min.js'), 'utf8');
const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'wcag22aa'];
const ADMIN_PARTS = ['users', 'groups', 'roles', 'integrations', 'backends', 'nodes', 'images', 'types', 'events', 'status'];

const INSTANCE = '3f2a19c0-1111-4222-8333-444455556666';

function cors() {
  return { 'access-control-allow-origin': input.dashboard };
}

async function context(browser, cookie, scheme, width) {
  const made = await browser.newContext({
    viewport: { width, height: 800 },
    colorScheme: scheme,
    bypassCSP: true,
  });
  made.setDefaultTimeout(30000);
  const eq = cookie.indexOf('=');
  await made.addCookies([{ name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub }]);
  return made;
}

// The one instance of the service, and a short log of it: the Hub's answers
// for them are made here, since a test Hub runs nothing.
async function instanceRoutes(page) {
  await page.route(input.hub + '/api/v1/spaces/' + input.service + '/instances*', (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    return route.fulfill({
      status: 200, contentType: 'application/json', headers: cors(),
      body: JSON.stringify({ items: [{ id: INSTANCE, version: 1, state: 'serving', slots_in_use: 1, slots: 4, started_at: '2026-12-22T10:00:00Z', spec_current: true }], next: null }),
    });
  });
  await page.route(input.hub + '/api/v1/spaces/' + input.service + '/logs*', (route) => {
    if (route.request().method() === 'OPTIONS') return route.continue();
    const line = (stream, text) => 'event: line\ndata: ' + JSON.stringify({ at: '2026-12-22T10:00:01Z', instance: INSTANCE, stream, text }) + '\n\n';
    return route.fulfill({ status: 200, headers: { ...cors(), 'content-type': 'text/event-stream' }, body: line('stdout', 'ready') + line('stderr', 'a warning') });
  });
}

async function settle(page) {
  await page.waitForFunction(() => document.querySelector('[aria-busy="true"]') === null);
  await page.waitForTimeout(150);
}

async function go(page, hash) {
  await page.evaluate((h) => { window.location.hash = h; }, hash);
  await page.waitForFunction((h) => window.location.hash === h, hash);
  await page.locator('#view h1, #view h2, #view .problem').first().waitFor();
  await settle(page);
}

async function check(page, out, address, scheme, width) {
  await page.addScriptTag({ content: AXE });
  const found = await page.evaluate(async (tags) => {
    const result = await window.axe.run(document, { runOnly: { type: 'tag', values: tags } });
    return result.violations.map((v) => ({ rule: v.id, impact: v.impact, targets: v.nodes.map((n) => n.target.join(' ')).slice(0, 5), nodes: v.nodes.length }));
  }, TAGS);
  const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
  out.screens += 1;
  for (const f of found) out.findings.push({ ...f, address, scheme, width });
  if (overflow > 0) {
    const wide = await page.evaluate(() => Array.from(document.querySelectorAll('body *'))
      .filter((e) => e.closest('.scroll') === null && e.getBoundingClientRect().right > document.documentElement.clientWidth + 1)
      .slice(0, 4)
      .map((e) => e.tagName.toLowerCase() + (e.className ? '.' + e.className : '') + ' ' + e.textContent.slice(0, 50)));
    out.scrolls.push({ address, scheme, width, overflow, wide });
  }
}

// The hrefs a page shows that match a selector, as hashes.
const hashes = (page, selector) => page.evaluate((s) => Array.from(document.querySelectorAll(s)).map((a) => a.getAttribute('href')), selector);

async function visit(browser, out, cookie, scheme, width, body) {
  const made = await context(browser, cookie, scheme, width);
  const page = await made.newPage();
  watchConsole(page, out);
  page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
  page.on('requestfailed', (r) => {
    const why = (r.failure() || {}).errorText;
    if (!endedByThePage(why)) out.console_errors.push('failed: ' + r.url() + ' ' + why);
  });
  await instanceRoutes(page);
  await enter(page, input.dashboard + '/');
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  await settle(page);
  await body(page, (address) => check(page, out, address, scheme, width));
  await made.close();
}

run([], async (browser, out, step) => {
  out.findings = [];
  out.scrolls = [];
  out.screens = 0;
  out.addresses = new Set();
  for (const scheme of ['light', 'dark']) {
    for (const width of [320, 1280]) {
      // The list without spaces.
      await visit(browser, out, input.reader, scheme, width, async (page, axe) => {
        await axe('#/ (no space)');
        await go(page, '#/galaxies');
        await axe('#/galaxies (none)');
      });
      await visit(browser, out, input.admin, scheme, width, async (page, axe) => {
        const seen = async (hash) => {
          out.addresses.add(hash);
          await go(page, hash);
          await axe(hash);
        };
        await axe('#/ (spaces)');
        // Every part of a service and of a job, as the page offers them.
        for (const space of [input.service, input.job]) {
          await go(page, '#/spaces/' + space);
          for (const href of await hashes(page, 'nav[aria-label="Parts of the space"] a, nav.more a')) await seen(href);
        }
        // One run, one deployment, the log of one instance.
        await go(page, '#/spaces/' + input.job + '/runs');
        const runLink = (await hashes(page, '#view a[href*="/runs/"]'))[0];
        if (runLink) await seen(runLink);
        await go(page, '#/spaces/' + input.service + '/deployments');
        const deployLink = (await hashes(page, '#view a[href*="/deployments/"]'))[0];
        if (deployLink) await seen(deployLink);
        await seen('#/spaces/' + input.service + '/logs/' + INSTANCE);
        // Administration, and the screens that say no.
        for (const part of ADMIN_PARTS) await seen('#/admin/' + part);
        // The Integrations screen with its panels open: each service of the
        // add panel, with problems shown, after discovery, and Edit; and the
        // question of a job's Integrations.
        await go(page, '#/admin/integrations');
        await page.getByRole('button', { name: 'Add an integration', exact: true }).click();
        for (const service of ['github', 'gitlab', 'oauth2']) {
          await page.locator('#new-integration-service-' + service).check();
          await axe('#/admin/integrations (add ' + service + ')');
        }
        await page.locator('#new-integration-review').click();
        await axe('#/admin/integrations (add, with problems)');
        await page.route(input.hub + '/api/v1/integration-discovery*', (route) => {
          if (route.request().method() === 'OPTIONS') return route.continue();
          return route.fulfill({
            status: 200, contentType: 'application/json', headers: cors(),
            body: JSON.stringify({ issuer: 'https://id.example.test', authorize_url: 'https://id.example.test/a', token_url: 'https://id.example.test/t', userinfo_url: 'https://id.example.test/u', scopes_supported: ['openid', 'email'], client_credentials: false }),
          });
        });
        await page.locator('#new-integration-discover').fill('https://id.example.test');
        await page.locator('#new-integration-find').click();
        await page.locator('#new-integration-offered-email').waitFor();
        await axe('#/admin/integrations (add, after discovery)');
        await page.getByRole('button', { name: 'Cancel', exact: true }).click();
        await page.getByRole('button', { name: 'Edit gh', exact: true }).click();
        await axe('#/admin/integrations (edit)');
        await go(page, '#/spaces/' + input.job + '/integrations');
        await page.getByRole('button', { name: /^Connect / }).first().click();
        await page.getByRole('group', { name: 'Whose account does the application use?' }).waitFor();
        await axe('#/spaces/job/integrations (whose account)');
        // The person's tokens, and what one of them can do now.
        await seen('#/tokens');
        await page.getByText('What it can do now', { exact: true }).first().click();
        await page.locator('#view details li').first().waitFor();
        await settle(page);
        await axe('#/tokens (what it can do now)');
        // The Roles screens: a role with its form, a locked one, the form of a
        // server role, and the form of a space role with the Hub's refusal of
        // the name.
        await seen('#/admin/roles/space/viewer');
        await page.getByText('Edit', { exact: true }).click();
        await axe('#/admin/roles/space/viewer (edit)');
        await seen('#/admin/roles/server/admin');
        await seen('#/admin/roles/galaxy/publisher');
        await page.getByText('Edit', { exact: true }).click();
        await page.getByText('Copy', { exact: true }).click();
        await axe('#/admin/roles/galaxy/publisher (edit and copy)');
        await go(page, '#/admin/roles');
        await page.getByText('Create a server role', { exact: true }).click();
        await axe('#/admin/roles (create a server role)');
        await go(page, '#/tokens');
        await go(page, '#/admin/roles');
        await page.getByText('Create a space role', { exact: true }).click();
        const form = page.locator('#view details').filter({ has: page.locator('#space-role-name') });
        await page.locator('#space-role-name').fill('Deployer');
        await form.getByRole('button', { name: 'Review the change: Create a space role', exact: true }).click();
        await form.locator('.problem').waitFor();
        await axe('#/admin/roles (create a space role, refused)');
        // The pickers: the role of an access rule, and the role of an account.
        await go(page, '#/spaces/' + input.service + '/access');
        await page.getByText('Give a user or a group a role', { exact: true }).click();
        await page.locator('#access-role-viewer').waitFor();
        await axe('#/spaces/service/access (give a role)');
        await go(page, '#/admin/users');
        await page.getByRole('button', { name: 'Change the role of ' + input.other, exact: true }).click();
        await page.locator('#role-viewer').waitFor();
        await axe('#/admin/users (change the role)');
        // A galaxy: its three parts, the forms open, a panel and a refusal; and
        // the list with an offer in it.
        await seen('#/galaxies');
        await seen('#/galaxies/analytics');
        await page.getByText('Move a space of yours into this galaxy', { exact: true }).click();
        await page.getByText('Change the limits', { exact: true }).click();
        await page.getByRole('button', { name: 'Offer board to a person', exact: true }).click();
        await axe('#/galaxies/analytics (forms)');
        await seen('#/galaxies/analytics/members');
        await page.getByText('Add a member', { exact: true }).click();
        await page.locator('#new-member-name').fill('nobody-here');
        await page.locator('#new-member-member').check();
        await page.getByRole('button', { name: 'Review the change: Add a member', exact: true }).click();
        await page.locator('#view details .problem').waitFor();
        await axe('#/galaxies/analytics/members (add, refused)');
        await seen('#/galaxies/analytics/volumes');
        await page.getByText('Make a volume', { exact: true }).click();
        await page.getByRole('button', { name: 'Connect to a space: shared', exact: true }).click();
        await axe('#/galaxies/analytics/volumes (make, connect)');
        await page.getByRole('button', { name: 'Change the limit of shared', exact: true }).click();
        await axe('#/galaxies/analytics/volumes (change)');
        await seen('#/galaxies/analytics/events');
        await seen('#/spaces/board');
        await seen('#/spaces/board/access');
        await seen('#/galaxies/not-there');
        await seen('#/nowhere');
        await seen('#/spaces/not-there');
      });
    }
  }
  out.addresses = Array.from(out.addresses).sort();
  step('axe');
});
