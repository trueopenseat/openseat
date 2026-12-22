// Drives a headless browser through the frame of the dashboard (FE-P1): the
// name and the wordmark, the title of each screen, and the live regions.
// See e2e_dashboard_browser.rs, which decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   part       "names" (the wordmark and the titles)
//   hub        the Hub's origin
//   dashboard  the dashboard's origin
//   cookie     the Hub's session cookie of a publisher, "name=value"
//   admin      the Hub's session cookie of an administrator
//   space      the name of a space the publisher has
'use strict';

const { run, watchConsole, endedByThePage, enter } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

async function signedIn(browser, cookie) {
  const context = await browser.newContext({ viewport: { width: 1000, height: 800 } });
  context.setDefaultTimeout(30000);
  const eq = cookie.indexOf('=');
  await context.addCookies([{ name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub }]);
  return context;
}

function watch(page, out) {
  watchConsole(page, out);
  page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
  page.on('requestfailed', (r) => {
    const why = (r.failure() || {}).errorText;
    if (!endedByThePage(why)) out.console_errors.push('failed: ' + r.url() + ' ' + why);
  });
}

async function names(browser, out, step) {
  const context = await signedIn(browser, input.cookie);
  const page = await context.newPage();
  watch(page, out);
  await enter(page, input.dashboard + '/');
  await page.getByRole('heading', { name: 'Spaces' }).waitFor();
  // The wordmark: one link, three spans, in this order.
  out.wordmark = await page.evaluate(() => {
    const link = document.querySelector('header a.wordmark');
    if (link === null) return null;
    return {
      href: link.getAttribute('href'),
      children: Array.from(link.children).map((c) => ({
        tag: c.tagName,
        class: c.getAttribute('class'),
        role: c.getAttribute('role'),
        label: c.getAttribute('aria-label'),
        text: c.textContent,
      })),
      text_nodes: Array.from(link.childNodes).filter((n) => n.nodeType === 3).length,
    };
  });
  step('the wordmark');
  const titles = {};
  const title = async (hash, heading) => {
    await page.evaluate((h) => { window.location.hash = h; }, hash);
    if (heading !== null) await page.getByRole('heading', { name: heading }).first().waitFor();
    titles[hash] = await page.title();
  };
  await title('#/', 'Spaces');
  await title('#/spaces/report/logs', 'report');
  await title('#/nowhere/at/all', 'Not found');
  await title('#/spaces/%1b%5b31m', null);
  await page.waitForFunction(() => document.title.includes('\u241b'));
  titles['#/spaces/%1b%5b31m'] = await page.title();
  out.titles = titles;
  step('the titles');
  // 320 px: the pronunciation is hidden from sight and stays for readers.
  await page.evaluate(() => { window.location.hash = '#/'; });
  await page.setViewportSize({ width: 320, height: 700 });
  out.at_320 = await page.evaluate(() => {
    const ipa = document.querySelector('.wordmark-ipa');
    const box = ipa.getBoundingClientRect();
    const product = document.querySelector('.wordmark .product').getBoundingClientRect();
    return {
      ipa_width: box.width,
      ipa_label: ipa.getAttribute('aria-label'),
      product_width: product.width,
      overflow: document.documentElement.scrollWidth - 320,
    };
  });
  step('320 pixels');
  await context.close();

  // An administrator's title.
  const admin = await signedIn(browser, input.admin);
  const apage = await admin.newPage();
  watch(apage, out);
  await enter(apage, input.dashboard + '/');
  await apage.getByRole('heading', { name: 'Spaces' }).waitFor();
  await apage.evaluate(() => { window.location.hash = '#/admin/groups'; });
  await apage.getByRole('heading', { name: 'Administration' }).waitFor();
  out.titles['#/admin/groups'] = await apage.title();
  step('the administrator\'s title');
  await admin.close();
}

run([], async (browser, out, step) => {
  if (input.part === 'names') await names(browser, out, step);
  else throw new Error('unknown part ' + input.part);
});
