// Drives a headless Chromium through the stage 3 parts of a space's page
// (dashboard piece D3c2): its addresses (shown, an alias added and taken off
// by strong reviews), its Git source (shown, set by a strong review, followed
// no more and removed by reviews of the first strength) and its mail (shown,
// set by a review). See e2e_dashboard_browser.rs, which decides from what this
// prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub        the Hub's origin, e.g. "http://localhost:4567"
//   dashboard  the dashboard's origin, e.g. "http://dash.localhost:4567"
//   cookie     the Hub's session cookie of the signed-in person, "name=value"
//   password   the person's password
//   space      the name of the job space the person owns
'use strict';

const { setState, stateShown, run, watchConsole, enter, spaceLink, openTab } = require('./common.cjs');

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
  out.posts = [];
  page.on('request', (r) => {
    if (r.method() !== 'GET' && r.url().startsWith(input.hub + '/api/')) {
      out.posts.push(r.method() + ' ' + r.url().slice(input.hub.length));
    }
  });
  const tab = async (name) => {
    await openTab(page, name);
    await page.getByRole('heading', { name, level: 2 }).waitFor();
    await page.waitForFunction(() => document.querySelector('#tab [aria-busy]') === null);
  };
  const text = () => page.evaluate(() => document.getElementById('tab').innerText);
  // A review of the first strength: one button. A strong one: the password and
  // the space's name typed. Both on the Hub's own page, and back.
  const agree = async (key, strong) => {
    await page.waitForURL(/\/auth\/review\//);
    out[key] = await page.evaluate(() => document.body.innerText);
    if (strong) {
      await page.locator('input[name=password]').fill(input.password);
      await page.locator('input[name=confirm]').fill(input.space);
    }
    await page.getByRole('button', { name: 'Make these changes' }).click();
    await page.waitForURL(input.dashboard + '/**');
    await page.getByText('The change was made.').waitFor();
    await page.waitForFunction(() => document.querySelector('#tab [aria-busy]') === null);
  };

  await enter(page, input.dashboard + '/');
  await spaceLink(page, input.space).click();
  await page.getByRole('heading', { name: input.space, level: 1 }).waitFor();

  // ---- addresses -----------------------------------------------------------
  await tab('Addresses');
  await page.getByRole('cell', { name: 'Made from the name' }).waitFor();
  out.addresses_before = await text();
  await page.getByText('Add an address', { exact: true }).click();
  await page.locator('#address-alias').fill('nightly-two');
  await page.getByRole('button', { name: 'Review adding the alias' }).click();
  await agree('alias_review', true);
  await page.getByRole('cell', { name: 'nightly-two', exact: true }).waitFor();
  out.addresses_after = await text();
  step('an alias is added by a strong review');
  await setState(page, 'The address that names the space', input.space, 'nightly-two');
  await page.waitForURL(/\/auth\/review\//);
  out.primary_review = await page.evaluate(() => document.body.innerText);
  // Left without agreeing: the page shows the address the Hub has.
  await page.goBack();
  await idle();
  await stateShown(page, 'The address that names the space', input.space);
  await page.getByRole('button', { name: /^Take off the space: nightly-two/ }).click();
  await agree('alias_off_review', true);
  await page.getByText('Made from the name').waitFor();
  out.addresses_end = await text();
  step('an alias is taken off by a strong review');

  // ---- source --------------------------------------------------------------
  await tab('Source');
  await page.getByText('The space has no Git source.').waitFor();
  await page.getByText('Set the source', { exact: true }).click();
  await page.locator('#source-integration').fill('gh');
  await page.locator('#source-repository').fill('acme/site');
  await page.locator('#source-ref').fill('main');
  await page.locator('#source-path').fill('docs');
  await page.locator('#source-follow').check();
  await page.getByRole('button', { name: 'Review the change' }).click();
  await agree('source_review', true);
  await page.getByText('acme/site', { exact: true }).waitFor();
  out.source_after_set = await text();
  step('a source is set by a strong review');
  await setState(page, 'Following the branch or tag', 'On', 'Off');
  await agree('unfollow_review', false);
  await stateShown(page, 'Following the branch or tag', 'Off');
  out.source_after_unfollow = await text();
  // Turning it on sets the same source again: the Hub's page says it, and it
  // is not agreed to here.
  await setState(page, 'Following the branch or tag', 'Off', 'On');
  await page.waitForURL(/\/auth\/review\//);
  out.follow_review = await page.evaluate(() => document.body.innerText);
  await page.goBack();
  await idle();
  await stateShown(page, 'Following the branch or tag', 'Off');
  step('following is turned off by a review');
  await page.getByRole('button', { name: 'Remove the source' }).click();
  await agree('clear_review', false);
  await page.getByText('The space has no Git source.').waitFor();
  step('the source is removed by a review');

  // ---- mail ----------------------------------------------------------------
  await tab('Mail');
  out.mail_before = await text();
  await page.getByText('Change the mail settings', { exact: true }).click();
  await page.locator('#mail-success').fill('viewers');
  await page.locator('#mail-failure').fill('owner, ops@example.com');
  await page.getByRole('button', { name: 'Review the change' }).click();
  await agree('mail_review', false);
  await page.getByText('ops@example.com').first().waitFor();
  out.mail_after = await text();
  step('mail is set by a review');
  // A refusal when prepared stays on the screen.
  await page.getByText('Change the mail settings', { exact: true }).click();
  await page.locator('#mail-failure').fill('someone@elsewhere.test');
  await page.getByRole('button', { name: 'Review the change' }).click();
  await page.getByText(/mail\.recipient_not_allowed/).waitFor();
  out.mail_refused_here = page.url().startsWith(input.dashboard);
  step('mail the route would refuse is refused when prepared');

  await page.setViewportSize({ width: 320, height: 700 });
  out.overflow_at_320 = await page.evaluate(() => document.documentElement.scrollWidth - 320);
  out.final_storage = await page.evaluate(() => JSON.stringify(Object.assign({}, window.sessionStorage)));
  await context.close();
});
