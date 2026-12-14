// Drives a headless Chromium through what the dashboard shows of a space by
// its kind, and to a viewer (DB-36): a service has no Runs, Schedule or
// Parameters tab; a document has the three, with no value fields for one run;
// a script has the three; a viewer of a script sees its runs and their log,
// with no button and no values, and nothing else of the job tabs. See
// e2e_dashboard_browser.rs, which decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub, dashboard  the origins
//   owner, viewer   the session cookies, "name=value", of the owner of the
//                   spaces and of a person who only views `script`
//   service, document, script  the names of the three spaces
'use strict';

const { run, watchConsole, enter } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

run([], async (browser, out, step) => {
  const open = async (cookie) => {
    const context = await browser.newContext({ viewport: { width: 1000, height: 800 } });
    context.setDefaultTimeout(30000);
    const eq = cookie.indexOf('=');
    await context.addCookies([{ name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub }]);
    const page = await context.newPage();
    watchConsole(page, out);
    page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
    await enter(page, input.dashboard + '/');
    // The sign-in exchange ends with the page replacing its own address; a
    // later navigation must not be overtaken by that.
    await page.waitForFunction(() => location.hash.startsWith('#/'));
    return { context, page };
  };
  const go = async (page, space) => {
    await page.goto(input.dashboard + '/#/spaces/' + space);
    await page.getByRole('heading', { name: space, level: 1 }).waitFor();
  };
  const tabs = (page) => page.evaluate(() =>
    Array.from(document.querySelectorAll('nav[aria-label="Parts of the space"] a')).map((a) => a.textContent));
  const idle = (page) => page.waitForFunction(() => document.querySelector('#tab [aria-busy]') === null);
  const buttons = (page) => page.evaluate(() =>
    Array.from(document.querySelectorAll('#tab button')).filter((b) => !b.hidden).map((b) => b.textContent));

  const owner = await open(input.owner);
  out.tabs = {};
  for (const kind of ['service', 'document', 'script']) {
    await go(owner.page, input[kind]);
    out.tabs[kind] = await tabs(owner.page);
  }
  step('the tabs of each kind');
  // A service has no runs screen to go to by its address either.
  await owner.page.goto(input.dashboard + '/#/spaces/' + input.service + '/runs');
  await owner.page.getByRole('heading', { name: input.service, level: 1 }).waitFor();
  await idle(owner.page);
  out.service_runs_address = await owner.page.evaluate(() => document.getElementById('tab').innerText);
  step('a service has no runs by address');
  // A document: the button to render, and no field for a value.
  await go(owner.page, input.document);
  await owner.page.getByRole('link', { name: 'Runs', exact: true }).click();
  await owner.page.getByRole('button', { name: 'Start a run', exact: true }).waitFor();
  await idle(owner.page);
  out.document_fields = await owner.page.getByLabel(/^Value of /).count();
  out.document_runs = await owner.page.evaluate(() => document.getElementById('tab').innerText);
  step('a document takes no values');
  // A script of the owner: values are shown, with the buttons.
  await go(owner.page, input.script);
  await owner.page.getByRole('link', { name: 'Runs', exact: true }).click();
  await owner.page.getByRole('cell', { name: 'succeeded' }).waitFor();
  await owner.page.getByRole('row', { name: /succeeded/ }).getByRole('link', { name: 'Open' }).click();
  await owner.page.locator('#tab').getByText('Parameters', { exact: true }).waitFor();
  out.owner_script_run = await owner.page.evaluate(() => document.getElementById('tab').innerText);
  await owner.context.close();

  const viewer = await open(input.viewer);
  await go(viewer.page, input.script);
  out.viewer_tabs = await tabs(viewer.page);
  await viewer.page.getByRole('link', { name: 'Runs', exact: true }).click();
  await viewer.page.getByRole('cell', { name: 'succeeded' }).waitFor();
  out.viewer_runs = await viewer.page.evaluate(() => document.getElementById('tab').innerText);
  out.viewer_runs_buttons = await buttons(viewer.page);
  await viewer.page.getByRole('row', { name: /succeeded/ }).getByRole('link', { name: 'Open' }).click();
  await viewer.page.getByRole('heading', { name: 'Run', level: 2 }).waitFor();
  await viewer.page.getByText('The log has ended.').or(viewer.page.getByText(/^Ended: /)).first().waitFor();
  await viewer.page.getByText('the last line').waitFor();
  out.viewer_run = await viewer.page.evaluate(() => document.getElementById('tab').innerText);
  out.viewer_run_buttons = await buttons(viewer.page);
  // Its Parameters tab shows the variants and asks for no declaration.
  await viewer.page.getByRole('link', { name: 'Parameters', exact: true }).click();
  await viewer.page.getByRole('heading', { name: 'Parameters', level: 2 }).waitFor();
  await idle(viewer.page);
  out.viewer_params = await viewer.page.evaluate(() => document.getElementById('tab').innerText);
  out.viewer_params_buttons = await buttons(viewer.page);
  // The tabs it is not shown are no screens of its either.
  await viewer.page.goto(input.dashboard + '/#/spaces/' + input.script + '/schedule');
  await viewer.page.getByRole('heading', { name: input.script, level: 1 }).waitFor();
  await idle(viewer.page);
  out.viewer_schedule_address = await viewer.page.evaluate(() => document.getElementById('tab').innerText);
  step('a viewer reads runs and a log');
  await viewer.context.close();
});
