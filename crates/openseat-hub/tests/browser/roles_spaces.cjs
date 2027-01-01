// Drives a headless Chromium through one space as people whose roles give
// them different permissions in it (design `roles.md` §9): what each is shown
// of its screens and its buttons. See e2e_dashboard_roles/spaces.rs, which
// decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub, dashboard  the origins
//   cookies         the session cookies, "name=value": `reader` (reads the
//                   log and the deployments), `secrets` (changes the secrets),
//                   `deployer` (deploys), `owner` (owns the space),
//                   `bounded` (owns the space `own` and may not deploy it),
//                   `old_admin` and `admin` (an administrator with an old and
//                   with a fresh sign-in)
//   own             the name of the space of `bounded`
//   space           the name of a service with two versions, the second serving
'use strict';

const { run, watchConsole, enter, partsOfSpace, screensOfSpace } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

run([], async (browser, out, step) => {
  const open = async (who, errors) => {
    const context = await browser.newContext({ viewport: { width: 1000, height: 800 } });
    context.setDefaultTimeout(30000);
    const cookie = input.cookies[who];
    const eq = cookie.indexOf('=');
    await context.addCookies([{ name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub }]);
    const page = await context.newPage();
    watchConsole(page, errors);
    page.on('pageerror', (e) => errors.console_errors.push('pageerror: ' + String(e)));
    await enter(page, input.dashboard + '/');
    await page.waitForFunction(() => location.hash.startsWith('#/'));
    return { context, page };
  };
  // Opens a screen of the space by its address. It is there when its own link
  // is the current one and nothing in it is loading.
  const go = async (page, key, label, space) => {
    await page.goto(input.dashboard + '/#/spaces/' + space + '/' + key);
    await page.waitForFunction(
      (want) => Array.from(document.querySelectorAll('nav.more a[aria-current="page"]')).some((a) => a.textContent === want),
      label,
    );
    await page.waitForFunction(() => document.querySelector('#tab [aria-busy]') === null);
    return page.evaluate(() => ({
      text: document.getElementById('tab').innerText,
      buttons: Array.from(document.querySelectorAll('#tab button')).filter((b) => !b.hidden).map((b) => b.textContent),
      links: Array.from(document.querySelectorAll('#tab a')).map((a) => a.textContent),
      forms: Array.from(document.querySelectorAll('#tab summary')).map((s) => s.textContent),
    }));
  };
  // What one person is shown: the parts, the screens, and each screen named. A
  // screen without a link is left out: the test sees that it is missing.
  const look = async (who, screens, space = input.space) => {
    const { context, page } = await open(who, out);
    const seen = {};
    seen.status = await go(page, 'status', 'Status', space);
    seen.parts = await partsOfSpace(page);
    seen.screens = await screensOfSpace(page);
    for (const [key, label] of screens.filter((s) => seen.screens.includes(s[1]))) {
      seen[key] = await go(page, key, label, space);
    }
    out[who] = seen;
    step(who);
    return { context, page };
  };

  // No screen that answers "not set" (Source, Notifications) is opened: the
  // browser would complain of a refusal that is none.
  const reader = await look('reader', [['versions', 'Versions'], ['deployments', 'Deployments']]);
  await reader.context.close();

  const secrets = await look('secrets', [['settings', 'Settings'], ['secrets', 'Secrets'], ['mail', 'Mail']]);
  await secrets.context.close();

  const deployer = await look('deployer', [
    ['deployments', 'Deployments'], ['settings', 'Settings'], ['secrets', 'Secrets'], ['versions', 'Versions'],
  ]);
  const rollback = deployer.page.getByRole('button', { name: 'Roll back to version 1', exact: true });
  if (await rollback.count()) {
    await rollback.click();
    await deployer.page.waitForURL(/\/auth\/review\//);
    out.rollback_review = await deployer.page.evaluate(() => document.body.innerText);
    step('the deployer reads the review of a rollback');
  }
  await deployer.context.close();

  const all = [
    ['versions', 'Versions'], ['settings', 'Settings'], ['secrets', 'Secrets'], ['access', 'Access'],
    ['addresses', 'Addresses'], ['integrations', 'Integrations'], ['mail', 'Mail'],
  ];
  const owner = await look('owner', all);
  // Jobs: a run has no viewer. One of the owner's that is not connected, one
  // connected for viewers, and one of a galaxy.
  const jobs = {};
  for (const name of ['nightly', 'hourly', 'shared-job']) {
    jobs[name] = await go(owner.page, 'integrations', 'Integrations', name);
  }
  out.jobs = jobs;
  await go(owner.page, 'integrations', 'Integrations', 'nightly');
  await owner.page.getByRole('button', { name: 'Connect GitHub', exact: true }).click();
  await owner.page.waitForURL(/\/auth\/review\//);
  out.job_review = await owner.page.evaluate(() => document.body.innerText);
  step('the integrations of jobs');
  await owner.context.close();
  const bounded = await look('bounded', [['integrations', 'Integrations']], input.own);
  await bounded.context.close();

  // The Hub refuses the space to an administrator whose sign-in is old: that
  // one complaint of the browser is kept apart from the others.
  out.old_admin = { console_errors: [] };
  const old = await open('old_admin', out.old_admin);
  await old.page.goto(input.dashboard + '/#/spaces/' + input.space);
  await old.page.locator('#view .problem').waitFor();
  out.old_admin.text = await old.page.evaluate(() => document.getElementById('view').innerText);
  out.old_admin.parts = await partsOfSpace(old.page);
  out.old_admin.buttons = await old.page.evaluate(() =>
    Array.from(document.querySelectorAll('#view button')).map((b) => b.textContent));
  await old.context.close();
  step('old_admin');

  const admin = await look('admin', all);
  await admin.context.close();
});
