// Drives a headless Chromium through the list of a person's own tokens
// (design `roles.md` §5, AC-40): the rows, and what each token can do now,
// which is asked for when the part is opened. See
// e2e_dashboard_roles/tokens.rs, which decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub, dashboard  the origins
//   cookies         the session cookies, "name=value", by the person's name;
//                   the script looks at the screen as each of them
// Output, under `people` and the person's name:
//   title, text     of the page's tab, and of the whole screen
//   rows            of each token: `label`, `entries`, `used`, `expires`, and
//                   `gives`: a pair (entry, what it gives) for each entry
//   controls        the names of the buttons and fields of the screen
//   markup          how many elements the label with markup made
//   unopened        how many entries were explained before a part was opened
//   links           where the links of the screen lead
'use strict';

const { run, watchConsole, signedInVisit } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

run([], async (browser, out, step) => {
  out.people = {};
  for (const [who, cookie] of Object.entries(input.cookies)) {
    const context = await browser.newContext({ viewport: { width: 1000, height: 800 } });
    context.setDefaultTimeout(30000);
    const eq = cookie.indexOf('=');
    await context.addCookies([{ name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub }]);
    const page = await context.newPage();
    watchConsole(page, out);
    page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
    await signedInVisit(page, input.dashboard + '/');
    await page.goto(input.dashboard + '/#/tokens');
    await page.getByRole('heading', { name: 'Tokens', level: 1 }).waitFor();
    const idle = () => page.waitForFunction(() => document.querySelector('#view [aria-busy]') === null);
    await idle();
    // What a token gives is not asked for before it is opened.
    const parts = page.locator('#view details');
    const unopened = await page.locator('#view details li').count();
    for (let i = 0; i < await parts.count(); i += 1) {
      await parts.nth(i).getByText('What it can do now', { exact: true }).click();
      await parts.nth(i).locator('li').first().waitFor();
    }
    await idle();
    step('the tokens of ' + who);
    out.people[who] = await page.evaluate(() => {
      const all = (from, what) => Array.from(from.querySelectorAll(what));
      return {
        title: document.title,
        text: document.getElementById('view').innerText,
        rows: all(document, '#view tbody tr').map((row) => ({
          label: row.cells[0].textContent,
          about: row.querySelector('summary').getAttribute('aria-label'),
          entries: all(row, 'td > div > ul > li').map((li) => li.textContent),
          used: row.cells[2].textContent,
          expires: row.cells[3].textContent,
          gives: all(row, 'details li').map((li) => [li.querySelector('.nm').textContent, li.querySelector('.help').textContent]),
        })),
        controls: all(document, '#view button, #view input').map((el) => el.textContent || el.getAttribute('name')),
        markup: all(document, '#view img, #view script').length,
        links: all(document, '#view a').map((a) => a.getAttribute('href')),
      };
    });
    out.people[who].unopened = unopened;
    await context.close();
  }
});
