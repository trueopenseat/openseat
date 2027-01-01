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

const { setState, stateShown, run, watchConsole } = require('./common.cjs');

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

  // ---- the screen says what it is for, and the panel opens at its heading --
  const add = page.getByRole('button', { name: 'Add an integration', exact: true });
  await add.click();
  out.panel_focus = await page.evaluate(() => document.activeElement.textContent);
  out.service_radios = await page.getByRole('radio').evaluateAll((rs) => rs.map((r) => r.id));
  const shown = (selector) => page.locator(selector).isVisible();
  const fieldsOf = async () => ({
    client: await shown('#new-integration-client'),
    base: await shown('#new-integration-base'),
    authorize: await shown('#new-integration-authorize'),
    discover: await shown('#new-integration-discover'),
    kind: await shown('#new-integration-kind-service'),
  });
  out.fields_github = await fieldsOf();
  await page.locator('#new-integration-service-gitlab').check();
  out.fields_gitlab = await fieldsOf();
  await page.locator('#new-integration-service-oauth2').check();
  out.fields_oauth2 = await fieldsOf();
  const advanced = page.locator('#integration-panel details');
  out.advanced_closed = !(await advanced.evaluate((d) => d.open));
  step('choosing a service shows only its fields');

  // ---- the redirect address follows the name ---------------------------------
  const redirect = () => page.locator('#new-integration-redirect').inputValue();
  out.redirect_empty = await redirect();
  await page.locator('#new-integration-name').fill('corp-git');
  out.redirect_named = await redirect();
  out.copy_enabled = await page.getByRole('button', { name: 'Copy redirect address' }).isEnabled();
  await page.locator('#new-integration-name').fill('Bad Name');
  out.name_error = await page.locator('#new-integration-name-err').innerText();
  out.name_invalid = await page.locator('#new-integration-name').getAttribute('aria-invalid');
  out.copy_enabled_bad = await page.getByRole('button', { name: 'Copy redirect address' }).isEnabled();
  step('the redirect address follows the name, and the name rule is checked as typed');

  // ---- problems are said under their fields, and the first is focused -------
  await page.locator('#new-integration-name').fill('');
  await page.locator('#new-integration-review').click();
  out.problem_message = await page.locator('#integration-panel #new-integration-note').innerText();
  out.step_headings = await page.evaluate(() => ({
    panel: document.querySelectorAll('#integration-panel h3').length,
    steps: document.querySelectorAll('#integration-panel h4').length,
  }));
  out.problem_focus = await page.evaluate(() => document.activeElement.id);
  out.problem_fields = await page.evaluate(() =>
    Array.from(document.querySelectorAll('#integration-panel [aria-invalid="true"]')).map((i) => ({
      id: i.id,
      described: i.getAttribute('aria-describedby'),
      error: document.getElementById(i.id + '-err').innerText,
    })));
  out.posts_before_problem_ok = out.posts.length;
  out.advanced_with_faults = await advanced.evaluate((d) => d.open);
  await advanced.locator('summary').click();
  step('problems are shown under their fields');

  // ---- discovery: the Hub refuses an address, and nothing changes ----------
  await page.locator('#new-integration-discover').fill('https://10.20.30.40/realms/x');
  await page.locator('#new-integration-find').click();
  await page.locator('#new-integration-discover-err').waitFor();
  out.discover_refused = await page.locator('#new-integration-discover-err').innerText();
  out.authorize_after_refusal = await page.locator('#new-integration-authorize').inputValue();
  // An address that is not https is refused by the page itself, with no call.
  await page.locator('#new-integration-discover').fill('http://id.example.test');
  await page.locator('#new-integration-find').click();
  out.discover_http = await page.locator('#new-integration-discover-err').innerText();
  step('a refused discovery says why and changes nothing');

  // ---- discovery: the fields are filled from the answer ----------------------
  const cors = { 'access-control-allow-origin': '*', 'access-control-allow-headers': '*', 'access-control-allow-methods': '*' };
  let answerNo = 1;
  await page.route('**/api/v1/integration-discovery?*', async (route) => {
    if (route.request().method() === 'OPTIONS') {
      await route.fulfill({ status: 204, headers: cors });
      return;
    }
    out.discover_request = route.request().url().slice(input.hub.length);
    await route.fulfill({
      status: 200,
      headers: cors,
      contentType: 'application/json',
      body: JSON.stringify(answerNo === 2 ? {
        issuer: 'https://other.example.test',
        authorize_url: 'https://other.example.test/authorize',
        token_url: 'https://other.example.test/token',
        scopes_supported: ['openid'],
        client_credentials: true,
      } : {
        issuer: 'https://git.example.test',
        authorize_url: 'https://git.example.test/authorize',
        token_url: 'https://git.example.test/token',
        userinfo_url: 'https://git.example.test/user',
        revoke_url: 'https://git.example.test/revoke',
        account_id_field: 'sub',
        account_name_field: 'preferred_username',
        scopes_supported: ['openid', 'read', 'write'],
        client_credentials: false,
      }),
    });
  });
  await page.locator('#new-integration-discover').fill('https://git.example.test');
  await page.locator('#new-integration-find').click();
  await page.waitForFunction(() => document.getElementById('new-integration-token').value !== '');
  const value = (id) => page.locator('#' + id).inputValue();
  out.discovered = {
    authorize: await value('new-integration-authorize'),
    token: await value('new-integration-token'),
    userinfo: await value('new-integration-userinfo'),
    revoke: await value('new-integration-revoke'),
    id_field: await value('new-integration-id-field'),
    name_field: await value('new-integration-name-field'),
    scopes: await value('new-integration-scopes'),
  };
  out.discover_message = await page.locator('#integration-panel #new-integration-find-note').innerText();
  out.offered = await page.locator('#new-integration-offered-read').isVisible();
  out.discover_error_cleared = await page.locator('#new-integration-discover-err').isHidden();
  out.credentials_note = await page.locator('#new-integration-creds').innerText();
  out.advanced_after_discovery = await advanced.evaluate((d) => d.open);
  // A second discovery empties what its answer leaves out, and offers its own scopes.
  answerNo = 2;
  await page.locator('#new-integration-discover').fill('https://other.example.test');
  await page.locator('#new-integration-find').click();
  await page.waitForFunction(() => document.getElementById('new-integration-token').value.includes('other'));
  out.second_discovery = {
    authorize: await value('new-integration-authorize'),
    userinfo: await value('new-integration-userinfo'),
    revoke: await value('new-integration-revoke'),
    id_field: await value('new-integration-id-field'),
    name_field: await value('new-integration-name-field'),
    offered_read: await page.locator('#new-integration-offered-read').count(),
    message: await page.locator('#integration-panel #new-integration-find-note').innerText(),
  };
  out.advanced_after_poor_discovery = await advanced.evaluate((d) => d.open);
  answerNo = 1;
  await page.locator('#new-integration-discover').fill('https://git.example.test');
  await page.locator('#new-integration-find').click();
  await page.waitForFunction(() => document.getElementById('new-integration-userinfo').value !== '');
  await page.locator('#new-integration-offered-read').waitFor();
  // A scope offered is ticked into the field, and typed into the field it is ticked.
  await page.locator('#new-integration-offered-read').check();
  await page.locator('#new-integration-offered-write').check();
  out.scopes_ticked = await value('new-integration-scopes');
  await page.locator('#new-integration-scopes').fill('read');
  out.write_unticked = await page.locator('#new-integration-offered-write').isChecked();
  out.read_still_ticked = await page.locator('#new-integration-offered-read').isChecked();
  await page.locator('#new-integration-scopes').fill('read write');
  step('discovery fills the form from the answer');

  // ---- an integration is registered ----------------------------------------
  await page.locator('#new-integration-name').fill('corp-git');
  await page.locator('#new-integration-display').fill('Corp Git');
  await page.locator('#new-integration-client').fill('hub-client');
  await page.locator('#new-integration-secret').fill(input.secret);
  await page.getByRole('button', { name: 'Review and create', exact: true }).click();
  await agree('create_review', 'corp-git');
  await back();
  await page.locator('td', { hasText: 'corp-git' }).first().waitFor();
  out.integrations_after_create = await view();
  step('an integration is registered by a review that does not show its secret');

  // ---- a change --------------------------------------------------------------
  const manage = page.getByRole('button', { name: 'Edit corp-git', exact: true });
  await manage.click();
  out.manage_panel = await view();
  out.manage_redirect = await page.locator('#manage-redirect').inputValue();
  out.manage_focus = await page.evaluate(() => document.activeElement.textContent);
  out.manage_headings = await page.evaluate(() => ({
    panel: document.querySelectorAll('#integration-panel h3').length,
    parts: Array.from(document.querySelectorAll('#integration-panel h4')).map((h) => h.textContent),
    // The sentence about what cannot change comes after the facts it speaks of.
    note_after_facts: !!(document.querySelector('#integration-panel dl').compareDocumentPosition(
      Array.from(document.querySelectorAll('#integration-panel .help')).find((p) => p.textContent.startsWith('These cannot change'))) & Node.DOCUMENT_POSITION_FOLLOWING),
  }));
  await page.locator('#manage-display').fill('Git of the corporation');
  await page.locator('#manage-secret').fill('REPLACEMENT-secret-2');
  await page.getByRole('button', { name: 'Review the change', exact: true }).click();
  await agree('update_review', 'corp-git');
  await back();
  await page.locator('td', { hasText: 'Git of the corporation' }).first().waitFor();
  out.integrations_after_update = await view();
  step('an integration is changed');
  // Nothing different: a note, and no review. Closing gives the keyboard back.
  await manage.click();
  await page.getByRole('button', { name: 'Review the change', exact: true }).click();
  await page.getByText('Nothing is different from what the integration has.').waitFor();
  out.manage_note_in_panel = await page.locator('#integration-panel #manage-note').innerText();
  await page.getByRole('button', { name: 'Close', exact: true }).click();
  out.focus_back = await page.evaluate(() => document.activeElement.getAttribute('aria-label'));
  step('a change of nothing is not prepared');

  // ---- a refusal when prepared stays on the screen ---------------------------
  await add.click();
  await page.locator('#new-integration-name').fill('corp-git');
  await page.locator('#new-integration-client').fill('x');
  await page.locator('#new-integration-secret').fill('y');
  await page.getByRole('button', { name: 'Review and create', exact: true }).click();
  await page.getByText(/already an integration named/).waitFor();
  out.refused_in_panel = await page.locator('#integration-panel #new-integration-note').innerText();
  out.refused_here = page.url().startsWith(input.dashboard);
  // A message goes with its panel: closed and opened again, the panel has none.
  await page.getByRole('button', { name: 'Cancel', exact: true }).click();
  await add.click();
  out.note_after_reopen = await page.locator('#new-integration-note').innerText();
  step('a name taken is refused when prepared');

  // ---- a delete --------------------------------------------------------------
  await manage.click();
  out.delete_area = await view();
  await page.getByRole('button', { name: 'Review deleting it', exact: true }).click();
  await agree('delete_review', 'corp-git');
  await back();
  await page.getByText('There are no integrations.').waitFor();
  step('an integration is deleted');

  // ---- backends --------------------------------------------------------------
  await part('Backends', 'Backends');
  out.backends_screen = await view();
  const state = 'State of ' + input.backend;
  const closed = page.getByRole('group', { name: state, exact: true }).getByRole('radio', { name: /^Closed/ });
  out.default_close_disabled = await closed.isDisabled();
  out.default_close_why = await page.locator('label:has(#backend-state-0-closed)').innerText();
  step('the default backend cannot be closed, and the state says why');
  await setState(page, state, 'Open', 'Stopped');
  await agree('stop_review', input.backend);
  await back();
  await stateShown(page, state, 'Stopped');
  // A stop that failed in part is made again.
  await page.getByRole('button', { name: 'Stop again: ' + input.backend, exact: true }).click();
  await agree('stop_again_review', input.backend);
  await back();
  step('a backend is stopped by a review');
  await setState(page, state, 'Stopped', 'Open');
  await agree('open_review', input.backend);
  await back();
  await stateShown(page, state, 'Open');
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
