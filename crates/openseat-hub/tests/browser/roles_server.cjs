// Drives a headless Chromium through the parts of the server (Administration)
// as people whose server roles give them different permissions: who may only
// read the server's status is shown the backends and the nodes and no button
// that changes one; an administrator is shown them all, and how the review of
// an integration's delete names its spaces. See e2e_dashboard_roles/server.rs,
// which decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub, dashboard  the origins
//   cookies         the session cookies, "name=value", all of a fresh sign-in:
//                   `reader` (reads the status), `backends` and `nodes` (each
//                   manages the one besides) and `admin`
'use strict';

const { run, watchConsole, signedInVisit } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

run([], async (browser, out, step) => {
  const look = async (who) => {
    const context = await browser.newContext({ viewport: { width: 1200, height: 800 } });
    context.setDefaultTimeout(30000);
    const cookie = input.cookies[who];
    const eq = cookie.indexOf('=');
    await context.addCookies([{ name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub }]);
    const page = await context.newPage();
    watchConsole(page, out);
    page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
    // A second active node beside the Hub's own: the last one is never offered
    // to drain, whoever asks.
    await page.route('**/api/v1/admin/nodes', async (route) => {
      if (route.request().method() !== 'GET') return route.continue();
      const response = await route.fetch();
      const answer = await response.json();
      answer.nodes = [{ ...answer.nodes[0], state: 'active' }, { ...answer.nodes[0], id: 'other', name: 'node-2', state: 'active', this: false }];
      return route.fulfill({ response, json: answer });
    });
    await signedInVisit(page, input.dashboard + '/');
    const seen = {};
    for (const [part, title] of [['backends', 'Backends'], ['nodes', 'Nodes']]) {
      await page.goto(input.dashboard + '/#/admin/' + part);
      await page.getByRole('heading', { name: title, level: 2, exact: true }).waitFor();
      await page.locator('#view tbody tr').first().waitFor();
      seen[part] = await page.evaluate(() => ({
        rows: document.querySelectorAll('#view tbody tr').length,
        headers: Array.from(document.querySelectorAll('#view th')).map((c) => c.textContent),
        buttons: Array.from(document.querySelectorAll('#view button')).filter((b) => !b.hidden).map((b) => b.textContent),
        fields: Array.from(document.querySelectorAll('#view input')).map((i) => i.id),
      }));
    }
    out[who] = seen;
    step(who);
    return { context, page };
  };

  for (const who of ['reader', 'backends', 'nodes']) {
    await (await look(who)).context.close();
  }
  const { context, page } = await look('admin');
  await page.goto(input.dashboard + '/#/admin/integrations');
  await page.getByRole('button', { name: 'Manage gh', exact: true }).click();
  const panel = page.locator('#view section.panel');
  await panel.waitFor();
  out.manage = await panel.innerText();
  await context.close();
  step('the panel of an integration');
});
