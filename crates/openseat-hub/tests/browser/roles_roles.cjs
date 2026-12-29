// Drives a headless Chromium through the Roles screens (roles AC7): the list
// with an old sign-in and after a fresh one, a locked and a seeded role, a role
// made, changed (with a rule and two tokens that name it), renamed and deleted
// by reviews, an edit that comes too late, a role that is not there, and a
// person who may not manage roles; with `galaxy`, the same of a galaxy role. See e2e_dashboard_roles/roles.rs, which
// decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub, dashboard  the origins
//   cookies         the session cookies by name: `admin`, whose sign-in is old,
//                   and `pub-plain`, a publisher
//   password        everyone's password
//   token           an API token of the administrator, for what happens behind
//                   the dashboard's back
//   space           a space of pub-owner
//   galaxy          if given, a galaxy of pub-plain: only the galaxy roles, by
//                   an administrator who signed in just now
'use strict';

const { run, watchConsole, enter } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

// A call of the API that the dashboard does not make.
async function api(method, path, body, revision) {
  const response = await fetch(input.hub + '/api/v1' + path, {
    method,
    headers: {
      Authorization: 'Bearer ' + input.token,
      ...(body === undefined ? {} : { 'Content-Type': 'application/json' }),
      ...(revision === undefined ? {} : { 'If-Match': String(revision) }),
    },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  });
  const text = await response.text();
  if (!response.ok) throw new Error(`${method} ${path}: ${response.status} ${text}`);
  return text === '' ? null : JSON.parse(text);
}

run([], async (browser, out, step) => {
  const open = async (cookie) => {
    const context = await browser.newContext({ viewport: { width: 1100, height: 900 } });
    context.setDefaultTimeout(30000);
    const eq = cookie.indexOf('=');
    await context.addCookies([{ name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub }]);
    const page = await context.newPage();
    watchConsole(page, out);
    page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
    return { context, page };
  };

  const { context, page } = await open(input.cookies.admin);
  const roles = input.dashboard + '/#/admin/roles';
  const view = () => page.evaluate(() => document.getElementById('view').innerText);
  const loaded = () => page.waitForFunction(() => document.querySelector('#view h2') !== null && document.querySelector('#view [aria-busy]') === null);
  const heading = (name) => page.getByRole('heading', { name, level: 2, exact: true }).waitFor();
  const part = (title) => page.locator('#view details').filter({ has: page.locator('summary', { hasText: new RegExp('^' + title + '$') }) });
  const openPart = async (title) => {
    await part(title).locator('summary').click();
    return part(title);
  };
  const review = (where) => where.getByRole('button', { name: 'Review the change' }).click();
  // The rows of the list: the name and the whole text of each.
  const rows = () => page.evaluate(() => Array.from(document.querySelectorAll('#view tbody tr')).map((r) => Array.from(r.cells).map((c) => c.innerText)));
  const headers = () => page.evaluate(() => Array.from(document.querySelectorAll('#view th')).map((c) => c.innerText));
  // A strong review on the Hub's own page: the password and the name typed.
  const agree = async (key, name) => {
    await page.waitForURL(/\/auth\/review\//);
    out[key] = await page.evaluate(() => document.body.innerText);
    await page.locator('input[name=password]').fill(input.password);
    await page.locator('input[name=confirm]').fill(name);
    await page.getByRole('button', { name: 'Make these changes' }).click();
    await page.waitForURL(input.dashboard + '/**');
    await page.getByText('The change was made.').waitFor();
    await loaded();
    out[key + '_back'] = new URL(page.url()).hash;
  };
  // A refusal of the preparation, under the button that asked.
  const refused = async (where) => {
    await where.locator('.problem').waitFor();
    return where.locator('.problem').innerText();
  };
  const go = async (hash, name) => {
    await page.goto(input.dashboard + '/' + hash);
    await heading(name);
    await loaded();
  };

  // A person who may not manage roles sees no link, and nothing is asked.
  const others = async (hash) => {
    const other = await open(input.cookies['pub-plain']);
    out.other_requests = [];
    other.page.on('request', (r) => {
      if (/\/api\/v1\/(roles|permissions)/.test(r.url())) out.other_requests.push(r.url());
    });
    await enter(other.page, input.dashboard + '/' + hash);
    await other.page.getByRole('heading', { name: 'Not found', level: 1 }).waitFor();
    out.other_links = await other.page.locator('#top a[href="#/admin/roles"]').count();
    await other.context.close();
  };

  // ---- the galaxy roles ----------------------------------------------------
  if (input.galaxy) {
    await enter(page, roles);
    await heading('Roles');
    await loaded();
    out.titles = await page.locator('#view h3').allInnerTexts();
    out.rows = await rows();
    let form = await openPart('Create a galaxy role');
    out.open_box = await page.locator('[id="role-galaxy.open"]').evaluate((e) => [e.checked, e.disabled, document.getElementById(e.getAttribute('aria-describedby')).innerText]);
    out.boxes = await form.locator('input[type=checkbox]').evaluateAll((all) => all.map((e) => e.value));
    out.gives = await page.locator('input[name=role-gives]').evaluateAll((all) => all.map((e) => [e.id, e.checked]));
    await page.locator('#galaxy-role-name').fill('Keeper');
    await review(form);
    out.bad_name = await refused(form);
    await page.locator('#galaxy-role-name').fill('keeper');
    await page.locator('#galaxy-role-description').fill('Keeps the volumes.');
    await page.locator('[id="role-galaxy.events.read"]').check();
    await page.locator('#role-gives-helper').check();
    await review(form);
    await agree('create_review', 'keeper');
    out.made = await api('GET', '/roles/galaxy/keeper');
    out.made_rows = await rows();
    step('a galaxy role is made');

    // A space role that a galaxy role gives stays.
    await go('#/admin/roles/space/helper', 'helper');
    out.given_view = await view();
    out.given_parts = await page.locator('#view summary').allInnerTexts();

    // A member holds it now. It gains one permission and gives no role in the
    // spaces any more.
    await api('PUT', `/galaxies/${input.galaxy}/members/user/pub-owner`, { role: 'keeper' }, 0);
    await go('#/admin/roles/galaxy/keeper', 'keeper');
    out.held_view = await view();
    form = await openPart('Edit');
    await page.locator('[id="role-galaxy.volumes.manage"]').check();
    out.edit_gives = await page.locator('input[name=role-gives]:checked').evaluateAll((all) => all.map((e) => e.id));
    await page.locator('#role-gives-').check();
    await review(form);
    await agree('edit_review', 'keeper');
    out.edited = await api('GET', '/roles/galaxy/keeper');
    out.edited_view = await view();
    step('a galaxy role is changed');

    // A copy starts with what the role has.
    form = await openPart('Copy');
    out.copy_name = await page.locator('#copy-galaxy-role-name').inputValue();
    await page.locator('#copy-galaxy-role-name').fill('keeper-two');
    await page.locator('[id="copy-role-galaxy.events.read"]').uncheck();
    await page.locator('#copy-role-gives-viewer').check();
    out.same_ids = await page.evaluate(() => {
      const ids = Array.from(document.querySelectorAll('[id]')).map((e) => e.id);
      return ids.filter((id, i) => ids.indexOf(id) !== i);
    });
    await review(form);
    await agree('copy_review', 'keeper-two');
    out.copied = await api('GET', '/roles/galaxy/keeper-two');
    // A copy of a server role takes its reach along.
    await go('#/admin/roles/server/publisher', 'publisher');
    form = await openPart('Copy');
    await page.locator('#copy-server-role-name').fill('publisher-two');
    await review(form);
    await agree('copy_server_review', 'publisher-two');
    out.server_copied = await api('GET', '/roles/server/publisher-two');
    out.publisher = await api('GET', '/roles/server/publisher');
    step('roles are copied');

    // The end, with another role for its member.
    await go('#/admin/roles/galaxy/keeper', 'keeper');
    form = await openPart('Delete');
    out.delete_part = await form.innerText();
    out.moves = await page.locator('input[name=role-move]').evaluateAll((all) => all.map((e) => e.id));
    await review(form);
    out.in_use = await refused(form);
    await page.locator('#role-move-member').check();
    await review(form);
    await agree('delete_review', 'keeper');
    out.deleted_rows = await rows();
    out.members = await api('GET', `/galaxies/${input.galaxy}/members`);
    await go('#/admin/roles/galaxy/keeper-two', 'keeper-two');
    await openPart('Delete');
    out.free_moves = await page.locator('input[name=role-move]').count();
    await go('#/admin/roles/space/helper', 'helper');
    out.free_parts = await page.locator('#view summary').allInnerTexts();
    await go('#/admin/roles/galaxy/owner', 'owner');
    out.locked_parts = await page.locator('#view details').count();
    step('a galaxy role is deleted');

    await go('#/admin/roles', 'Roles');
    await page.setViewportSize({ width: 320, height: 700 });
    await openPart('Create a galaxy role');
    out.overflow_at_320 = await page.evaluate(() => document.documentElement.scrollWidth - 320);
    await context.close();
    await others('#/admin/roles/galaxy/keeper-two');
    step('the owner of a galaxy is shown no roles');
    return;
  }

  // ---- the sign-in ---------------------------------------------------------
  await enter(page, roles);
  await heading('Roles');
  await loaded();
  out.old_rows = await rows();
  out.old_headers = await headers();
  out.old_view = await view();
  step('an old sign-in sees the roles and not who holds them');
  await page.getByRole('button', { name: 'Sign in again', exact: true }).click();
  await page.waitForURL(/\/auth\/dashboard\/fresh/);
  await page.locator('input[name=password]').fill(input.password);
  await page.getByRole('button', { name: 'Sign in again', exact: true }).click();
  await page.waitForURL(input.dashboard + '/**');
  await page.getByRole('columnheader', { name: 'Held by' }).first().waitFor();
  out.fresh_hash = new URL(page.url()).hash;
  out.fresh_rows = await rows();
  out.fresh_buttons = await page.getByRole('button', { name: 'Sign in again', exact: true }).count();
  step('after a fresh sign-in the list says who holds each role');

  // ---- roles that cannot be changed, or not wholly -------------------------
  await page.locator('#view a[href="#/admin/roles/space/owner"]').click();
  await heading('owner');
  await loaded();
  out.locked_view = await view();
  out.locked_parts = await page.locator('#view details').count();
  await go('#/admin/roles/space/viewer', 'viewer');
  out.seeded_parts = await page.locator('#view summary').allInnerTexts();
  await openPart('Edit');
  out.seeded_name_fields = await page.locator('#space-role-name').count();
  out.seeded_edit = await part('Edit').innerText();
  step('a locked role has no form and a seeded one keeps its name');

  // ---- a new role ----------------------------------------------------------
  await go('#/admin/roles', 'Roles');
  let form = await openPart('Create a space role');
  out.open_box = await page.locator('[id="role-space.open"]').evaluate((e) => [e.checked, e.disabled, document.getElementById(e.getAttribute('aria-describedby')).innerText]);
  // A name the Hub refuses: its words stand in the form, and nothing is made.
  await page.locator('#space-role-name').fill('Deployer');
  await review(form);
  out.bad_name = await refused(form);
  await page.locator('#space-role-name').fill('deployer');
  await page.locator('#space-role-description').fill('Deploys.');
  await page.locator('[id="role-space.deployments.read"]').check();
  await page.locator('[id="role-space.deploy"]').check();
  await review(form);
  await agree('create_review', 'deployer');
  out.made = await api('GET', '/roles/space/deployer');
  out.made_rows = await rows();
  step('a space role is made');

  // A server role with a reach and an every-space role, which is then cleared.
  form = await openPart('Create a server role');
  out.reserved_box = await page.locator('[id="role-server.roles.manage"]').evaluate((e) => [e.checked, e.disabled, document.getElementById(e.getAttribute('aria-describedby')).innerText]);
  out.reaches = await page.locator('input[name=role-reach]').evaluateAll((all) => all.map((e) => e.id));
  out.every_spaces = await page.locator('input[name=role-every]').evaluateAll((all) => all.map((e) => e.id));
  await page.locator('#server-role-name').fill('account-manager');
  for (const name of ['server.spaces.create', 'server.users.read', 'server.users.manage']) {
    await page.locator(`[id="role-${name}"]`).check();
  }
  await page.locator('[id="role-reach-*"]').check();
  await page.locator('#role-every-viewer').check();
  await review(form);
  await agree('server_review', 'account-manager');
  out.server_made = await api('GET', '/roles/server/account-manager');
  await go('#/admin/roles/server/account-manager', 'account-manager');
  out.server_view = await view();
  form = await openPart('Edit');
  await page.locator('#role-every-').check();
  await review(form);
  await agree('clear_review', 'account-manager');
  out.server_cleared = await api('GET', '/roles/server/account-manager');
  step('a server role is made, and its every-space role cleared');

  // ---- an edit that reaches a rule and two tokens (CUJ-R4) -----------------
  const access = await api('GET', `/spaces/${input.space}/access`);
  await api('PUT', `/spaces/${input.space}/access`, {
    visibility: access.visibility,
    rules: [...access.rules, { principal_kind: 'user', principal: 'pub-plain', role: 'deployer' }],
  }, access.revision);
  for (const label of ['ci-one', '<b>ci-two</b>']) {
    await api('POST', '/tokens', { label, scopes: ['space-role:deployer'], user: 'pub-owner' });
  }
  await go('#/admin/roles/space/deployer', 'deployer');
  out.held_view = await view();
  form = await openPart('Edit');
  // Nothing differs: the Hub refuses it.
  await review(form);
  out.no_change = await refused(form);
  await page.locator('[id="role-space.secrets.edit"]').check();
  await review(form);
  await agree('edit_review', 'deployer');
  out.edited_view = await view();
  out.edited = await api('GET', '/roles/space/deployer');
  step('a role gains a permission');

  // ---- an edit that comes too late -----------------------------------------
  form = await openPart('Edit');
  out.behind = await api('PATCH', '/roles/space/deployer', { description: '<img src=x onerror="window.__pwned=1">' }, out.edited.revision);
  await page.locator('[id="role-space.logs.read"]').check();
  await review(form);
  out.too_late = await refused(form);
  out.after_too_late = await api('GET', '/roles/space/deployer');
  await page.reload();
  await heading('deployer');
  await loaded();
  out.markup_view = await view();
  out.markup_images = await page.locator('#view img, #view b').count();
  out.pwned = await page.evaluate(() => window.__pwned !== undefined);
  step('an edit of a role that changed meanwhile is refused');

  // ---- another name, and the end -------------------------------------------
  form = await openPart('Edit');
  await page.locator('#space-role-name').fill('releaser');
  await review(form);
  await agree('rename_review', 'deployer');
  out.renamed_rows = await rows();
  await page.getByRole('link', { name: 'releaser', exact: true }).click();
  await heading('releaser');
  await loaded();
  // A server role that names it: the Hub would refuse to delete it, with a role
  // in its place too, so the page has no such form and says what to do first.
  await api('POST', '/roles', { kind: 'server', name: 'auditor', permissions: ['server.users.read'], reach: 'releaser' });
  await page.reload();
  await heading('releaser');
  await loaded();
  out.named_view = await view();
  out.named_parts = await page.locator('#view summary').allInnerTexts();
  await api('DELETE', '/roles/server/auditor');
  await page.reload();
  await heading('releaser');
  await loaded();
  form = await openPart('Delete');
  out.moves = await page.locator('input[name=role-move]').evaluateAll((all) => all.map((e) => e.id));
  await review(form);
  out.in_use = await refused(form);
  await page.locator('#role-move-viewer').check();
  await review(form);
  await agree('delete_review', 'releaser');
  out.deleted_rows = await rows();
  out.access_after = (await api('GET', `/spaces/${input.space}/access`)).rules;
  // A role that nobody holds: no choice of another one.
  await go('#/admin/roles/server/account-manager', 'account-manager');
  await openPart('Delete');
  out.free_moves = await page.locator('input[name=role-move]').count();
  // Held by an account now, and `admin` takes its place: the Hub's page says
  // what its holders gain.
  const manager = await api('GET', '/roles/server/account-manager');
  await api('PATCH', '/roles/server/account-manager', { reach: 'owner' }, manager.revision);
  const holder = await api('GET', '/users/pub-owner');
  await api('PATCH', '/users/pub-owner', { role: 'account-manager' }, holder.revision);
  await page.reload();
  await heading('account-manager');
  await loaded();
  form = await openPart('Delete');
  await page.locator('#role-move-admin').check();
  await review(form);
  await agree('widen_review', 'account-manager');
  out.widened = (await api('GET', '/users/pub-owner')).role;
  step('a role is renamed and deleted');

  // ---- a role that is not there --------------------------------------------
  await page.goto(input.dashboard + '/#/admin/roles/space/nothere');
  await heading('nothere');
  await page.locator('#view .problem').waitFor();
  out.missing_view = await view();
  await page.getByRole('link', { name: 'All roles', exact: true }).click();
  await heading('Roles');
  await loaded();
  await page.setViewportSize({ width: 320, height: 700 });
  await openPart('Create a server role');
  out.overflow_at_320 = await page.evaluate(() => document.documentElement.scrollWidth - 320);
  await context.close();
  step('a role that is not there is refused with a way back');

  // ---- a person who may not manage roles -----------------------------------
  await others('#/admin/roles');
  step('a publisher is shown no roles');
});
