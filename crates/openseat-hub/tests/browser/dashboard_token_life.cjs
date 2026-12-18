// Drives a headless Chromium to see how the dashboard counts its token's life.
// The dashboard renews a token two minutes before its end, when it next makes
// a call. The exchange's answer is changed as the page reads it: in the first page it
// says `expires_in: 125`, so the token is renewed once about five seconds have
// passed; in the second it says nothing of the token's life (and no `Date`),
// so the dashboard assumes five minutes and renews nothing in that time. See
// e2e_dashboard_browser.rs, which decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub        the Hub's origin
//   dashboard  the dashboard's origin
//   cookie     the Hub's session cookie of the signed-in person, "name=value"
'use strict';

const { run, watchConsole, enter } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

run([], async (browser, out, step) => {
  const visit = async (life) => {
    const context = await browser.newContext({ viewport: { width: 1000, height: 800 } });
    context.setDefaultTimeout(30000);
    const eq = input.cookie.indexOf('=');
    await context.addCookies([{ name: input.cookie.slice(0, eq), value: input.cookie.slice(eq + 1), url: input.hub }]);
    const page = await context.newPage();
    watchConsole(page, out);
    page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
    const seen = { answer: null, renewals: [] };
    // The exchange's answer, as the Hub gave it, is changed as the dashboard
    // reads it: its `fetch` is wrapped before the page's own code runs.
    await page.addInitScript((life) => {
      const original = window.fetch;
      window.fetch = async (...args) => {
        const response = await original(...args);
        const from = args[0];
        const url = typeof from === 'string' ? from : from.url;
        if (!url.endsWith('/api/v1/auth/dashboard-token')) {
          return response;
        }
        const body = await response.json();
        window.__exchange = { expires_in: body.expires_in, has_token: typeof body.token === 'string' };
        if (life === null) {
          delete body.expires_in;
        } else {
          body.expires_in = life;
        }
        return new Response(JSON.stringify(body), { status: response.status, headers: { 'Content-Type': 'application/json' } });
      };
    }, life);
    page.on('request', (r) => {
      if (r.url().endsWith('/api/v1/auth/dashboard-token/renew')) {
        seen.renewals.push(Date.now());
      }
    });
    await enter(page, input.dashboard + '/');
    await page.getByRole('heading', { name: 'Spaces', level: 1 }).waitFor();
    seen.answer = await page.evaluate(() => window.__exchange);
    const began = Date.now();
    // Calls are what renew a token: make one after seven seconds.
    await page.waitForTimeout(7000);
    await page.evaluate(() => { window.location.hash = '#/spaces/nothing-here'; });
    await page.waitForTimeout(2500);
    seen.waited_ms = Date.now() - began;
    seen.renewals = seen.renewals.map((at) => at - began);
    await context.close();
    return seen;
  };

  out.exact = await visit(125);
  step('a token that says it lives 125 seconds is renewed after five');
  out.assumed = await visit(null);
  step('a token that says nothing of its life is taken to live five minutes');
});
