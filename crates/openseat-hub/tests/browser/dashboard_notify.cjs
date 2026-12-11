// Drives a headless Chromium through the Notifications part of a space's page
// (webhooks piece W5a): shown to a collaborator and the owner with the host and
// no address or secret, absent for a viewer, the owner's Clear through a
// review of the first strength, and the commands the page shows for what it
// does not do. See e2e_dashboard_browser.rs, which decides from what this
// prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub, dashboard  the origins
//   owner, collaborator, viewer  the session cookies, "name=value", of the
//                   owner of the space, a collaborator and a viewer of it
//   space           the name of the job space
//   mode            "off" for a Hub with notifications off and none set: only
//                   the owner is driven, and only what the part says is read
'use strict';

const { run, watchConsole } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

run([], async (browser, out, step) => {
  out.posts = [];
  const open = async (cookie) => {
    const context = await browser.newContext({ viewport: { width: 1000, height: 800 } });
    context.setDefaultTimeout(30000);
    const eq = cookie.indexOf('=');
    await context.addCookies([{ name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub }]);
    const page = await context.newPage();
    watchConsole(page, out);
    page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
    page.on('request', (r) => {
      if (r.method() !== 'GET' && r.url().startsWith(input.hub + '/api/')) {
        out.posts.push(r.method() + ' ' + r.url().slice(input.hub.length));
      }
    });
    await page.goto(input.dashboard + '/#/spaces/' + input.space);
    await page.getByRole('heading', { name: input.space, level: 1 }).waitFor();
    return { context, page };
  };
  const tabs = (page) => page.evaluate(() =>
    Array.from(document.querySelectorAll('nav[aria-label="Parts of the space"] a')).map((a) => a.textContent));
  const idle = (page) => page.waitForFunction(() => document.querySelector('#tab [aria-busy]') === null);
  const text = (page) => page.evaluate(() => document.getElementById('tab').innerText);
  const buttons = (page) => page.evaluate(() =>
    Array.from(document.querySelectorAll('#tab button')).filter((b) => !b.hidden).map((b) => b.textContent));
  const notifications = async (page) => {
    await page.getByRole('link', { name: 'Notifications', exact: true }).click();
    await page.getByRole('heading', { name: 'Notifications', level: 2 }).waitFor();
    await idle(page);
  };

  if (input.mode === 'off') {
    const owner = await open(input.owner);
    await notifications(owner.page);
    out.off_text = await text(owner.page);
    out.off_buttons = await buttons(owner.page);
    step('a Hub with notifications off says so');
    await owner.context.close();
    return;
  }

  // A viewer sees no part, by its link or by its address.
  const viewer = await open(input.viewer);
  out.viewer_tabs = await tabs(viewer.page);
  await viewer.page.goto(input.dashboard + '/#/spaces/' + input.space + '/notify');
  await viewer.page.getByRole('heading', { name: input.space, level: 1 }).waitFor();
  await idle(viewer.page);
  out.viewer_address_text = await text(viewer.page);
  step('a viewer is shown no Notifications part');
  await viewer.context.close();

  // A collaborator reads it and has no button.
  const collaborator = await open(input.collaborator);
  out.collaborator_tabs = await tabs(collaborator.page);
  await notifications(collaborator.page);
  out.collaborator_text = await text(collaborator.page);
  out.collaborator_buttons = await buttons(collaborator.page);
  step('a collaborator reads the notification');
  await collaborator.context.close();

  // The owner reads it, and clears it through a review.
  const owner = await open(input.owner);
  await notifications(owner.page);
  await owner.page.getByText('127.0.0.1').first().waitFor();
  out.owner_text = await text(owner.page);
  out.owner_buttons = await buttons(owner.page);
  out.owner_html = await owner.page.evaluate(() => document.body.innerHTML);
  step('the owner reads the notification');
  await owner.page.getByRole('button', { name: 'Clear the notification' }).click();
  await owner.page.waitForURL(/\/auth\/review\//);
  out.clear_review = await owner.page.evaluate(() => document.body.innerText);
  await owner.page.getByRole('button', { name: 'Make these changes' }).click();
  await owner.page.waitForURL(input.dashboard + '/**');
  await owner.page.getByText('The change was made.').waitFor();
  await owner.page.getByText('The space has no notification.').waitFor();
  await idle(owner.page);
  out.after_clear = await text(owner.page);
  step('the notification is cleared by a review');
  await owner.page.setViewportSize({ width: 320, height: 700 });
  out.overflow_at_320 = await owner.page.evaluate(() => document.documentElement.scrollWidth - 320);
  out.final_storage = await owner.page.evaluate(() => JSON.stringify(Object.assign({}, window.sessionStorage)));
  await owner.context.close();
});
