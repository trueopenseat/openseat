// Drives a browser through the server roles of accounts and groups (design
// roles.md §9): an administrator gives an account a custom role and a group a
// seeded one, takes the group's away again, and is told why the group may not
// have `admin`; an account manager sees the users and no other part, is told
// why `admin` is beyond them, and creates a viewer. See
// e2e_dashboard_roles/people.rs, which decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub        the Hub's origin
//   dashboard  the dashboard's origin
//   cookies    the session cookies of `admin` and `mgr`, both signed in now
//   password   the password of both
'use strict';

const { run, watchConsole, signedInVisit } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

run([], async (browser, out, step) => {
  // One person's browser, and what a person does there.
  const visit = async (name) => {
    const cookie = input.cookies[name];
    const context = await browser.newContext({ viewport: { width: 1000, height: 800 } });
    context.setDefaultTimeout(30000);
    const eq = cookie.indexOf('=');
    await context.addCookies([
      { name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub },
    ]);
    const page = await context.newPage();
    watchConsole(page, out);
    page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
    await signedInVisit(page, input.dashboard + '/');
    await page.locator('#top a[href="#/tokens"]').waitFor();
    const loaded = () =>
      page.waitForFunction(() => document.querySelector('#view [aria-busy]') === null);
    return {
      context,
      page,
      links: () =>
        page.locator('#top a[href^="#/admin/"]').evaluateAll((all) => all.map((a) => a.textContent)),
      open: async (part) => {
        await page.getByRole('link', { name: part, exact: true }).click();
        await page.getByRole('heading', { name: part, level: 2 }).waitFor();
        await loaded();
      },
      row: (first) => page.locator('#view tbody tr').filter({
        has: page.locator('td:first-child bdi', { hasText: new RegExp('^' + first + '$') }),
      }),
      // The picker that is open: each role with whether it can be chosen and
      // whether it is marked.
      choices: () =>
        page.locator('input[type=radio][name=role]').evaluateAll((all) =>
          all.map((r) => ({ role: r.id.slice('role-'.length), disabled: r.disabled, checked: r.checked }))),
      pick: async (button, role) => {
        await page.getByRole('button', { name: button, exact: true }).click();
        await page.locator('[id="role-' + role + '"]').check();
        await page.getByRole('button', { name: 'Review the role', exact: true }).click();
      },
      // The strong review on the Hub's own page: the password and the name.
      agree: async (key, typed) => {
        await page.waitForURL(/\/auth\/review\//);
        out[key] = await page.evaluate(() => document.body.innerText);
        await page.locator('input[name=password]').fill(input.password);
        await page.locator('input[name=confirm]').fill(typed);
        await page.getByRole('button', { name: 'Make these changes' }).click();
      },
      back: async () => {
        await page.waitForURL(input.dashboard + '/**');
        await page.getByText('The change was made.').waitFor();
        await loaded();
      },
    };
  };

  // ---- the administrator ---------------------------------------------------
  const admin = await visit('admin');
  await admin.open('Users');
  await admin.page.getByRole('button', { name: 'Change the role of vwr', exact: true }).click();
  await admin.page.locator('#role-viewer').waitFor();
  out.admin_choices = await admin.choices();
  // The present role is no change: nothing is asked of the Hub.
  await admin.page.getByRole('button', { name: 'Review the role', exact: true }).click();
  await admin.page.getByText('Choose a different role.').waitFor();
  await admin.page.locator('#role-account-manager').check();
  await admin.page.getByRole('button', { name: 'Review the role', exact: true }).click();
  await admin.agree('user_review', 'vwr');
  await admin.back();
  out.user_row = await admin.row('vwr').innerText();
  step('an account gets a custom role');

  await admin.open('Groups');
  out.group_before = await admin.row('team').innerText();
  await admin.page.getByRole('button', { name: 'Change the server role of team', exact: true }).click();
  await admin.page.locator('#role-viewer').waitFor();
  out.group_choices = await admin.choices();
  await admin.page.getByRole('button', { name: 'Close', exact: true }).click();
  await admin.pick('Change the server role of team', 'admin');
  // The Hub's refusal, in the panel.
  await admin.page.locator('[id="role.note"] .problem').waitFor();
  out.refusal = await admin.page.locator('[id="role.note"]').innerText();
  out.refused_here = admin.page.url().startsWith(input.dashboard);
  await admin.page.locator('#role-publisher').check();
  await admin.page.getByRole('button', { name: 'Review the role', exact: true }).click();
  await admin.agree('group_review', 'team');
  await admin.back();
  out.group_with = await admin.row('team').innerText();
  await admin.open('Users');
  out.member_row = await admin.row('vwr').innerText();
  step('a group gets a server role, and its member has it through the group');

  await admin.open('Groups');
  await admin.pick('Change the server role of team', 'No server role');
  await admin.agree('group_loss_review', 'team');
  await admin.back();
  out.group_after = await admin.row('team').innerText();
  await admin.open('Users');
  out.member_after = await admin.row('vwr').innerText();
  step('the role is taken away');
  await admin.context.close();

  // ---- the account manager -------------------------------------------------
  const mgr = await visit('mgr');
  out.mgr_links = await mgr.links();
  await mgr.open('Users');
  await mgr.page.getByRole('button', { name: 'Change the role of vwr', exact: true }).click();
  await mgr.page.locator('#role-viewer').waitFor();
  out.mgr_choices = await mgr.choices();
  out.mgr_described = await mgr.page.locator('#role-admin').getAttribute('aria-describedby');
  out.mgr_why = await mgr.page.locator('[id="role-admin.why"]').innerText();
  await mgr.page.getByRole('button', { name: 'Close', exact: true }).click();
  await mgr.page.getByText('Create a user', { exact: true }).click();
  await mgr.page.locator('#new-user-name').fill('newcomer');
  out.new_user_role = await mgr.page
    .locator('input[type=radio][name=new-user-role]:checked')
    .getAttribute('id');
  await mgr.page.getByRole('button', { name: 'Review the new user', exact: true }).click();
  await mgr.agree('create_review', 'newcomer');
  await mgr.page.locator('code').waitFor();
  await mgr.page.getByRole('link', { name: 'Back to the dashboard' }).click();
  await mgr.back();
  out.new_row = await mgr.row('newcomer').innerText();
  step('an account manager creates a viewer');
  await mgr.context.close();
});
