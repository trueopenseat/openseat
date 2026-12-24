// Drives a headless Chromium through the administration of the dashboard
// (dashboard piece D4a): an administrator whose sign-in is older than 15
// minutes is sent to the Hub's page that asks again and comes back to the same
// screen; users are created, changed, disabled and enabled by strong reviews;
// groups are created, given a member and deleted by strong reviews; the
// one-time password is shown once on the Hub's page; a person who is not an
// administrator is shown nothing of it. See e2e_dashboard_browser.rs, which
// decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub        the Hub's origin
//   dashboard  the dashboard's origin
//   cookie     the session cookie of the administrator, whose sign-in is old
//   other      the session cookie of a person who is not an administrator
//   password   the administrator's password
'use strict';

const { run, watchConsole, enter } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

async function open(browser, cookie, out) {
  const context = await browser.newContext({ viewport: { width: 1000, height: 800 } });
  context.setDefaultTimeout(30000);
  const eq = cookie.indexOf('=');
  await context.addCookies([
    { name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub },
  ]);
  const page = await context.newPage();
  watchConsole(page, out);
  page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
  return { context, page };
}

run([], async (browser, out, step) => {
  out.posts = [];
  const { context, page } = await open(browser, input.cookie, out);
  page.on('request', (r) => {
    if (r.method() !== 'GET' && r.url().startsWith(input.hub + '/api/')) {
      out.posts.push(r.method() + ' ' + r.url().slice(input.hub.length));
    }
  });
  const view = () => page.evaluate(() => document.getElementById('view').innerText);
  const loaded = () =>
    page.waitForFunction(() => document.querySelector('#view [aria-busy]') === null);
  // A strong review on the Hub's own page: the password and the name typed.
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

  // ---- the fresh sign-in ---------------------------------------------------
  await enter(page, input.dashboard + '/');
  // The frame is drawn once the person is known: wait for its first link.
  await page.locator('#top a[href^="#/admin/"]').first().waitFor();
  out.admin_links = await page.locator('#top a[href^="#/admin/"]').count();
  await page.getByRole('link', { name: 'Users', exact: true }).first().click();
  await page.getByRole('heading', { name: 'Administration', level: 1 }).waitFor();
  await page.getByRole('button', { name: 'Sign in again', exact: true }).waitFor();
  out.stale_screen = await view();
  step('an old sign-in is asked to sign in again');
  await page.getByRole('button', { name: 'Sign in again', exact: true }).click();
  await page.waitForURL(/\/auth\/dashboard\/fresh/);
  out.fresh_page = await page.evaluate(() => document.body.innerText);
  await page.locator('input[name=password]').fill(input.password);
  await page.getByRole('button', { name: 'Sign in again', exact: true }).click();
  await page.waitForURL(input.dashboard + '/**');
  await page.getByRole('cell', { name: 'admin', exact: true }).first().waitFor();
  out.after_fresh_url = page.url();
  out.users_after_fresh = await view();
  step('the fresh sign-in comes back to the users');

  // ---- users ---------------------------------------------------------------
  await page.getByText('Create a user', { exact: true }).click();
  await page.locator('#new-user-name').fill('dora');
  await page.locator('#new-user-email').fill('dora@example.test');
  // The role `viewer` is chosen from the start.
  await page.locator('#new-user-role-viewer:checked').waitFor();
  await page.getByRole('button', { name: 'Review the new user' }).click();
  await agree('create_review', 'dora');
  await page.getByRole('heading', { name: 'Review a change' }).waitFor().catch(() => {});
  await page.locator('code').waitFor();
  out.one_time_password = await page.locator('code').innerText();
  out.created_page = await page.evaluate(() => document.body.innerText);
  await page.getByRole('link', { name: 'Back to the dashboard' }).click();
  await page.getByText('The change was made.').waitFor();
  await page.getByRole('cell', { name: 'dora', exact: true }).waitFor();
  step('a user is created and its one-time password shown once');
  await page.getByRole('button', { name: 'Change the role of dora' }).click();
  await page.locator('#role-publisher').check();
  await page.getByRole('button', { name: 'Review the role' }).click();
  await agree('role_review', 'dora');
  await back();
  await page.getByRole('row', { name: /dora.*publisher/ }).waitFor();
  step('a role is changed');
  await page.getByRole('button', { name: 'Disable dora' }).click();
  await agree('disable_review', 'dora');
  await back();
  await page.getByRole('row', { name: /dora.*Disabled/ }).waitFor();
  await page.getByRole('button', { name: 'Enable dora' }).click();
  await agree('enable_review', 'dora');
  await back();
  await page.getByRole('row', { name: /dora.*Enabled/ }).waitFor();
  step('a user is disabled and enabled');
  out.own_row = await page.getByRole('row', { name: /^admin/ }).innerText();
  // DB-37: no button in the person's own row, other rows keep theirs.
  out.own_row_buttons = await page.getByRole('row', { name: /^admin/ }).getByRole('button').count();
  out.other_row_buttons = await page.getByRole('row', { name: /^dora/ }).getByRole('button').count();

  // ---- groups --------------------------------------------------------------
  await page.getByRole('link', { name: 'Groups', exact: true }).click();
  await page.getByRole('heading', { name: 'Groups', level: 2 }).waitFor();
  await loaded();
  await page.getByText('Create a group', { exact: true }).click();
  await page.locator('#new-group-name').fill('crew');
  await page.locator('#new-group-members').fill('dora');
  await page.getByRole('button', { name: 'Review the change' }).click();
  await agree('group_review', 'crew');
  await back();
  await page.getByRole('cell', { name: 'crew', exact: true }).waitFor();
  step('a group is created');
  await page.getByRole('button', { name: 'Remove dora from crew' }).click();
  await agree('remove_review', 'crew');
  await back();
  await page.getByText('No members').waitFor();
  step('a member is taken off');
  await page.getByRole('button', { name: 'Delete crew' }).click();
  await agree('delete_review', 'crew');
  await back();
  await page.getByText('There are no groups.').waitFor();
  step('a group is deleted');
  // A refusal when prepared stays on the screen.
  await page.getByText('Create a group', { exact: true }).click();
  await page.locator('#new-group-name').fill('ghosts');
  await page.locator('#new-group-members').fill('nobody-here');
  await page.getByRole('button', { name: 'Review the change' }).click();
  await page.getByText(/nobody-here/).waitFor();
  out.refused_here = page.url().startsWith(input.dashboard);
  step('a group the route would refuse is refused when prepared');
  await page.setViewportSize({ width: 320, height: 700 });
  out.overflow_at_320 = await page.evaluate(() => document.documentElement.scrollWidth - 320);
  out.final_storage = await page.evaluate(() => JSON.stringify(Object.assign({}, window.sessionStorage)));
  await context.close();

  // ---- a person who is not an administrator --------------------------------
  const other = await open(browser, input.other, out);
  await enter(other.page, input.dashboard + '/');
  await other.page.getByRole('heading', { name: 'Spaces', level: 1 }).waitFor();
  out.other_links = await other.page.locator('#top a[href^="#/admin/"]').count();
  await other.page.goto(input.dashboard + '/#/admin/users');
  await other.page.getByRole('heading', { name: 'Not found', level: 1 }).waitFor();
  step('a person who is not an administrator is shown no administration');
  await other.context.close();
});
