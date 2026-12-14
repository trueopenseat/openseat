// Drives a headless Chromium through `content.mode = "host"` over TLS:
// the content session made with the "Continue" button of the Hub's
// hand-over page, spaces and an alias under their prefix, and the attack
// that page exists to stop. See e2e_browser_host_mode.rs, which decides
// from what this prints.
//
// The Hub's certificate is the test's own, so the browser is told to
// accept certificate errors (`ignoreHTTPSErrors`). The pages are still
// served over TLS, so the browser treats them as secure and keeps
// `Secure` and `__Host-` cookies.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   part       "viewer" or "attack"
//   hub        the Hub's origin, e.g. "https://localhost:4567"
//   content    the content host's origin, e.g. "https://content.test:4567"
//   kit        the path of a private space of the per-user fixture, "/s/kit/"
//   user, password   the viewer
//   viewer part: shiny (path of a private Shiny space), alias (an alias
//              of kit, "/shop/"), streamlit (optional, path of a private
//              Streamlit space)
//   attack part: api (path of a space whose page plays the publisher's
//              page)
//   hosts      the names to resolve to 127.0.0.1
'use strict';

const { run, watchConsole, cookies } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);
const CALLBACK = input.content + '/.openseat/callback';

async function newContext(browser) {
  const context = await browser.newContext({ ignoreHTTPSErrors: true });
  context.setDefaultTimeout(45000);
  return context;
}

// Records every request of `page` to the callback, with the `Origin` the
// browser sent.
function watchCallbacks(page, into) {
  page.on('request', (r) => {
    if (r.url() === CALLBACK) {
      const seen = { method: r.method(), body_has_code: (r.postData() || '').includes('code=') };
      into.push(seen);
      r.headerValue('origin').then((origin) => { seen.origin = origin; });
    }
  });
}

// From the page of a space without a session: the Hub's sign-in page,
// the hand-over page, its button, and back. Returns what was seen.
async function signInThroughContinue(page, asked) {
  const seen = {};
  await page.goto(asked);
  seen.sign_in_url = page.url();
  await page.fill('#username', input.user);
  await page.fill('#password', input.password);
  await page.click('button[type=submit]');
  const button = page.getByRole('button', { name: 'Continue' });
  await button.waitFor();
  seen.handover_url = page.url();
  seen.handover_form_action = await page.locator('form').first().getAttribute('action');
  await button.click();
  await page.waitForURL(asked);
  seen.landed_url = page.url();
  seen.landed_text = await page.evaluate(() => document.body.innerText);
  return seen;
}

async function viewer(browser, out, step) {
  const context = await newContext(browser);
  const page = await context.newPage();
  watchConsole(page, out);
  out.callbacks = [];
  watchCallbacks(page, out.callbacks);

  out.flow = await signInThroughContinue(page, input.content + input.kit + '?from=browser');
  step('signed in with the Continue button and landed on the space');
  out.cookies_after_sign_in = await cookies(context);
  out.script_visible_cookies = await page.evaluate(() => document.cookie);

  // The application sets cookies of its own, and redirects by a path of
  // its own.
  await page.goto(input.content + input.kit + 'cookie');
  out.kit_cookie_text = await page.evaluate(() => document.body.innerText);
  out.script_visible_cookies_after_app = await page.evaluate(() => document.cookie);
  await page.goto(input.content + input.kit + 'go');
  out.redirect_landed_url = page.url();
  step('the application set its cookies and redirected');

  // Shiny: its own files and its WebSocket under the prefix.
  const shiny = await context.newPage();
  watchConsole(shiny, out);
  const files = [];
  shiny.on('response', (response) => {
    if (response.url().startsWith(input.content)) {
      files.push({ url: response.url(), status: response.status() });
    }
  });
  const sockets = [];
  shiny.on('websocket', (ws) => {
    const seen = { url: ws.url(), received: 0, sent: 0 };
    sockets.push(seen);
    ws.on('framereceived', () => { seen.received += 1; });
    ws.on('framesent', () => { seen.sent += 1; });
  });
  await shiny.goto(input.content + input.shiny);
  out.shiny_url = shiny.url();
  await shiny.locator('#answer').filter({ hasText: 'computed:42' }).waitFor();
  await shiny.fill('#n', '3');
  await shiny.locator('#answer').filter({ hasText: 'computed:21' }).waitFor();
  out.shiny_answer = await shiny.locator('#answer').innerText();
  out.shiny_files = files;
  out.shiny_websockets = sockets;
  step('Shiny computed over its WebSocket');

  if (input.streamlit) {
    const streamlit = await context.newPage();
    watchConsole(streamlit, out);
    const urls = [];
    streamlit.on('websocket', (ws) => urls.push(ws.url()));
    await streamlit.goto(input.content + input.streamlit);
    await streamlit.getByText('streamlit fixture is serving').waitFor();
    out.streamlit_url = streamlit.url();
    out.streamlit_websockets = urls;
    step('the Streamlit page was drawn');
  }
  out.cookies_after_spaces = await cookies(context);
  await context.close();

  // An alias, in a browser that has no session yet.
  const other = await newContext(browser);
  const aliasPage = await other.newPage();
  watchConsole(aliasPage, out);
  out.alias_callbacks = [];
  watchCallbacks(aliasPage, out.alias_callbacks);
  out.alias_flow = await signInThroughContinue(aliasPage, input.content + input.alias);
  await aliasPage.goto(input.content + input.alias + 'cookie');
  out.alias_cookie_text = await aliasPage.evaluate(() => document.body.innerText);
  await aliasPage.goto(input.content + input.alias + 'go');
  out.alias_redirect_landed_url = aliasPage.url();
  out.alias_cookies = await cookies(other);
  step('the alias worked the same way');
  await other.close();
}

async function attack(browser, out, step) {
  const context = await newContext(browser);
  const page = await context.newPage();
  watchConsole(page, out);

  // The viewer opens a page of the publisher's space, signing in on the
  // way; the browser now has a session at the Hub and on the content host.
  out.viewer_flow = await signInThroughContinue(page, input.content + input.api);
  const sessionValue = async () => {
    const found = (await context.cookies()).find((c) => c.name === '__Host-openseat_content');
    return found ? found.value : null;
  };
  const before = await sessionValue();
  out.viewer_has_content_session = before !== null;
  step('the viewer opened the publisher\'s page');

  // The publisher, in a browser of their own, starts a flow for a space
  // the viewer may open, and keeps its address at the Hub.
  const outside = await newContext(browser);
  const publisher = await outside.newPage();
  let authorize = null;
  publisher.on('response', (response) => {
    if (response.url() === input.content + input.kit) {
      out.publisher_flow_status = response.status();
      authorize = response.headers().location;
    }
  });
  await publisher.goto(input.content + input.kit);
  out.publisher_authorize = authorize;
  await outside.close();

  // The script of the publisher's page tries to get the code the Hub
  // issues for the viewer in that flow.
  out.publisher_page_url = page.url();
  const popupOpened = context.waitForEvent('page');
  out.reads = await page.evaluate(async (address) => {
    const results = {};
    const attempt = async (name, body) => {
      try {
        results[name] = { read: true, got: await body() };
      } catch (error) {
        results[name] = { read: false, error: `${error.name}: ${error.message}` };
      }
    };
    const sleep = (ms) => new Promise((resolve) => { setTimeout(resolve, ms); });
    const frame = (src) => new Promise((resolve) => {
      const element = document.createElement('iframe');
      element.onload = () => resolve(element);
      element.onerror = () => resolve(element);
      element.src = src;
      document.body.appendChild(element);
      setTimeout(() => resolve(element), 5000);
    });

    // The control: the page reads its own space.
    await attempt('own_space', async () => (await fetch('./')).status === 200);

    // A window of the hand-over page, kept by the opener.
    const opened = window.open(address, 'handover');
    await sleep(4000);
    results.opener_sees_closed = opened === null ? null : opened.closed;
    // Chromium throws when the window was cut off from its opener; Firefox
    // answers with an empty string, which reveals nothing: that is a refusal
    // too (the window is closed to its opener, `opener_sees_closed`).
    const nothing = (value) => {
      if (value === '') {
        throw new Error('empty: nothing can be read from the window');
      }
      return value;
    };
    await attempt('window_location', async () => nothing(opened.location.href));
    await attempt('window_document', async () => nothing(opened.document.body.innerHTML));
    await attempt('fetch_handover', async () =>
      (await fetch(address, { credentials: 'include' })).text());
    await attempt('fetch_handover_no_cors', async () => {
      const response = await fetch(address, { mode: 'no-cors', credentials: 'include' });
      const text = await response.text();
      if (response.type === 'opaque' && text === '') {
        throw new Error('opaque response: nothing can be read from it');
      }
      return text;
    });
    await attempt('frame_handover', async () => {
      const element = await frame(address);
      return element.contentWindow.document.body.innerHTML;
    });
    return results;
  }, authorize);
  step('the page of the space tried to read the hand-over page');

  // The window the page opened: the Hub's hand-over page, with a code
  // for the viewer in its form.
  const popup = await popupOpened;
  await popup.getByRole('button', { name: 'Continue' }).waitFor();
  out.popup_url = popup.url();
  out.frame_urls = page.frames().map((f) => f.url());

  // Suppose the publisher had the code all the same: the test reads it,
  // as the page could not, and the page posts it to the callback. The
  // browser states the content host's origin with that form.
  const code = await popup.locator('input[name=code]').getAttribute('value');
  const state = await popup.locator('input[name=state]').getAttribute('value');
  out.popup_has_code = Boolean(code) && Boolean(state);
  out.forged_callbacks = [];
  watchCallbacks(page, out.forged_callbacks);
  await page.evaluate(({ action, code, state }) => {
    const form = document.createElement('form');
    form.method = 'post';
    form.action = action;
    for (const [name, value] of [['code', code], ['state', state]]) {
      const field = document.createElement('input');
      field.type = 'hidden';
      field.name = name;
      field.value = value;
      form.appendChild(field);
    }
    document.body.appendChild(form);
    form.submit();
  }, { action: CALLBACK, code, state });
  await page.waitForURL(input.content + '/.openseat/refused');
  out.forged_landed_url = page.url();
  out.forged_text = await page.evaluate(() => document.body.innerText);
  out.session_unchanged_after_forged = (await sessionValue()) === before;
  step('the form from the content host was refused');

  // The viewer's own button: the code is used up.
  await popup.getByRole('button', { name: 'Continue' }).click();
  await popup.waitForURL(input.content + '/.openseat/refused');
  out.popup_after_continue_url = popup.url();
  out.session_unchanged_at_end = (await sessionValue()) === before;
  step('the used code was refused on the Hub\'s own page too');
  await context.close();
}

run(input.hosts, async (browser, out, step) => {
  if (input.part === 'viewer') {
    await viewer(browser, out, step);
  } else {
    await attack(browser, out, step);
  }
});
