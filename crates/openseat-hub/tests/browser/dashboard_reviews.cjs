// Drives a headless Chromium through the parts of a space's page that change
// by a review (stage 6): its settings, its secrets, its access, its
// integrations and rolling back to an earlier version. Each change is
// prepared by the dashboard, read and agreed to on the Hub's own page, and
// the browser comes back to the same part. A viewer sees none of the buttons.
// See e2e_dashboard_browser.rs, which decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub, dashboard  the origins
//   owner           the session cookie, "name=value", of the owner of `space`
//   viewer, collaborator  the cookies of a viewer and a collaborator of it
//   password        the owner's password
//   space           the name of a space that keeps three versions, the
//                   second serving, the third not to be activated
//   plain           the name of a space of the owner that was never deployed,
//                   on which the other changes are made
//   secret          the value that is typed for a secret, which no page shows
//   group, user     the names of a group and of a user to give a role
//   integration     the name of an integration
'use strict';

const { setState, stateShown, refuse, run, watchConsole, enter, openTab } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

run([], async (browser, out, step) => {
  // The space the owner is working on: reviews of it ask for its name.
  let current = input.space;
  const open = async (cookie) => {
    const context = await browser.newContext({ viewport: { width: 1000, height: 800 } });
    context.setDefaultTimeout(30000);
    const eq = cookie.indexOf('=');
    await context.addCookies([{ name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub }]);
    const page = await context.newPage();
    watchConsole(page, out);
    page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
    await enter(page, input.dashboard + '/');
    await page.waitForFunction(() => location.hash.startsWith('#/'));
    return { context, page };
  };
  // A part is drawn when its heading is there and nothing in it is loading.
  const idle = async (page) => {
    await page.waitForFunction(() => document.querySelector('#tab h2') !== null);
    await page.waitForFunction(() => document.querySelector('#tab [aria-busy]') === null);
  };
  const tabs = (page) => page.evaluate(() =>
    Array.from(document.querySelectorAll('nav.more a')).map((a) => a.textContent));
  const buttons = (page) => page.evaluate(() =>
    Array.from(document.querySelectorAll('#tab button')).filter((b) => !b.hidden).map((b) => b.textContent));

  // ---- a viewer and a collaborator -----------------------------------------
  const viewer = await open(input.viewer);
  await viewer.page.goto(input.dashboard + '/#/spaces/' + input.space);
  await viewer.page.getByRole('heading', { name: input.space, level: 1 }).waitFor();
  out.viewer_tabs = await tabs(viewer.page);
  await viewer.page.goto(input.dashboard + '/#/spaces/' + input.space + '/versions');
  await viewer.page.getByRole('heading', { name: 'Versions', level: 2 }).waitFor();
  await idle(viewer.page);
  out.viewer_version_buttons = await buttons(viewer.page);
  // The addresses of the parts a viewer is not shown lead to the status.
  await viewer.page.goto(input.dashboard + '/#/spaces/' + input.space + '/secrets');
  await viewer.page.waitForTimeout(1000);
  await idle(viewer.page);
  out.viewer_secrets_address = await viewer.page.evaluate(() => document.getElementById('tab').innerText);
  await viewer.context.close();
  step('a viewer sees none of the parts that change');
  const collaborator = await open(input.collaborator);
  await collaborator.page.goto(input.dashboard + '/#/spaces/' + input.space);
  await collaborator.page.getByRole('heading', { name: input.space, level: 1 }).waitFor();
  out.collaborator_tabs = await tabs(collaborator.page);
  await collaborator.page.goto(input.dashboard + '/#/spaces/' + input.space + '/access');
  await collaborator.page.waitForTimeout(1000);
  await idle(collaborator.page);
  out.collaborator_access_address = await collaborator.page.evaluate(() => document.getElementById('tab').innerText);
  await collaborator.context.close();
  step('a collaborator is not shown the access');

  // ---- the owner -----------------------------------------------------------
  const { context, page } = await open(input.owner);
  out.posts = [];
  page.on('request', (r) => {
    if (r.method() !== 'GET' && r.url().startsWith(input.hub + '/api/')) {
      out.posts.push({ line: r.method() + ' ' + r.url().slice(input.hub.length), body: r.postData() || '' });
    }
  });
  const tab = async (name) => {
    await openTab(page, name);
    await page.getByRole('heading', { name, level: 2 }).waitFor();
    await idle(page);
  };
  const text = () => page.evaluate(() => document.getElementById('tab').innerText);
  // The Hub's own page of a review: its words are read, then the one button,
  // with the password and the space's name typed for a strong one. The
  // browser comes back to the dashboard and the outcome is told.
  const agree = async (key, strong, outcome) => {
    await page.waitForURL(/\/auth\/review\//);
    out[key] = await page.evaluate(() => document.body.innerText);
    out[key + '_html'] = await page.evaluate(() => document.documentElement.outerHTML);
    if (strong) {
      await page.locator('input[name=password]').fill(input.password);
      await page.locator('input[name=confirm]').fill(current);
    }
    await page.getByRole('button', { name: 'Make these changes' }).click();
    await page.waitForURL(input.dashboard + '/**');
    await page.locator('#note').getByText(outcome).waitFor();
    out[key + '_outcome'] = await page.locator('#note').innerText();
    out[key + '_at'] = page.url();
    await idle(page);
  };
  // What a screen shows once the deployer has made a change it only begun.
  const until = async (name, show) => {
    for (let i = 0; i < 60; i++) {
      await page.goto(input.dashboard + '/#/spaces/' + current + '/' + name);
      await page.getByRole('heading', { level: 2 }).first().waitFor();
      await idle(page);
      if (await show()) {
        return;
      }
      await page.waitForTimeout(500);
    }
    throw new Error('the change never showed on the ' + name + ' screen');
  };
  const MADE = 'The change was made.';
  const BEGUN = 'The Hub took the change and is making it.';
  const ANY = /The change was made\.|The Hub took the change/;

  await page.goto(input.dashboard + '/#/spaces/' + input.space);
  await page.getByRole('heading', { name: input.space, level: 1 }).waitFor();
  out.owner_tabs = await tabs(page);

  // ---- rolling back --------------------------------------------------------
  await tab('Versions');
  out.versions_before = await text();
  out.version_buttons = await buttons(page);
  await page.getByRole('button', { name: 'Roll back to version 3', exact: true }).click();
  await page.getByText(/backend\.mismatch/).waitFor();
  out.rollback_refused_here = page.url().startsWith(input.dashboard);
  out.rollback_refused = await text();
  step('a rollback the route would refuse is refused when prepared');
  await page.getByRole('button', { name: 'Roll back to version 1', exact: true }).click();
  await agree('rollback_review', false, BEGUN);
  out.rollback_back_on_versions = /#\/spaces\/[^/]+\/versions$/.test(out.rollback_review_at);
  step('a rollback is agreed to on the Hub and comes back to the versions');

  // ---- settings ------------------------------------------------------------
  current = input.plain;
  await page.goto(input.dashboard + '/#/spaces/' + current);
  await page.getByRole('heading', { name: current, level: 1 }).waitFor();
  await tab('Settings');
  out.settings_before = await text();
  await page.getByLabel('New value of capacity.max_instances', { exact: true }).fill('lots');
  await page.getByRole('button', { name: 'Review the change to capacity.max_instances', exact: true }).click();
  await page.getByText('capacity.max_instances: Give a whole number.').waitFor();
  out.settings_malformed_here = page.url().includes('/settings');
  await page.getByLabel('New value of capacity.max_instances', { exact: true }).fill('3');
  await page.getByRole('button', { name: 'Review the change to capacity.max_instances', exact: true }).click();
  await agree('settings_review', false, ANY);
  const shown = (key) => page.evaluate((k) =>
    Array.from(document.querySelectorAll('#tab tr'))
      .filter((tr) => tr.cells.length > 1 && tr.cells[0].innerText.replace(/ \*$/, '') === k)
      .map((tr) => tr.cells[1].innerText)[0], key);
  await until('settings', async () => (await shown('capacity.max_instances')) === '3');
  out.settings_after = await shown('capacity.max_instances');
  step('a setting of the first strength is changed by a review');
  await page.getByRole('button', { name: 'Return to default: capacity.max_instances', exact: true }).click();
  await agree('settings_unset_review', false, ANY);
  await until('settings', async () => (await shown('capacity.max_instances')) === 'Default');
  step('a setting returns to its default by a review');
  await setState(page, 'Value of resources.network', 'Default', 'deny');
  await agree('settings_strong_review', true, ANY);
  await until('settings', async () => (await shown('resources.network')) === 'deny');
  await stateShown(page, 'Value of resources.network', 'deny');
  // A switch that is not set shows that it has its default, beside both states.
  await stateShown(page, 'Value of session.pass_authorization', 'Default');
  out.flag_states = await page.getByRole('group', { name: 'Value of session.pass_authorization', exact: true }).getByRole('radio').count();
  out.flag_return = await page.getByRole('button', { name: 'Return to default: session.pass_authorization', exact: true }).count();
  step('a setting that needs the password is agreed to with it');

  // ---- secrets -------------------------------------------------------------
  await until('secrets', async () => true);
  out.secrets_before = await text();
  await page.getByText('Set a secret', { exact: true }).click();
  out.secret_fields = await page.evaluate(() => ['secret-name', 'secret-value'].map((id) => {
    const el = document.getElementById(id);
    return { id, autocomplete: el.getAttribute('autocomplete'), onep: el.hasAttribute('data-1p-ignore'), lp: el.getAttribute('data-lpignore') };
  }));
  await page.locator('#secret-name').fill('API_KEY');
  await page.locator('#secret-value').fill(input.secret);
  await page.getByRole('button', { name: 'Review the change' }).click();
  await agree('secret_review', true, ANY);
  out.secret_leaks = await page.evaluate((secret) => ({
    page: document.documentElement.outerHTML.includes(secret),
    session: JSON.stringify(Object.assign({}, window.sessionStorage)).includes(secret),
    local: JSON.stringify(Object.assign({}, window.localStorage)).includes(secret),
    url: location.href.includes(secret),
  }), input.secret);
  await until('secrets', async () => (await text()).includes('API_KEY'));
  out.secrets_after = await text();
  step('a secret is set by a strong review and its value is shown nowhere');
  await page.getByRole('button', { name: 'Delete the secret API_KEY', exact: true }).click();
  await agree('secret_delete_review', false, ANY);
  await until('secrets', async () => !(await text()).includes('API_KEY'));
  step('a secret is deleted by a review');

  // ---- access --------------------------------------------------------------
  await until('access', async () => true);
  out.access_before = await text();
  const who = 'Who can open this space';
  // A review that is left: the page shows what the Hub has, not what was asked.
  await setState(page, who, 'Private', 'Public');
  await page.waitForURL(/\/auth\/review\//);
  await page.goBack();
  await idle(page);
  await stateShown(page, who, 'Private');
  // One the Hub refuses to prepare: the same, where the person is.
  await refuse(page, '**/api/v1/reviews');
  await setState(page, who, 'Private', 'Public');
  await page.getByText(/Somebody changed this space since/).waitFor();
  await stateShown(page, who, 'Private');
  await page.unroute('**/api/v1/reviews');
  await setState(page, who, 'Private', 'All users');
  await agree('access_visibility_review', true, MADE);
  await stateShown(page, who, 'All users');
  out.access_visibility_after = await text();
  step('who may open the space is changed by a strong review');
  await page.getByText('Give a user or a group a role', { exact: true }).click();
  await page.locator('#access-who').fill(input.user);
  await page.locator('#access-role-viewer').check();
  await page.getByRole('button', { name: 'Review the rule', exact: true }).click();
  await agree('access_rule_review', true, MADE);
  await page.getByRole('cell', { name: input.user, exact: true }).waitFor();
  await page.getByText('Give a user or a group a role', { exact: true }).click();
  await page.locator('#access-who').fill(input.group);
  await page.locator('#access-group').check();
  await page.locator('#access-role-collaborator').check();
  await page.getByRole('button', { name: 'Review the rule', exact: true }).click();
  await agree('access_group_review', true, MADE);
  await page.getByRole('cell', { name: input.group, exact: true }).waitFor();
  out.access_after = await text();
  step('a user and a group are given roles by strong reviews');
  const userRow = page.getByRole('row').filter({ has: page.getByRole('cell', { name: input.user, exact: true }) });
  await page.getByRole('button', { name: 'Change the role of ' + input.user, exact: true }).click();
  await userRow.locator('input[type=radio][id$="-collaborator"]').check();
  await page.getByRole('button', { name: 'Review the role of ' + input.user, exact: true }).click();
  await agree('access_role_review', true, MADE);
  await userRow.getByRole('cell', { name: 'collaborator', exact: true }).waitFor();
  await page.getByRole('button', { name: 'Take away the rule of ' + input.group, exact: true }).click();
  await agree('access_away_review', true, MADE);
  await page.getByRole('cell', { name: input.group, exact: true }).waitFor({ state: 'detached' });
  out.access_end = await text();
  step('a role is changed and a rule taken away by strong reviews');

  // ---- integrations --------------------------------------------------------
  await tab('Integrations');
  out.integrations_before = await text();
  // The one way that can work for a service and an integration of kind `user`
  // is the viewers': the row says it, and nothing is asked.
  const row = page.getByRole('row').filter({ has: page.getByText(input.integration, { exact: true }) });
  out.row_before = await row.innerText();
  await row.getByRole('button', { name: /^Connect / }).click();
  await agree('attach_review', true, MADE);
  await row.getByText('Connected', { exact: true }).waitFor();
  out.integrations_after = await text();
  step('an integration is attached by a strong review');
  await row.getByRole('button', { name: /^Disconnect / }).click();
  await agree('detach_review', true, MADE);
  await row.getByText('Not connected', { exact: true }).waitFor();
  step('an integration is detached by a strong review');

  await page.setViewportSize({ width: 320, height: 700 });
  out.overflow_at_320 = await page.evaluate(() => document.documentElement.scrollWidth - 320);
  out.final_storage = await page.evaluate(() => JSON.stringify(Object.assign({}, window.sessionStorage)));
  // A review of a secret that is not agreed to: the row the Hub keeps while it
  // waits is read by the test once the browser is done.
  await until('secrets', async () => true);
  await page.getByText('Set a secret', { exact: true }).click();
  await page.locator('#secret-name').fill('UNSENT_KEY');
  await page.locator('#secret-value').fill(input.secret);
  await page.getByRole('button', { name: 'Review the change', exact: true }).click();
  await page.waitForURL(/\/auth\/review\//);
  out.unsent_review_id = page.url().split('/auth/review/')[1].split(/[?#]/)[0];
  out.unsent_review_text = await page.evaluate(() => document.body.innerText);
  out.unsent_review_html = await page.evaluate(() => document.documentElement.outerHTML);
  step('a review of a secret waits on the Hub with the value sealed');
  await context.close();
});
