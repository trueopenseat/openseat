// Drives a headless browser (Chromium, or Firefox with OPENSEAT_TEST_BROWSER;
// WebKit cannot map `idp.test` and is refused) through sign-in at Keycloak by SAML: the
// Hub's sign-in page, Keycloak's own login form, Keycloak's page that
// posts the response back across sites, and the Hub's pages after it.
// See sign_in_keycloak.rs, which runs one part at a time, acts between
// the parts, and decides from what this prints.
//
// The Hub serves TLS with a certificate made by the test for `localhost`.
// The browser trusts that one certificate by its public key
// (`--ignore-certificate-errors-spki-list`), so the Hub's pages are secure
// pages without a certificate error, as in production: `Secure` and
// `__Host-` cookies are kept, and `SameSite=None` applies. That switch is
// Chromium's own; Firefox has no switch for one key, so there the context
// ignores certificate errors (the pages are still https, so the cookies are
// the same). Keycloak is
// `idp.test`, mapped to this machine, so that its post to the Hub is
// cross-site.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   part       "sign_in", "again", "attacks", "device", "token_form" or
//              "visit"
//   hub        the Hub's origin, e.g. "https://localhost:5590"
//   provider   the id of the SAML provider, e.g. "keycloak"
//   name       the name the sign-in page shows for it
//   idp        Keycloak's origin as the browser sees it
//   cert       the Hub's certificate (PEM), which the browser is told to trust
//   user, password   the person at Keycloak
//   state_in   a file with the browser's cookies from an earlier part, or ""
//   state_out  the file to keep the cookies in for the next part
//   user_code  "device" part: the code `openseat login` printed
//   replay     "attacks" part: an earlier response as posted,
//              { saml_response, relay_state }
'use strict';

const crypto = require('crypto');
const fs = require('fs');
const { run, watchConsole, cookies, browserName } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);
const ACS = `${input.hub}/auth/saml/${input.provider}/acs`;
const IDP_PREFIX = `${input.idp}/realms/`;

async function newContext(browser) {
  // Chromium trusts the certificate by its key (extraArgs below); the others
  // cannot, and ignore certificate errors for this context.
  const options = browserName() === 'chromium' ? {} : { ignoreHTTPSErrors: true };
  if (input.state_in && fs.existsSync(input.state_in)) {
    options.storageState = input.state_in;
  }
  const context = await browser.newContext(options);
  context.setDefaultTimeout(45000);
  return context;
}

// A promise that is awaited later, or never if an earlier step fails:
// its failure must not end the script before the result is printed.
function later(promise) {
  promise.catch(() => {});
  return promise;
}

// Records the main frame's navigations of `page`.
function watchNavigations(page) {
  const visited = [];
  page.on('request', (request) => {
    if (request.isNavigationRequest() && request.frame() === page.mainFrame()) {
      visited.push(`${request.method()} ${request.url()}`);
    }
  });
  return visited;
}

// The address at Keycloak the Hub sent the browser to, from the
// navigations: it carries the Hub's request.
function requestAddress(visited) {
  const sent = visited.find((v) => v.startsWith(`GET ${IDP_PREFIX}`) && v.includes('SAMLRequest='));
  return sent ? sent.slice(4) : null;
}

// What the browser posted to the assertion consumer address and what the
// Hub answered, as `response` (a Playwright response) shows them.
async function acsSeen(response) {
  const request = response.request();
  const headers = await request.allHeaders();
  const answer = await response.allHeaders();
  const form = new URLSearchParams(request.postData() || '');
  const cookieNames = (headers.cookie || '')
    .split(';')
    .map((c) => c.trim().split('=')[0])
    .filter((n) => n !== '');
  return {
    status: response.status(),
    location: answer.location || null,
    set_cookie: answer['set-cookie'] || '',
    origin: headers.origin || null,
    sec_fetch_site: headers['sec-fetch-site'] || null,
    cookie_names: cookieNames,
    relay_state: form.get('RelayState'),
    saml_response: form.get('SAMLResponse'),
  };
}

// Keycloak's login form, if it is shown: fills what it asks for and
// submits. The user name is asked unless Keycloak already knows who signs
// in again (then it shows the name and asks for the password only).
async function keycloakForm(page, out) {
  const form = {};
  await page.locator('#password').waitFor({ state: 'visible' });
  form.url = page.url();
  form.username_asked = await page.locator('#username').isVisible();
  if (form.username_asked) {
    await page.fill('#username', input.user);
  }
  await page.fill('#password', input.password);
  await page.click('#kc-login');
  out.keycloak_forms.push(form);
}

// Waits until the browser is back at the Hub at `landing`, filling
// Keycloak's form on the way if Keycloak shows it. Returns what was posted
// to the assertion consumer address.
async function throughKeycloak(page, out, landing) {
  const posted = later(page.waitForResponse(
    (r) => r.url() === ACS && r.request().method() === 'POST', { timeout: 45000 }));
  const back = later(page.waitForURL(landing, { waitUntil: 'load' }).then(() => 'back'));
  const form = later(page.locator('#password').waitFor({ state: 'visible' }).then(() => 'form'));
  const first = await Promise.race([back, form]);
  if (first === 'form') {
    await keycloakForm(page, out);
    await back;
  }
  return acsSeen(await posted);
}

function cookieAt(list, prefix) {
  return list.filter((c) => c.name.startsWith(prefix));
}

// The sign-in page, the provider's link, Keycloak and back to the page
// the sign-in began on.
async function signIn(page, out, step) {
  const visited = watchNavigations(page);
  await page.goto(`${input.hub}/auth/signin`);
  const link = page.getByRole('link', { name: `Sign in with ${input.name}` });
  // The waiting sign-in's cookie, as the browser holds it while Keycloak
  // is asked: seen at Keycloak's first page or at its answer.
  const atKeycloak = later(page.waitForURL((url) => url.href.startsWith(IDP_PREFIX), { waitUntil: 'commit' })
    .then(async () => cookieAt(await cookies(page.context()), '__Host-openseat_saml_')));
  await link.click();
  const acs = await throughKeycloak(page, out, `${input.hub}/`);
  out.saml_cookies_at_keycloak = await atKeycloak;
  out.navigations = visited.slice();
  out.request_address = requestAddress(visited);
  out.acs = acs;
  out.landed_url = page.url();
  out.landed_text = await page.evaluate(() => document.body.innerText);
  out.cookies = await cookies(page.context());
  out.script_visible_cookies = await page.evaluate(() => document.cookie);
  step('signed in through Keycloak');
}

async function signOut(page, step) {
  await page.goto(`${input.hub}/`);
  await page.getByRole('button', { name: 'Sign out' }).click();
  await page.waitForLoadState('load');
  step('signed out of the Hub');
}

// The text of the Hub's answer to a post, once the browser shows it.
async function textAtAcs(page) {
  await page.waitForURL(ACS, { waitUntil: 'load' });
  return page.evaluate(() => document.body.innerText);
}

// A page of Keycloak's site that posts `fields` to the assertion consumer
// address, as Keycloak's own page does. Served by the browser's request
// interception, so that the post really comes from `idp.test`.
function postingPage(fields, action = ACS) {
  const inputs = Object.entries(fields)
    .map(([name, value]) => `<input type="hidden" name="${name}" value="${value}">`)
    .join('');
  return `<!doctype html><html><body><form method="post" action="${action}">${inputs}</form>` +
    '<script>document.forms[0].submit()</script></body></html>';
}

async function postFromKeycloakSite(page, fields) {
  const address = `${input.idp}/openseat-test/replay`;
  await page.route(address, (route) => route.fulfill({
    status: 200, contentType: 'text/html', body: postingPage(fields),
  }));
  const posted = later(page.waitForResponse((r) => r.url() === ACS && r.request().method() === 'POST'));
  await page.goto(address);
  const seen = await acsSeen(await posted);
  seen.page_text = await textAtAcs(page);
  await page.unroute(address);
  return seen;
}

// A sign-in from the Hub's sign-in page whose post to the assertion
// consumer address `change` alters before it leaves the browser. Returns
// what was posted and the Hub's answer.
async function signInChangedOnTheWay(page, out, change) {
  let changed = null;
  await page.route(ACS, async (route) => {
    const request = route.request();
    if (request.method() !== 'POST') {
      return route.continue();
    }
    changed = change(request.postData() || '');
    return route.continue({ postData: changed.body });
  });
  await page.goto(`${input.hub}/auth/signin`);
  const posted = later(page.waitForResponse((r) => r.url() === ACS && r.request().method() === 'POST'));
  await page.getByRole('link', { name: `Sign in with ${input.name}` }).click();
  const form = later(page.locator('#password').waitFor({ state: 'visible' }).then(() => 'form'));
  const answered = later(posted.then(() => 'answered'));
  if (await Promise.race([form, answered]) === 'form') {
    await keycloakForm(page, out);
  }
  const seen = await acsSeen(await posted);
  seen.changed = changed !== null && changed.changed;
  seen.page_text = await textAtAcs(page);
  await page.unroute(ACS);
  return seen;
}

// A response changed in transit: one value inside the signed assertion
// is replaced before the browser's post leaves for the Hub.
function tamper(postData) {
  const form = new URLSearchParams(postData);
  const xml = Buffer.from(form.get('SAMLResponse'), 'base64').toString('utf8');
  const changed = xml.split(`>${input.user}<`).join('>admin<');
  form.set('SAMLResponse', Buffer.from(changed, 'utf8').toString('base64'));
  return { body: form.toString(), changed: changed !== xml };
}

const parts = {
  // A first sign-in with Keycloak's form.
  async sign_in(context, page, out, step) {
    await signIn(page, out, step);
  },

  // Out of the Hub and in again: Keycloak answers from its own session.
  async again(context, page, out, step) {
    await signOut(page, step);
    out.after_sign_out_text = await page.evaluate(() => document.body.innerText);
    await signIn(page, out, step);
  },

  // A response changed in transit, then two replays, all from Keycloak's
  // site. The browser is signed out of the Hub first.
  async attacks(context, page, out, step) {
    await signOut(page, step);

    // 1. The person's own sign-in, with one value of the response changed.
    out.tampered = await signInChangedOnTheWay(page, out, (postData) => tamper(postData));
    step('posted a changed response');

    // 2. An earlier response posted again with its own RelayState: that
    // sign-in is over.
    out.replayed = await postFromKeycloakSite(page, {
      SAMLResponse: input.replay.saml_response, RelayState: input.replay.relay_state,
    });
    step('posted an earlier response again');

    // 3. An earlier response posted into a new sign-in of this browser,
    // whose cookie the browser sends: Keycloak's fresh response is swapped
    // for the earlier one on the way, under the new RelayState.
    out.replayed_into_new = await signInChangedOnTheWay(page, out, (postData) => {
      const form = new URLSearchParams(postData);
      const changed = form.get('SAMLResponse') !== input.replay.saml_response;
      form.set('SAMLResponse', input.replay.saml_response);
      return { body: form.toString(), changed };
    });
    step('posted an earlier response into a new sign-in');

    // 4. Keycloak's site posts to another address of the Hub that changes
    // state: the exemption is the assertion consumer address's alone.
    const elsewhere = `${input.idp}/openseat-test/elsewhere`;
    const signOutPath = `${input.hub}/auth/signout`;
    await page.route(elsewhere, (route) => route.fulfill({
      status: 200, contentType: 'text/html', body: postingPage({}, signOutPath),
    }));
    const foreign = later(page.waitForResponse((r) => r.url() === signOutPath));
    await page.goto(elsewhere);
    out.foreign_sign_out = { status: (await foreign).status() };
    await page.unroute(elsewhere);
    step('posted to another address from Keycloak\'s site');
    out.cookies = await cookies(context);
  },

  // The device page: a code of `openseat login --admin` or `--fresh`,
  // Approve, and the sign-in again at Keycloak that both need.
  async device(context, page, out, step) {
    const visited = watchNavigations(page);
    await page.goto(`${input.hub}/auth/device`);
    await page.fill('#user_code', input.user_code);
    await page.getByRole('button', { name: 'Continue' }).click();
    await page.getByRole('button', { name: 'Approve' }).waitFor();
    out.approval_page_text = await page.evaluate(() => document.body.innerText);
    await page.getByRole('button', { name: 'Approve' }).click();
    const again = page.getByRole('link', { name: 'Continue to sign in again' });
    await again.waitFor();
    out.sign_in_again_text = await page.evaluate(() => document.body.innerText);
    step('asked to sign in again');
    const posted = later(page.waitForResponse((r) => r.url() === ACS && r.request().method() === 'POST'));
    await again.click();
    const form = later(page.locator('#password').waitFor({ state: 'visible' }).then(() => 'form'));
    const answered = later(posted.then(() => 'answered'));
    if (await Promise.race([form, answered]) === 'form') {
      await keycloakForm(page, out);
    }
    out.acs = await acsSeen(await posted);
    await page.getByText('The sign-in is approved').waitFor();
    out.approved_text = await page.evaluate(() => document.body.innerText);
    out.request_address = requestAddress(visited);
    step('approved after signing in again');
  },

  // The form that creates a token of Posit Connect's form, which needs a
  // fresh proof: the page with the button "Sign in again at ...", the page
  // with the link that the button's post answers with, Keycloak, and the
  // form.
  async token_form(context, page, out, step) {
    const form = `${input.hub}/auth/account/connect-tokens/new`;
    const visited = watchNavigations(page);
    await page.goto(form);
    out.first_text = await page.evaluate(() => document.body.innerText);
    const button = page.getByRole('button', { name: /^Sign in again at / });
    if (!(await button.isVisible())) {
      step('the form opened at once');
      return;
    }
    step('asked to sign in again');
    // The button posts, and the answer is a page with a link: no redirect
    // from a form.
    await button.click();
    const again = page.getByRole('link', { name: 'Continue to sign in again' });
    await again.waitFor();
    out.link_text = await page.evaluate(() => document.body.innerText);
    out.acs = await (async () => {
      const posted = later(page.waitForResponse((r) => r.url() === ACS && r.request().method() === 'POST'));
      await again.click();
      const asked = later(page.locator('#password').waitFor({ state: 'visible' }).then(() => 'form'));
      const answered = later(posted.then(() => 'answered'));
      if (await Promise.race([asked, answered]) === 'form') {
        await keycloakForm(page, out);
      }
      return acsSeen(await posted);
    })();
    await page.waitForURL(form, { waitUntil: 'load' });
    out.form_text = await page.evaluate(() => document.body.innerText);
    out.request_address = requestAddress(visited);
    step('back at the form after signing in again');
  },

  // The Hub's home page with the cookies of the earlier parts.
  async visit(context, page, out, step) {
    await page.goto(`${input.hub}/`);
    out.landed_url = page.url();
    out.landed_text = await page.evaluate(() => document.body.innerText);
    out.cookies = await cookies(context);
    step('opened the Hub');
  },
};

// The base64 SHA-256 of the certificate's public key, as Chromium takes it.
function spki(file) {
  const key = new crypto.X509Certificate(fs.readFileSync(file)).publicKey;
  return crypto.createHash('sha256').update(key.export({ type: 'spki', format: 'der' }))
    .digest('base64');
}

// Chromium-only switch; the other browsers ignore extraArgs.
const extraArgs = [`--ignore-certificate-errors-spki-list=${spki(input.cert)}`];

run(['idp.test'], async (browser, out, step) => {
  out.keycloak_forms = [];
  const context = await newContext(browser);
  const page = await context.newPage();
  watchConsole(page, out);
  page.on('response', (r) => {
    if (r.url().startsWith(input.hub) && r.status() >= 500) {
      out.console_errors.push(`${r.status()} ${r.url()}`);
    }
  });
  try {
    await parts[input.part](context, page, out, step);
  } finally {
    // The context stays open: on a failure, its pages are reported.
    if (input.state_out) {
      await context.storageState({ path: input.state_out });
    }
  }
}, extraArgs);
