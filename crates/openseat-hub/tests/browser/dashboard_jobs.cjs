// Drives a headless Chromium through the dashboard's screens for a job space
// (dashboard piece D3c1): its runs (the list, one run with its log, cancel and
// start), its schedule (shown, paused and resumed by the token itself, set and
// cleared through a review on the Hub's own page and back), and its parameters
// and variants. See e2e_dashboard_browser.rs, which decides from what this
// prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub        the Hub's origin, e.g. "http://localhost:4567"
//   dashboard  the dashboard's origin, e.g. "http://dash.localhost:4567"
//   cookie     the Hub's session cookie of the signed-in person, "name=value"
//   space      the name of the job space the person owns
'use strict';

const { setState, stateShown, refuse, run, watchConsole, endedByThePage, enter, spaceLink, openTab } = require('./common.cjs');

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
  page.on('requestfailed', (r) => {
    const why = (r.failure() || {}).errorText;
    if (!endedByThePage(why)) out.console_errors.push('failed: ' + r.url() + ' ' + why);
  });
  // What the page asked the Hub to do, by method and path: a read is a GET.
  out.posts = [];
  page.on('request', (r) => {
    if (r.method() === 'POST' && r.url().startsWith(input.hub + '/api/')) {
      out.posts.push(r.url().slice(input.hub.length));
    }
  });
  const view = () => page.evaluate(() => document.getElementById('view').innerText);
  const idle = () => page.waitForFunction(() => document.querySelector('#tab [aria-busy]') === null);
  const tab = async (name, heading) => {
    await openTab(page, name);
    await page.getByRole('heading', { name: heading, level: 2 }).waitFor();
    await idle();
  };

  await enter(page, input.dashboard + '/');
  await spaceLink(page, input.space).click();
  await page.getByRole('heading', { name: input.space, level: 1 }).waitFor();
  step('the space page');

  // ---- runs ----------------------------------------------------------------
  await tab('Runs', 'Runs');
  await page.getByRole('cell', { name: 'succeeded' }).waitFor();
  out.runs_url = page.url();
  out.runs_text = await page.evaluate(() => document.getElementById('tab').innerText);
  // A queued run can be cancelled by the token itself.
  const cancel = page.getByRole('button', { name: /^Cancel the run of/ });
  out.cancel_buttons_before = await cancel.count();
  await cancel.first().click();
  await page.getByText('Cancel asked: the run is cancelled.').waitFor();
  out.cancel_buttons_after = await page.getByRole('button', { name: /^Cancel the run of/ }).count();
  out.runs_after_cancel = await page.evaluate(() => document.getElementById('tab').innerText);
  step('a run is cancelled');
  // One run: its facts, its values and its log.
  await page.getByRole('row', { name: /succeeded/ }).getByRole('link', { name: 'Open' }).click();
  await page.getByRole('heading', { name: 'Run', level: 2 }).waitFor();
  await page.getByText('The log has ended.').or(page.getByText(/^Ended: /)).first().waitFor();
  await page.locator('#tab').getByText('Parameters', { exact: true }).waitFor();
  out.run_url = page.url();
  out.run_text = await page.evaluate(() => document.getElementById('tab').innerText);
  step('one run');
  // Starting a run: the Hub answers, and the dashboard shows its answer.
  await page.getByRole('link', { name: 'All runs' }).click();
  await page.getByRole('heading', { name: 'Runs', level: 2 }).waitFor();
  await page.getByRole('button', { name: 'Start a run', exact: true }).waitFor();
  out.start_fields = await page.getByLabel(/^Value of /).count();
  await page.getByLabel('Value of year').fill('2031');
  await page.getByRole('button', { name: 'Start a run', exact: true }).click();
  await page.waitForFunction(() => /runs\/[^/]+$/.test(window.location.hash)
    || /\S/.test((document.querySelector('#tab p[aria-live]') || {}).textContent || ''));
  await page.locator('#tab').waitFor();
  await idle();
  out.after_start = {
    url: page.url(),
    text: await page.evaluate(() => document.getElementById('tab').innerText),
  };
  step('a run is started');

  // ---- the schedule: shown, set by a review, paused, cleared by a review ----
  await tab('Schedule', 'Schedule');
  await page.getByText('No schedule is set.').waitFor();
  out.schedule_empty = await view();
  await page.getByText('Set a schedule', { exact: true }).click();
  await page.locator('#schedule-fields').fill('0 7 * * *');
  await page.locator('#schedule-zone').fill('Europe/Warsaw');
  await page.locator('#schedule-missed').check();
  await page.getByRole('button', { name: 'Review the change' }).click();
  await page.waitForURL(/\/auth\/review\//);
  out.review_url = page.url();
  out.review_text = await page.evaluate(() => document.body.innerText);
  // The review's page is the Hub's own: nothing is set until the button.
  await page.getByRole('button', { name: 'Make these changes' }).click();
  await page.waitForURL(input.dashboard + '/**');
  await page.getByText('The change was made.').waitFor();
  await page.getByRole('heading', { name: 'Schedule', level: 2 }).waitFor();
  await stateShown(page, 'The schedule', 'Active');
  out.back_url = page.url();
  out.back_text = await view();
  out.back_storage = await page.evaluate(() => JSON.stringify(Object.assign({}, window.sessionStorage)));
  step('a schedule is set by a review');
  // The note belongs to the screen it came back to.
  await tab('Parameters', 'Parameters');
  out.note_gone = await page.evaluate(() => document.getElementById('note').innerText);
  await tab('Schedule', 'Schedule');
  await setState(page, 'The schedule', 'Active', 'Paused');
  await page.getByText('The schedule is paused.').waitFor();
  await stateShown(page, 'The schedule', 'Paused');
  // The keyboard is on the state that is now the current one.
  out.paused_focus = await page.evaluate(() => document.activeElement.id);
  out.paused_text = await view();
  await setState(page, 'The schedule', 'Paused', 'Active');
  await page.getByText('The schedule is active.').waitFor();
  await stateShown(page, 'The schedule', 'Active');
  // A call that fails: the message says so, and the control is at the state the
  // Hub has.
  await refuse(page, '**/schedule/pause');
  await setState(page, 'The schedule', 'Active', 'Paused');
  await page.getByText(/Refused by the test/).first().waitFor();
  await stateShown(page, 'The schedule', 'Active');
  await page.unroute('**/schedule/pause');
  step('a schedule is paused and resumed');
  await page.getByRole('button', { name: 'Clear the schedule' }).click();
  await page.waitForURL(/\/auth\/review\//);
  out.clear_review_text = await page.evaluate(() => document.body.innerText);
  await page.getByRole('button', { name: 'Make these changes' }).click();
  await page.waitForURL(input.dashboard + '/**');
  await page.getByText('The change was made.').waitFor();
  await page.getByText('No schedule is set.').waitFor();
  step('a schedule is cleared by a review');
  // A schedule the route would refuse is refused at once, when the review
  // is prepared, and the browser stays on the dashboard.
  await page.getByText('Set a schedule', { exact: true }).click();
  await page.locator('#schedule-fields').fill('every day');
  await page.getByRole('button', { name: 'Review the change' }).click();
  await page.getByText(/schedule\.invalid|not valid|cannot read|invalid/i).first().waitFor();
  out.refused_at_preparation = await page.evaluate(() => document.querySelector('#tab p[aria-live]').innerText);
  out.refused_stayed_here = page.url().startsWith(input.dashboard);
  step('a schedule the route would refuse is refused when prepared');

  // ---- parameters and variants ---------------------------------------------
  await tab('Parameters', 'Parameters');
  await page.getByRole('cell', { name: 'region', exact: true }).waitFor();
  await page.getByRole('cell', { name: 'apac', exact: true }).waitFor();
  out.params_text = await page.evaluate(() => document.getElementById('tab').innerText);
  const variant = 'The schedule of the variant apac';
  await setState(page, variant, 'Active', 'Paused');
  await page.getByText(variant + ' is paused.').waitFor();
  await stateShown(page, variant, 'Paused');
  await setState(page, variant, 'Paused', 'Active');
  await page.getByText(variant + ' is active.').waitFor();
  await stateShown(page, variant, 'Active');
  step('a variant\'s schedule is paused and resumed');
  const before = await page.evaluate(() => document.querySelector('#tab p[aria-live]').textContent);
  await page.getByRole('button', { name: /^Render now: the variant apac/ }).click();
  await page.waitForFunction((was) => /runs\/[^/]+$/.test(window.location.hash)
    || document.querySelector('#tab p[aria-live]').textContent !== was, before);
  await page.locator('#tab').waitFor();
  await idle();
  out.after_render = {
    url: page.url(),
    text: await page.evaluate(() => document.getElementById('tab').innerText),
  };
  step('a variant is rendered');

  // A space seen only through its visibility: no role, so no action button.
  await enter(page, input.dashboard + '/');
  await spaceLink(page, input.open_space).click();
  await page.getByRole('heading', { name: input.open_space, level: 1 }).waitFor();
  out.open_space_buttons = {};
  // Its viewer reads its runs; its schedule and parameters are for
  // collaborators, and their tabs are not shown (DB-36).
  out.open_space_tabs = await page.evaluate(() =>
    Array.from(document.querySelectorAll('nav.more a')).map((a) => a.textContent));
  for (const [name, heading] of [['Runs', 'Runs']]) {
    await tab(name, heading);
    out.open_space_buttons[name] = await page.evaluate(() => Array.from(document.querySelectorAll('#tab button')).filter((b) => !b.hidden).length);
  }
  step('a space seen only through its visibility has no buttons');

  // 320 pixels wide.
  await page.setViewportSize({ width: 320, height: 700 });
  out.overflow_at_320 = await page.evaluate(() => document.documentElement.scrollWidth - 320);
  step('320 pixels');
  out.final_storage = await page.evaluate(() => JSON.stringify(Object.assign({}, window.sessionStorage)));
  await context.close();
});
