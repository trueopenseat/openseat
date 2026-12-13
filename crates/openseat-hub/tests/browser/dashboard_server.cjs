// Drives a headless Chromium through the rest of the dashboard's
// Administration (dashboard piece D4b): an integration is registered, changed
// and deleted by strong reviews whose pages never show the client secret; a
// backend is stopped and opened by reviews; nodes, images, content types, the
// event log (with its window and its search) and the server's status are read.
// See e2e_dashboard_browser.rs, which decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub        the Hub's origin
//   dashboard  the dashboard's origin
//   cookie     the session cookie of the administrator, who signed in just now
//   password   the administrator's password
//   secret     the client secret typed into the form
'use strict';

const { run, watchConsole } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

run([], async (browser, out, step) => {
  out.posts = [];
  const context = await browser.newContext({ viewport: { width: 1000, height: 800 } });
  context.setDefaultTimeout(30000);
  const eq = input.cookie.indexOf('=');
  await context.addCookies([
    { name: input.cookie.slice(0, eq), value: input.cookie.slice(eq + 1), url: input.hub },
  ]);
  const page = await context.newPage();
  watchConsole(page, out);
  page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
  page.on('request', (r) => {
    if (r.method() !== 'GET' && r.url().startsWith(input.hub + '/api/')) {
      out.posts.push(r.method() + ' ' + r.url().slice(input.hub.length));
    }
  });
  const view = () => page.evaluate(() => document.getElementById('view').innerText);
  const loaded = () =>
    page.waitForFunction(() => document.querySelector('#view [aria-busy]') === null);
  const agree = async (key, name) => {
    await page.waitForURL(/\/auth\/review\//);
    out[key] = await page.evaluate(() => document.body.innerText);
    await page.locator('input[name=password]').fill(input.password);
    await page.locator('input[name=confirm]').fill(name);
    await page.getByRole('button', { name: 'Make these changes' }).click();
  };
  const back = async () => {
    await page.waitForURL(input.dashboard + '/**');
    await page.getByText('The change was made.').waitFor();
    await loaded();
  };
  const part = async (name, heading) => {
    await page.getByRole('link', { name, exact: true }).click();
    await page.getByRole('heading', { name: heading, level: 2 }).waitFor();
    await loaded();
  };

  await page.goto(input.dashboard + '/#/admin/integrations');
  await page.getByRole('heading', { name: 'Integrations', level: 2 }).waitFor();
  await loaded();
  out.empty_integrations = await view();

  // ---- an integration is registered ----------------------------------------
  await page.getByText('Register another OAuth 2 service', { exact: true }).click();
  await page.locator('#new-integration-oauth2-name').fill('corp-git');
  await page.locator('#new-integration-oauth2-display').fill('Corp Git');
  await page.locator('#new-integration-oauth2-client').fill('hub-client');
  await page.locator('#new-integration-oauth2-secret').fill(input.secret);
  await page.locator('#new-integration-oauth2-scopes').fill('read write');
  await page.locator('#new-integration-oauth2-authorize_url').fill('https://git.example.test/authorize');
  await page.locator('#new-integration-oauth2-token_url').fill('https://git.example.test/token');
  await page.locator('#new-integration-oauth2-userinfo_url').fill('https://git.example.test/user');
  await page.getByRole('button', { name: 'Review: users connect their own accounts' }).click();
  await agree('create_review', 'corp-git');
  await back();
  await page.getByRole('cell', { name: 'corp-git', exact: true }).waitFor();
  out.integrations_after_create = await view();
  step('an integration is registered by a review that does not show its secret');

  // ---- a change ------------------------------------------------------------
  await page.getByText('Change corp-git', { exact: true }).click();
  await page.locator('#display-corp-git').fill('Git of the corporation');
  await page.locator('#secret-corp-git').fill('REPLACEMENT-secret-2');
  await page.getByRole('button', { name: 'Review the change', exact: true }).click();
  await agree('update_review', 'corp-git');
  await back();
  await page.getByRole('cell', { name: 'Git of the corporation', exact: true }).waitFor();
  out.integrations_after_update = await view();
  step('an integration is changed');
  // Nothing different: a note, and no review.
  await page.getByText('Change corp-git', { exact: true }).click();
  await page.getByRole('button', { name: 'Review the change', exact: true }).click();
  await page.getByText('Nothing is different from what the integration has.').waitFor();
  step('a change of nothing is not prepared');

  // ---- a refusal when prepared stays on the screen ---------------------------
  await page.getByText('Register GitHub', { exact: true }).click();
  await page.locator('#new-integration-github-name').fill('corp-git');
  await page.locator('#new-integration-github-client').fill('x');
  await page.locator('#new-integration-github-secret').fill('y');
  await page.getByRole('button', { name: 'Review the registration' }).click();
  await page.getByText(/already an integration named/).waitFor();
  out.refused_here = page.url().startsWith(input.dashboard);
  step('a name taken is refused when prepared');

  // ---- a delete --------------------------------------------------------------
  await page.getByRole('button', { name: 'Delete corp-git' }).click();
  await agree('delete_review', 'corp-git');
  await back();
  await page.getByText('There are no integrations.').waitFor();
  step('an integration is deleted');

  // ---- backends --------------------------------------------------------------
  await part('Backends', 'Backends');
  out.backends_screen = await view();
  await page.getByRole('button', { name: 'Close ' + input.backend }).click();
  await page.getByText(/is the default backend/).first().waitFor();
  out.default_close_refused = await view();
  step('closing the default backend is refused when prepared');
  await page.getByRole('button', { name: 'Stop ' + input.backend }).click();
  await agree('stop_review', input.backend);
  await back();
  await page.getByRole('cell', { name: 'stopped', exact: true }).waitFor();
  step('a backend is stopped by a review');
  await page.getByRole('button', { name: 'Open ' + input.backend }).click();
  await agree('open_review', input.backend);
  await back();
  await page.getByRole('cell', { name: 'open', exact: true }).waitFor();
  step('a backend is opened by a review');

  // ---- the reads -------------------------------------------------------------
  await part('Nodes', 'Nodes');
  await page.getByText('(this node)').waitFor();
  out.nodes_screen = await view();
  if (input.second_node) {
    // A node beside this one: a drain is offered for both, by a review, with a
    // deadline; the node left is then the only active one and is offered none.
    out.drain_offered_for_this = await page.getByRole('button', { name: 'Drain ' + input.own_node }).count();
    await page.locator('#drain-deadline').fill('1h');
    await page.getByRole('button', { name: 'Drain ' + input.second_node }).click();
    await agree('drain_review', input.second_node);
    await back();
    await page.getByText('Draining since').waitFor();
    out.nodes_after_drain = await view();
    out.drain_buttons_after = await page.getByRole('button', { name: /^Drain / }).count();
    step('a node is drained by a review');
  }
  await part('Images', 'Images');
  out.images_screen = await view();
  await part('Content types', 'Content types and interpreters');
  await page.getByRole('heading', { name: 'Content types', level: 3 }).waitFor();
  out.types_screen = await view();
  await part('Server status', 'Server status');
  await page.getByRole('heading', { name: 'The Hub', level: 3 }).waitFor();
  out.status_screen = await view();
  step('nodes, images, content types and the status are read');

  // ---- the event log ---------------------------------------------------------
  await part('Event log', 'Event log');
  await page.getByRole('cell', { name: 'integration.created', exact: true }).first().waitFor();
  out.events_screen = await view();
  await page.locator('#event-search').fill('backend.state_changed');
  out.events_searched = await view();
  await page.locator('#event-search').fill('');
  await page.getByRole('button', { name: 'The last hour', exact: true }).click();
  await loaded();
  out.events_hour = await view();
  step('the event log is read, searched and given a window');

  await page.setViewportSize({ width: 320, height: 700 });
  out.overflow_at_320 = await page.evaluate(() => document.documentElement.scrollWidth - 320);
  out.final_storage = await page.evaluate(() => JSON.stringify(Object.assign({}, window.sessionStorage)));
  await context.close();
});
