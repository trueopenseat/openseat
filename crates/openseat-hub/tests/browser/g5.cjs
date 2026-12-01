// Drives a headless Chromium through the checks of acceptance test G-5
// that need a real browser. It only observes: every result goes to
// standard output as one JSON object, and the Rust test decides.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   mode      "subdomain" or "same-origin"
//   hub       the Hub's origin, e.g. "http://localhost:4567"
//   shiny     the address of the private Shiny space, ending in "/"
//   api       (subdomain only) the address of the private FastAPI space
//   streamlit (optional) the address of a private Streamlit space
//   user, password, hosts (the names to resolve to 127.0.0.1)
'use strict';

const { chromium } = require('playwright');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);
const out = { steps: [] };
const step = (name) => out.steps.push(name);

async function launch() {
  // No name of the test resolves; all of them are this machine. A proxy
  // named by the environment must not be asked for them: Chromium sends
  // WebSockets to such a proxy even when it is told to use none, so the
  // variables are kept from it as well.
  const rules = input.hosts.map((h) => `MAP ${h} 127.0.0.1`).join(', ');
  const args = [`--host-resolver-rules=${rules}`, '--no-proxy-server'];
  const env = Object.fromEntries(Object.entries(process.env)
    .filter(([name]) => !/^(https?|all)_proxy$/i.test(name)));
  try {
    return await chromium.launch({ args, env });
  } catch (error) {
    // Chromium refuses its sandbox when it runs as root.
    out.launched_without_sandbox = String(error).split('\n')[0];
    return await chromium.launch({ args: [...args, '--no-sandbox'], env });
  }
}

// Visits the Shiny space without a session, signs in on the Hub's page,
// and watches the application compute over its WebSocket.
async function contentSessionFlow(context) {
  const page = await context.newPage();
  // What the browser itself objects to, such as a navigation that a
  // content security policy stops, is said on the console only.
  out.console_errors = [];
  page.on('console', (message) => {
    if (message.type() === 'error') {
      out.console_errors.push(message.text());
    }
  });
  const sockets = [];
  page.on('websocket', (ws) => {
    const seen = { url: ws.url(), received: 0, sent: 0 };
    sockets.push(seen);
    ws.on('framereceived', () => { seen.received += 1; });
    ws.on('framesent', () => { seen.sent += 1; });
  });
  const asked = input.shiny + '?from=browser';
  await page.goto(asked);
  step('asked for the space');
  out.sign_in_url = page.url();
  out.sign_in_has_form = (await page.locator('#username').count()) === 1;
  out.content_before_sign_in = (await page.locator('#answer').count()) > 0;

  // A wrong password leaves the browser on the Hub's page.
  await page.fill('#username', input.user);
  await page.fill('#password', 'not the password');
  await page.click('button[type=submit]');
  // The page that says so is a new page; only then is the form filled
  // again, or the text would go into the page that is being replaced.
  await page.getByText('The user name or password is wrong').waitFor();
  out.after_wrong_password_url = page.url();
  step('tried a wrong password');

  await page.fill('#username', input.user);
  await page.fill('#password', input.password);
  await page.click('button[type=submit]');
  await page.waitForURL(asked);
  out.landed_url = page.url();
  step('signed in and landed');

  await page.locator('#answer').filter({ hasText: 'computed:42' }).waitFor();
  out.first_answer = await page.locator('#answer').innerText();
  await page.fill('#n', '3');
  await page.locator('#answer').filter({ hasText: 'computed:21' }).waitFor();
  out.second_answer = await page.locator('#answer').innerText();
  out.websockets = sockets;
  step('the application computed over its WebSocket');

  // The cookies as the browser holds them, and what a script can see.
  out.cookies = (await context.cookies()).map((c) => ({
    name: c.name, domain: c.domain, path: c.path, httpOnly: c.httpOnly,
  }));
  out.script_visible_cookies = await page.evaluate(() => document.cookie);
  return page;
}

// From a page of the FastAPI space, tries to read the Shiny space and
// the Hub in every way a script has.
async function crossOriginReads(context) {
  const page = await context.newPage();
  await page.goto(input.api);
  out.api_page_url = page.url();
  out.api_page_text = await page.evaluate(() => document.body.innerText);
  step('opened the second space with the same sign-in');

  out.reads = await page.evaluate(async ({ shiny, hub }) => {
    const results = {};
    const attempt = async (name, run) => {
      try {
        results[name] = { read: true, got: await run() };
      } catch (error) {
        results[name] = { read: false, error: `${error.name}: ${error.message}` };
      }
    };
    const frame = (src) => new Promise((resolve) => {
      const element = document.createElement('iframe');
      element.onload = () => resolve(element);
      element.onerror = () => resolve(element);
      element.src = src;
      document.body.appendChild(element);
      setTimeout(() => resolve(element), 5000);
    });

    // The control: the page can read its own space.
    await attempt('own_space', async () =>
      (await (await fetch('/headers', { credentials: 'include' })).json()).headers.length > 0);

    await attempt('fetch_other_space', async () =>
      (await fetch(shiny, { credentials: 'include' })).text());
    await attempt('fetch_other_space_no_cors', async () => {
      const response = await fetch(shiny, { mode: 'no-cors', credentials: 'include' });
      const text = await response.text();
      if (response.type === 'opaque' && response.status === 0 && text === '') {
        throw new Error('opaque response: nothing can be read from it');
      }
      return text;
    });
    await attempt('xhr_other_space', () => new Promise((resolve, reject) => {
      const xhr = new XMLHttpRequest();
      xhr.withCredentials = true;
      xhr.onload = () => resolve(xhr.responseText);
      xhr.onerror = () => reject(new Error('the request was blocked'));
      xhr.open('GET', shiny);
      xhr.send();
    }));
    await attempt('frame_other_space', async () => {
      const element = await frame(shiny);
      return element.contentWindow.document.body.innerHTML;
    });

    await attempt('fetch_hub_api', async () =>
      (await fetch(hub + '/api/v1/meta')).text());
    await attempt('fetch_hub_page', async () =>
      (await fetch(hub + '/auth/signin', { credentials: 'include' })).text());
    await attempt('frame_hub_page', async () => {
      const element = await frame(hub + '/auth/signin');
      return element.contentWindow.document.body.innerHTML;
    });

    // A WebSocket to the other space carries this page's origin.
    await attempt('websocket_other_space', () => new Promise((resolve, reject) => {
      const ws = new WebSocket(shiny.replace(/^http/, 'ws') + 'websocket/');
      ws.onopen = () => resolve('opened');
      ws.onerror = () => reject(new Error('the connection was refused'));
      setTimeout(() => reject(new Error('no answer')), 5000);
    }));

    // A state-changing request to the Hub with the viewer's cookies.
    await attempt('post_hub_sign_out', async () => {
      const response = await fetch(hub + '/auth/signout', {
        method: 'POST', mode: 'no-cors', credentials: 'include',
      });
      if (response.type === 'opaque') {
        throw new Error('opaque response');
      }
      return response.status;
    });
    return results;
  }, { shiny: input.shiny, hub: input.hub });
  step('tried to read across origins');

  // The sign-out a space's page sent must not have signed the viewer out:
  // the Hub still shows its signed-in page.
  const hubPage = await context.newPage();
  await hubPage.goto(input.hub + '/');
  out.hub_page_after_cross_site_post = await hubPage.evaluate(() => document.body.innerText);
}

// Opens the Streamlit space with the sign-in the browser already has.
// Its page is drawn by a script from what arrives over a WebSocket, so
// the text is there only if both found their way under the address.
async function streamlitPage(context) {
  const page = await context.newPage();
  const sockets = [];
  page.on('websocket', (ws) => sockets.push(ws.url()));
  await page.goto(input.streamlit);
  await page.getByText('streamlit fixture is serving').waitFor();
  out.streamlit_url = page.url();
  out.streamlit_websockets = sockets;
  step('the Streamlit page was drawn');
}

(async () => {
  const browser = await launch();
  try {
    out.browser = browser.version();
    const context = await browser.newContext();
    context.setDefaultTimeout(45000);
    await contentSessionFlow(context);
    if (input.mode === 'subdomain') {
      await crossOriginReads(context);
    }
    if (input.streamlit) {
      await streamlitPage(context);
    }
    out.ok = true;
  } catch (error) {
    out.ok = false;
    out.error = String(error && error.stack ? error.stack : error);
    // Where each page was when it went wrong, for the test's message.
    out.pages = [];
    for (const context of browser.contexts()) {
      for (const page of context.pages()) {
        const text = await page.evaluate(() => document.body.innerText).catch(() => '');
        out.pages.push({ url: page.url(), text: text.slice(0, 600) });
      }
    }
  } finally {
    await browser.close();
  }
  process.stdout.write(JSON.stringify(out));
  process.exit(out.ok ? 0 : 1);
})();
