// Drives a headless Chromium through the dashboard of a Hub with galaxies
// turned off, as an administrator: what each screen says and links to, and what
// was asked of the Hub.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub, dashboard  the origins
//   cookie          the administrator's session cookie
'use strict';

const { run, watchConsole, enter } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

run([], async (browser, out, step) => {
  out.asked = [];
  out.screens = {};
  const context = await browser.newContext({ viewport: { width: 1100, height: 900 } });
  context.setDefaultTimeout(20000);
  const eq = input.cookie.indexOf('=');
  await context.addCookies([{ name: input.cookie.slice(0, eq), value: input.cookie.slice(eq + 1), url: input.hub }]);
  const page = await context.newPage();
  watchConsole(page, out);
  page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
  page.on('request', (r) => {
    if (r.url().includes('/api/')) out.asked.push(new URL(r.url()).pathname);
  });
  for (const at of ['#/', '#/spaces/board', '#/spaces/board/access', '#/admin/roles', '#/admin/roles/server/admin', '#/galaxies', '#/galaxies/analytics', '#/galaxies/analytics/volumes']) {
    await page.evaluate(() => document.querySelector('#view > *')?.setAttribute('data-old', ''));
    await enter(page, input.dashboard + '/' + at);
    // The address is put back once the sign-in has returned.
    await page.waitForFunction((h) => window.location.hash === h, at);
    await page.waitForFunction(() => document.querySelector('#top nav') !== null && document.querySelector('#view h1') !== null && document.querySelector('#view [aria-busy], #view [data-old]') === null);
    out.screens[at] = await page.evaluate(() => ({
      links: Array.from(document.querySelectorAll('#top a')).map((a) => a.innerText),
      text: document.getElementById('view').innerText,
      // The names of the forms and their fields, open or not.
      names: Array.from(document.querySelectorAll('#view summary, #view label, #view h3')).map((e) => e.textContent),
    }));
    step(at);
  }
});
