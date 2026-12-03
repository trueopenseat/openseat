// Drives a headless Chromium through the Hub's pages of sign-in through a
// provider and of `openseat login` (the device page). See
// e2e_browser_sign_in.rs, which decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub        the Hub's origin, e.g. "http://localhost:4567"
//   provider   the name the sign-in page shows for the provider
//   user_code  the code `openseat login` printed
'use strict';

const { run, watchConsole, cookies } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

// The sign-in page, its link to the provider, and the way back.
async function providerSignIn(browser, out, step) {
  const context = await browser.newContext();
  context.setDefaultTimeout(30000);
  const page = await context.newPage();
  watchConsole(page, out);
  const visited = [];
  page.on('request', (request) => {
    if (request.isNavigationRequest() && request.frame() === page.mainFrame()) {
      visited.push(request.url());
    }
  });
  await page.goto(input.hub + '/auth/signin');
  out.sign_in_page_has_form = (await page.locator('#username').count()) === 1;
  await page.getByRole('link', { name: `Sign in with ${input.provider}` }).click();
  await page.waitForURL(input.hub + '/');
  step('signed in through the provider');
  out.provider_navigations = visited;
  out.landed_url = page.url();
  out.landed_text = await page.evaluate(() => document.body.innerText);
  out.provider_cookies = await cookies(context);
  out.provider_script_visible_cookies = await page.evaluate(() => document.cookie);
  await context.close();
}

// `openseat login` in the terminal; in the browser the device page, the
// sign-in through the provider on the way, the code, and Approve.
async function devicePage(browser, out, step) {
  const context = await browser.newContext();
  context.setDefaultTimeout(30000);
  const page = await context.newPage();
  watchConsole(page, out);
  await page.goto(input.hub + '/auth/device');
  out.device_sign_in_url = page.url();
  await page.getByRole('link', { name: `Sign in with ${input.provider}` }).click();
  await page.waitForURL(input.hub + '/auth/device');
  step('signed in on the way to the device page');

  // Typed as a person might: lower case, a space for the hyphen.
  await page.fill('#user_code', input.user_code.toLowerCase().replace('-', ' '));
  await page.getByRole('button', { name: 'Continue' }).click();
  await page.getByRole('button', { name: 'Approve' }).waitFor();
  out.approval_page_text = await page.evaluate(() => document.body.innerText);
  step('typed the code');

  await page.getByRole('button', { name: 'Approve' }).click();
  await page.getByText('The sign-in is approved').waitFor();
  out.approved_text = await page.evaluate(() => document.body.innerText);
  step('approved');
  await context.close();
}

run([], async (browser, out, step) => {
  await providerSignIn(browser, out, step);
  await devicePage(browser, out, step);
});
