// Drives a headless Chromium through the Access part of a space as a person
// who manages its access by a custom role, as one who only reads it, and as
// its owner: which roles the picker offers, what it says of the others, and a
// role given and changed by reviews on the Hub's own page.
// See e2e_dashboard_roles/access.rs, which decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub, dashboard  the origins
//   cookies         the session cookies, "name=value", by the person: manager
//                   (reads and manages the access), reader (only reads it) and
//                   owner
//   password        the password of each of them
//   space           the name of the space
//   user            the name of a user who has no rule in it yet
//   role            the name of the role that user is given
'use strict';

const { run, watchConsole, enter } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

run([], async (browser, out, step) => {
  const open = async (person) => {
    const context = await browser.newContext({ viewport: { width: 1000, height: 800 } });
    context.setDefaultTimeout(30000);
    const cookie = input.cookies[person];
    const eq = cookie.indexOf('=');
    await context.addCookies([{ name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub }]);
    const page = await context.newPage();
    watchConsole(page, out);
    page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
    await enter(page, input.dashboard + '/');
    await page.waitForFunction(() => location.hash.startsWith('#/'));
    await page.goto(input.dashboard + '/#/spaces/' + input.space + '/access');
    await idle(page);
    return { context, page };
  };
  // The part is drawn when its heading is there and nothing in it is loading.
  const idle = async (page) => {
    await page.getByRole('heading', { name: 'Access', level: 2 }).waitFor();
    await page.waitForFunction(() => document.querySelector('#tab [aria-busy]') === null);
  };
  const text = (page) => page.evaluate(() => document.getElementById('tab').innerText);
  const buttons = (page) => page.evaluate(() =>
    Array.from(document.querySelectorAll('#tab button')).map((b) => b.textContent));
  // Who can open the space: each state, and whether it can be chosen.
  const opening = (page) => page.evaluate(() =>
    Object.fromEntries(Array.from(document.querySelectorAll('input[name="access-open"]')).map((r) => [r.id.replace('access-open-', ''), { disabled: r.disabled, checked: r.checked, label: r.closest('label').innerText }])));
  // The radio buttons whose id begins with `id`, each by the name of its role:
  // whether it can be chosen, the text beside it, and the reason that belongs
  // to it (`aria-describedby`).
  const picker = (page, id) => page.evaluate((start) =>
    Object.fromEntries(Array.from(document.querySelectorAll('#tab input[type=radio]'))
      .filter((el) => el.id.startsWith(start + '-'))
      .map((el) => {
        const why = el.getAttribute('aria-describedby');
        return [el.id.slice(start.length + 1), {
          disabled: el.disabled,
          checked: el.checked,
          label: el.closest('label').textContent,
          why: why === null ? null : document.getElementById(why).textContent,
        }];
      })), id);
  // The rules as the table shows them: the name, the role, the buttons.
  const rules = (page) => page.evaluate(() =>
    Object.fromEntries(Array.from(document.querySelectorAll('#tab tbody tr')).map((tr) => [tr.cells[0].textContent, {
      cells: tr.cells.length,
      role: tr.cells[2].textContent,
      last: tr.cells[tr.cells.length - 1].textContent,
      buttons: Array.from(tr.querySelectorAll('button')).map((b) => b.textContent),
    }])));
  const agree = async (page, key) => {
    await page.waitForURL(/\/auth\/review\//);
    out[key] = await page.evaluate(() => document.body.innerText);
    await page.locator('input[name=password]').fill(input.password);
    await page.locator('input[name=confirm]').fill(input.space);
    await page.getByRole('button', { name: 'Make these changes' }).click();
    await page.waitForURL(input.dashboard + '/**');
    await page.locator('#note').getByText('The change was made.').waitFor();
    await idle(page);
  };

  // ---- a person who manages the access by a custom role --------------------
  const manager = await open('manager');
  out.manager_rules = await rules(manager.page);
  out.manager_opening = await opening(manager.page);
  out.manager_text = await text(manager.page);
  await manager.page.getByText('Give a user or a group a role', { exact: true }).click();
  out.manager_picker = await picker(manager.page, 'access-role');
  out.manager_images = await manager.page.locator('#tab fieldset img, #tab fieldset b').count();
  out.manager_pwned = await manager.page.evaluate(() => window.__pwned !== undefined);
  step('the picker lists the roles and disables those beyond the person');
  await manager.page.locator('#access-who').fill(input.user);
  await manager.page.getByRole('button', { name: 'Review the rule', exact: true }).click();
  await manager.page.getByText('Choose a role.', { exact: true }).waitFor();
  out.no_role_stays_here = manager.page.url().startsWith(input.dashboard);
  await manager.page.locator('#access-role-' + input.role).check();
  await manager.page.getByRole('button', { name: 'Review the rule', exact: true }).click();
  await agree(manager.page, 'give_review');
  await manager.page.getByRole('cell', { name: input.user, exact: true }).waitFor();
  out.manager_rules_after = await rules(manager.page);
  step('a role within the person\'s own is given by a strong review');
  await manager.context.close();

  // ---- a person who only reads the access ----------------------------------
  const reader = await open('reader');
  out.reader_rules = await rules(reader.page);
  out.reader_buttons = await buttons(reader.page);
  out.reader_text = await text(reader.page);
  step('a person who only reads the access sees the rules and no button');
  await reader.context.close();

  // ---- the owner -----------------------------------------------------------
  const owner = await open('owner');
  out.owner_opening = await opening(owner.page);
  await owner.page.getByText('Give a user or a group a role', { exact: true }).click();
  out.owner_picker = await picker(owner.page, 'access-role');
  const change = owner.page.getByRole('button', { name: 'Change the role of ' + input.user, exact: true });
  const row = owner.page.getByRole('row').filter({ has: change });
  const expanded = () => change.getAttribute('aria-expanded');
  out.owner_expanded = [await expanded()];
  await change.click();
  out.owner_expanded.push(await expanded());
  out.owner_marked = await row.locator('input[type=radio]:checked').evaluateAll((all) => all.map((el) => el.id.replace(/^access-rule-\d+-/, '')));
  await change.click();
  out.owner_expanded.push(await expanded());
  out.owner_closed = await row.locator('input[type=radio]').count();
  await change.click();
  await row.locator('input[type=radio][id$="-owner"]').check();
  await owner.page.getByRole('button', { name: 'Review the role of ' + input.user, exact: true }).click();
  await agree(owner.page, 'change_review');
  out.owner_rules_after = await rules(owner.page);
  step('the owner may choose every role, `owner` too');

  // ---- the roles cannot be read --------------------------------------------
  await owner.page.route('**/api/v1/roles?*', (r) => r.abort());
  await owner.page.goto(input.dashboard + '/#/spaces/' + input.space);
  await owner.page.getByRole('heading', { name: 'Access', level: 2 }).waitFor({ state: 'detached' });
  await owner.page.goto(input.dashboard + '/#/spaces/' + input.space + '/access');
  await idle(owner.page);
  out.unread_rules = await rules(owner.page);
  out.unread_text = await text(owner.page);
  out.unread_radios = await owner.page.locator('#tab input[type=radio]:not([name="access-open"])').count();
  step('without the list of roles the rules are shown and the form says why it is missing');
  await owner.context.close();
});
