// Drives a headless Chromium through the Galaxies screens: the list, a
// galaxy's page with its spaces, members and events, and the reviews that
// change them. One part of the script for each test in
// e2e_dashboard_browser.rs, which decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   part            which part to run
//   hub, dashboard  the origins
//   cookies         the session cookies by name
//   password        everyone's password
//   tokens          a token of the API by name
'use strict';

const http = require('node:http');
const { run, watchConsole, enter } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

run([], async (browser, out, step) => {
  out.posts = [];
  const open = async (who, width = 1100) => {
    const context = await browser.newContext({ viewport: { width, height: 900 } });
    context.setDefaultTimeout(20000);
    const cookie = input.cookies[who];
    const eq = cookie.indexOf('=');
    await context.addCookies([{ name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub }]);
    const page = await context.newPage();
    watchConsole(page, out);
    page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
    page.on('request', (r) => {
      if (r.url().includes('/api/') && !['GET', 'OPTIONS'].includes(r.method())) out.posts.push(r.method() + ' ' + new URL(r.url()).pathname);
    });
    return page;
  };
  // The frame is drawn once the sign-in has returned; a screen that is about to
  // go has the mark that `go` left on it.
  const settled = (page) => page.waitForFunction(() => document.querySelector('#top nav') !== null && document.querySelector('#view h1') !== null && document.querySelector('#view [aria-busy], #view [data-old]') === null);
  const go = async (page, hash) => {
    await page.evaluate(() => document.querySelector('#view > *')?.setAttribute('data-old', ''));
    await enter(page, input.dashboard + '/' + hash);
    // The address is put back once the sign-in has returned.
    await page.waitForFunction((h) => window.location.hash === h, hash);
    await settled(page);
  };
  const view = (page) => page.evaluate(() => document.getElementById('view').innerText);
  const rows = (page) => page.evaluate(() => Array.from(document.querySelectorAll('#view tbody tr')).map((r) => Array.from(r.cells).map((c) => c.innerText)));
  const controls = (page) => page.evaluate(() => Array.from(document.querySelectorAll('#view button, #view summary')).filter((b) => b.checkVisibility()).map((b) => b.getAttribute('aria-label') || b.innerText).filter((name) => name !== ''));
  const parts = (page) => page.locator('nav[aria-label="Parts of the galaxy"] a').allInnerTexts();
  const form = (page, title) => page.locator('#view details').filter({ has: page.locator('summary', { hasText: title }) });
  const review = (where) => where.getByRole('button', { name: 'Review the change' }).click();
  // A strong review on the Hub's own page: the password and the name typed.
  const agree = async (page, key, name) => {
    await page.waitForURL(/\/auth\/review\//);
    out[key] = await page.evaluate(() => document.body.innerText);
    await page.locator('input[name=password]').fill(input.password);
    await page.locator('input[name=confirm]').fill(name);
    await page.getByRole('button', { name: 'Make these changes' }).click();
    await page.waitForURL(input.dashboard + '/**');
    await page.getByText('The change was made.').waitFor();
    await settled(page);
    out[key + '_back'] = new URL(page.url()).hash;
  };
  const overflow = (page) => page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
  const MEMBERS = '#/galaxies/analytics/members';

  const REAL_VOLUMES = '#/galaxies/analytics/volumes';
  const makeModels = async (page) => {
    const make = form(page, 'Make a volume');
    await make.locator('summary').click();
    await page.locator('#new-volume-name').fill('models');
    await page.locator('#new-volume-limit').fill('0.0625');
    await page.locator('#new-volume-kind-process').check();
    await review(make);
    return make;
  };
  // Agrees to a review that the Hub then refuses, and goes back by its link.
  const refusedThere = async (page, key, name) => {
    await page.waitForURL(/\/auth\/review\//);
    await page.locator('input[name=password]').fill(input.password);
    await page.locator('input[name=confirm]').fill(name);
    await page.getByRole('button', { name: 'Make these changes' }).click();
    const back = page.getByRole('link', { name: 'Back to the dashboard' });
    await back.waitFor();
    out[key] = await page.evaluate(() => document.body.innerText);
    await back.click();
    await page.waitForURL(input.dashboard + '/**');
    await page.locator('#note p').first().waitFor();
    await settled(page);
    out[key + '_note'] = await page.locator('#note').innerText();
  };
  // Another person's change of the volume `models`, by the API.
  const changeQuota = (quota) => new Promise((done, failed) => {
    const { host, port } = new URL(input.hub);
    const ask = (method, revision, body, then) => {
      const headers = { host, authorization: 'Bearer ' + input.tokens.gown, 'content-type': 'application/json', 'if-match': String(revision) };
      const sent = http.request({ host: '127.0.0.1', port, method, path: '/api/v1/galaxies/analytics/volumes/models', headers }, (answer) => {
        let text = '';
        answer.on('data', (part) => { text += part; });
        answer.on('end', () => then(answer.statusCode, text));
      });
      sent.on('error', failed);
      sent.end(body);
    };
    ask('GET', 0, undefined, (_, text) => ask('PATCH', JSON.parse(text).revision, JSON.stringify({ quota }), done));
  });

  const PARTS = {
    // An admin of the galaxy adds, changes and removes a member, offers a space
    // and moves one in; the person it is offered to accepts it.
    async changes() {
      const page = await open('gadm');
      await go(page, MEMBERS);
      out.parts = await parts(page);
      out.controls = await controls(page);
      out.members = await rows(page);
      out.view = await view(page);
      let add = form(page, 'Add a member');
      await add.locator('summary').click();
      out.owner_choice = await page.locator('[id="new-member-owner"]').evaluate((e) => [e.disabled, document.getElementById(e.getAttribute('aria-describedby')).innerText]);
      out.choices = await page.locator('#view input[name=new-member]').evaluateAll((all) => all.map((e) => e.id.slice('new-member-'.length)));
      // Without a role nothing is asked: a review without one takes a member out.
      await page.locator('#new-member-name').fill('newbie');
      const before = out.posts.length;
      await review(add);
      await add.getByText('Choose a role.').waitFor();
      out.asked_without_a_role = out.posts.slice(before);
      await page.locator('#new-member-member').check();
      await review(add);
      await agree(page, 'add_review', 'analytics');
      out.members_added = await rows(page);
      step('a member is added');

      await page.getByRole('button', { name: 'Change the role of newbie', exact: true }).click();
      await page.locator('#role-publisher').check();
      await page.getByRole('button', { name: 'Review the role', exact: true }).click();
      await agree(page, 'role_review', 'analytics');
      out.members_changed = await rows(page);
      await page.getByRole('button', { name: 'Remove newbie', exact: true }).click();
      await agree(page, 'remove_review', 'analytics');
      out.members_removed = await rows(page);
      step('a member gets another role and is removed');

      await go(page, '#/galaxies/analytics');
      await page.getByRole('button', { name: 'Offer board to a person', exact: true }).click();
      out.offer_focus = await page.evaluate(() => document.activeElement.innerText);
      await page.locator('#offer-to').fill('lone');
      await page.getByRole('button', { name: 'Review the offer', exact: true }).click();
      await agree(page, 'offer_review', 'board');
      out.offer_view = await view(page);
      out.offers_made = await page.locator('#view li', { hasText: 'Offered to' }).allInnerTexts();
      step('a space is offered');

      await go(page, '#/galaxies/analytics/events');
      await page.locator('#view tbody tr').first().waitFor();
      out.events = await rows(page);

      const lone = await open('lone');
      await go(lone, '#/galaxies');
      out.lone_list = await view(lone);
      await lone.getByRole('button', { name: 'Review accepting it: board', exact: true }).click();
      await agree(lone, 'accept_review', 'board');
      out.lone_after = await view(lone);
      step('the offer is accepted');

      const pub = await open('gpub');
      await go(pub, '#/galaxies/analytics');
      out.gpub_controls = await controls(pub);
      const move = form(pub, 'Move a space of yours');
      await move.locator('summary').click();
      await pub.locator('#move-space').fill('mine');
      await review(move);
      await agree(pub, 'move_review', 'mine');
      out.move_view = await view(pub);
      step('a space is moved in');
    },

    // A member who may only read, and an account in no galaxy.
    async readers() {
      const page = await open('gmem');
      await go(page, '#/galaxies');
      out.list = await view(page);
      out.list_title = await page.title();
      out.current = await page.locator('#top a[aria-current]').innerText();
      await page.getByRole('link', { name: 'Analytics', exact: true }).click();
      await page.getByRole('heading', { name: 'Analytics', level: 1 }).waitFor();
      await settled(page);
      out.focus = await page.evaluate(() => document.activeElement.tagName);
      out.title = await page.title();
      out.spaces = await view(page);
      out.controls = await controls(page);
      out.parts = await parts(page);
      await go(page, MEMBERS);
      out.members = await view(page);
      out.members_controls = await controls(page);
      out.roles = await page.locator('#view dl dt').allInnerTexts();
      // The events are not this person's: the address shows the first part.
      await go(page, '#/galaxies/analytics/events');
      out.events_heading = await page.locator('#view h2').first().innerText();
      step('a member reads');

      const lone = await open('lone');
      await go(lone, '#/galaxies');
      out.lone = await lone.locator('#view .empty').innerText();
      await go(lone, '#/galaxies/analytics');
      out.closed = await view(lone);
      await go(lone, '#/galaxies/not-there');
      out.absent = await view(lone);
      step('an account in no galaxy');
    },

    // An administrator who signed in long ago.
    async fresh() {
      const page = await open('admin');
      // The roles come last: until then the list says that it is not complete.
      await page.route((url) => url.pathname.startsWith('/api/v1/roles'), async (route) => {
        await new Promise((done) => setTimeout(done, 700));
        await route.continue();
      });
      await go(page, '#/galaxies');
      out.stale_list = await view(page);
      await go(page, '#/galaxies/analytics');
      out.stale = await view(page);
      await page.getByRole('button', { name: 'Sign in again', exact: true }).click();
      await page.waitForURL(/\/auth\/dashboard\/fresh/);
      await page.locator('input[name=password]').fill(input.password);
      await page.getByRole('button', { name: 'Sign in again', exact: true }).click();
      await page.waitForURL(input.dashboard + '/**');
      await page.getByRole('heading', { name: 'Analytics', level: 1 }).waitFor();
      await settled(page);
      out.back = new URL(page.url()).hash;
      out.view = await view(page);
      const limits = form(page, 'Change the limits');
      await limits.locator('summary').click();
      out.limits = await limits.locator('input').evaluateAll((all) => all.map((e) => e.value));
      await review(limits);
      await limits.getByText('Change one of the limits.').waitFor();
      await page.locator('#limit-spaces').fill('many');
      await review(limits);
      await limits.getByText('A limit is a number').waitFor();
      await page.locator('#limit-spaces').fill('7');
      await review(limits);
      await agree(page, 'limits_review', 'analytics');
      out.limits_view = await view(page);
      await go(page, '#/galaxies');
      out.fresh_list = await view(page);
      step('an administrator signs in again and changes a limit');
    },

    // A member is added with the keyboard alone.
    async keyboard() {
      const page = await open('gadm');
      await go(page, '#/galaxies');
      // Tab until the control with this name has the keyboard. Every stop must
      // be seen: it has an outline or a frame of its own.
      const reach = async (name) => {
        for (let i = 0; i < 80; i += 1) {
          await page.keyboard.press('Tab');
          const at = await page.evaluate(() => {
            const e = document.activeElement;
            const label = e.labels && e.labels[0] ? e.labels[0].innerText.split('\n')[0] : '';
            return { name: (e.getAttribute('aria-label') || label || e.innerText).trim(), seen: getComputedStyle(e).outlineStyle !== 'none' };
          });
          if (!at.seen) out.unseen = (out.unseen || []).concat(at.name);
          if (at.name === name) return;
        }
        throw new Error('Tab does not reach ' + name);
      };
      await reach('Analytics');
      await page.keyboard.press('Enter');
      await page.getByRole('heading', { name: 'Analytics', level: 1 }).waitFor();
      await settled(page);
      await reach('Members');
      await page.keyboard.press('Enter');
      await page.locator('#new-member-member').waitFor({ state: 'attached' });
      await settled(page);
      await reach('Add a member');
      await page.keyboard.press('Enter');
      await reach('User or group name');
      await page.keyboard.type('newbie');
      await reach('It is a group');
      // The roles are one stop; the arrows choose among them.
      await page.keyboard.press('Tab');
      await page.keyboard.press('Space');
      for (let i = 0; i < 5 && !(await page.locator('#new-member-member').isChecked()); i += 1) await page.keyboard.press('ArrowDown');
      out.chosen = await page.locator('#new-member-member').isChecked();
      await reach('Review the change: Add a member');
      await page.keyboard.press('Enter');
      await page.waitForURL(/\/auth\/review\//);
      out.review = await page.evaluate(() => document.body.innerText);
      step('the review is reached by keyboard');
    },

    // Foreign text, a long list, narrow screens.
    async texts() {
      const page = await open('gadm');
      await go(page, '#/galaxies');
      out.first = await page.locator('#view a.nm-link').count();
      await page.getByRole('button', { name: 'Load more', exact: true }).click();
      await page.waitForFunction((n) => document.querySelectorAll('#view a.nm-link').length > n, out.first);
      out.all = await page.locator('#view a.nm-link').count();
      out.more_hidden = await page.getByRole('button', { name: 'Load more', exact: true }).count();
      out.list = await view(page);
      await go(page, '#/galaxies/finance');
      out.heading = await page.locator('#view h1').innerText();
      out.view = await view(page);
      out.pwned = await page.evaluate(() => String(window.__pwned));
      out.elements = await page.locator('#view img, #view script').count();
      out.overflow = {};
      const narrow = await open('gadm', 320);
      for (const hash of ['#/galaxies', '#/galaxies/finance', '#/galaxies/finance/members', '#/galaxies/finance/events', '#/galaxies/analytics']) {
        await go(narrow, hash);
        for (const summary of await narrow.locator('#view summary').all()) await summary.click();
        out.overflow[hash] = await overflow(narrow);
      }
      // On a phone nothing of a member or an event waits beside the screen, nor
      // a link of the bar at the top.
      const phone = await open('gadm', 360);
      out.beside = {};
      for (const hash of ['#/galaxies/analytics/members', '#/galaxies/analytics/events']) {
        await go(phone, hash);
        await phone.locator('#view tbody tr').first().waitFor();
        out.beside[hash] = await phone.evaluate(() => Array.from(document.querySelectorAll('#view .scroll, #view td, #view td button, #top a')).filter((e) => e.scrollWidth > e.clientWidth + 1 && e.matches('.scroll') || e.getBoundingClientRect().right > window.innerWidth).map((e) => e.className + ' ' + e.innerText));
      }
      // The bar has more for an administrator: all of it is on the screen.
      out.bar = {};
      for (const width of [320, 360]) {
        const admin = await open('admin', width);
        await go(admin, '#/spaces');
        out.bar[width] = await admin.evaluate(() => {
          const links = Array.from(document.querySelectorAll('#top a:not(.skip)'));
          return { links: links.length, cut: links.filter((e) => { const r = e.getBoundingClientRect(); return r.left < 0 || r.right > window.innerWidth || r.height < 24 || r.width < 24; }).map((e) => e.getAttribute('aria-label') || e.innerText), high: document.getElementById('top').getBoundingClientRect().height };
        });
      }
      step('foreign text and narrow screens');
    },

    // A galaxy's space: who may use it and why, and the rules that this screen
    // changes while somebody else changes them too.
    async access() {
      const AT = '#/spaces/ingest/access';
      const api = async (method, path, body, revision, who = 'gown') => {
        const answer = await fetch(input.hub + '/api/v1' + path, {
          method,
          headers: { authorization: 'Bearer ' + input.tokens[who], 'content-type': 'application/json', ...(revision ? { 'if-match': String(revision) } : {}) },
          body: body && JSON.stringify(body),
        });
        if (!answer.ok) throw new Error(method + ' ' + path + ': ' + (await answer.text()));
        const said = await answer.text();
        return said === '' ? null : JSON.parse(said);
      };
      const lone = await open('lone');
      await go(lone, AT);
      out.outside = await rows(lone);
      out.outside_view = await view(lone);
      await go(lone, '#/spaces/ingest');
      out.outside_page = await view(lone);
      out.outside_links = await lone.locator('#tab a[href*="galaxies"]').count();
      step('an owner by a rule, who is no member');

      const page = await open('gown');
      await go(page, '#/spaces/ingest');
      out.page = await view(page);
      out.link = await page.locator('#tab a[href*="galaxies"]').evaluateAll((all) => all.map((e) => [e.innerText, new URL(e.href).hash]));
      await go(page, AT);
      out.sources = await rows(page);
      out.sources_view = await view(page);
      // Somebody gives a rule after the page was drawn.
      const now = await api('GET', '/spaces/ingest/access');
      await api('PUT', '/spaces/ingest/access', { visibility: now.visibility, rules: [...now.rules, { principal_kind: 'user', principal: 'newbie', role: 'viewer' }] }, now.revision);
      const away = page.getByRole('button', { name: 'Take away the rule of lone', exact: true });
      await away.click();
      await page.getByText('Somebody changed this space').waitFor();
      out.conflict = { at: page.url().startsWith(input.dashboard), rows: await rows(page), focus: await page.evaluate(() => document.activeElement.innerText), after: await api('GET', '/spaces/ingest/access') };
      await away.click();
      await agree(page, 'away_review', 'ingest');
      out.after = await api('GET', '/spaces/ingest/access');
      step('a rule is taken away, and the others stay');

      // A role for who has a rule by the galaxy would end that rule.
      await page.getByText('Give a user or a group a role', { exact: true }).click();
      await page.locator('#access-who').fill('gpub');
      await page.locator('#access-role-viewer').check();
      const before = out.posts.length;
      await page.getByRole('button', { name: 'Review the rule', exact: true }).click();
      await page.getByText('Take that rule away first').waitFor();
      out.asked = out.posts.slice(before);
      await page.getByRole('button', { name: 'Take away the rule of gpub', exact: true }).click();
      await agree(page, 'bound_review', 'ingest');
      out.end = await api('GET', '/spaces/ingest/access');
      step('the rule by the galaxy ends when it is taken away');

      // The maker is no member any more.
      const maker = (await api('GET', '/galaxies/analytics/members')).find((m) => m.name === 'gpub');
      await api('DELETE', '/galaxies/analytics/members/user/gpub', null, maker.revision);
      await go(page, '#/spaces/left/access');
      out.asleep = await rows(page);
      // A source that a newer Hub knows and this page does not.
      await page.route(input.hub + '/api/v1/spaces/left/access', async (route) => {
        const real = await route.fetch();
        const access = await real.json();
        access.sources.push({ source: 'moon', space_role: 'viewer' });
        out.moon = true;
        return route.fulfill({ response: real, json: access });
      });
      await go(page, '#/spaces/ingest/access');
      await go(page, '#/spaces/left/access');
      out.newer = await rows(page);
      step('a rule of somebody who left');

      // An account is disabled, and the space is public.
      const lone_now = await api('GET', '/users/lone', undefined, undefined, 'admin');
      await api('PATCH', '/users/lone', { disabled: true }, lone_now.revision, 'admin');
      const open_now = await api('GET', '/spaces/shown/access');
      await api('PUT', '/spaces/shown/access', { visibility: 'public', rules: [{ principal_kind: 'user', principal: 'lone', role: 'viewer' }] }, open_now.revision);
      await go(page, '#/spaces/shown/access');
      out.public = await rows(page);
      out.public_view = await view(page);
      // An older node says no sources: the rules and the visibility do.
      await page.route(input.hub + '/api/v1/spaces/shown/access', async (route) => {
        const real = await route.fetch();
        const access = await real.json();
        out.older_had = access.sources.length;
        delete access.sources;
        return route.fulfill({ response: real, json: access });
      });
      await go(page, '#/spaces/ingest/access');
      await go(page, '#/spaces/shown/access');
      out.older = await rows(page);
      step('a disabled account, a public space and an older node');
    },

    // The event log of the server, of what the Hub recorded.
    async events() {
      const page = await open('admin');
      await go(page, '#/admin/events');
      await page.locator('#view tbody tr').first().waitFor();
      out.events = await rows(page);
      await page.locator('#event-search').fill('An account since deleted');
      out.found = await rows(page);
      step('the events are told in sentences');
    },

    // The volumes of a galaxy, and what is wrong with them.
    async volumes() {
      const page = await open('gmem');
      await go(page, '#/galaxies/analytics/volumes');
      out.parts = await parts(page);
      out.view = await view(page);
      out.controls = await controls(page);
      const cards = page.locator('#view section');
      out.volumes = Object.fromEntries(await cards.evaluateAll((all) => all.map((e) => [e.querySelector('h3').innerText, e.innerText])));
      out.warned = await cards.filter({ has: page.locator('.warn, .problem') }).locator('h3').allInnerTexts();
      const manager = await open('gadm', 320);
      await go(manager, '#/galaxies/analytics/volumes');
      out.manager = await view(manager);
      out.overflow = await overflow(manager);
      await go(manager, '#/galaxies/finance/volumes');
      out.none = await view(manager);
      const owner = await open('gown', 320);
      await go(owner, '#/spaces/ingest');
      out.mounts = await owner.locator('#tab dd ul').innerText();
      out.mounts_overflow = await overflow(owner);
      step('the volumes of a galaxy');
    },

    // The forms of the volumes, against made-up answers of the Hub.
    async volume_forms() {
      const page = await open('gadm');
      const VOLUMES = '#/galaxies/analytics/volumes';
      const headers = { 'access-control-allow-origin': input.dashboard };
      const json = (route, body, status = 200) => route.fulfill({ status, headers, contentType: 'application/json', body: JSON.stringify(body) });
      out.asked = {};
      let last = null;
      // An answer that names no page leaves the person where they are.
      let answer = {};
      await page.route(input.hub + '/api/v1/reviews', (route) => {
        last = route.request().postDataJSON();
        return json(route, answer, 201);
      });
      await page.route(input.hub + '/api/v1/users/me', async (route) => {
        if (route.request().method() !== 'GET') return route.continue();
        const real = await route.fetch();
        const me = await real.json();
        me.permissions = me.permissions.concat(input.manages ? ['server.galaxies.manage'] : []);
        return route.fulfill({ response: real, json: me });
      });
      // For the second run a space whose settings the person may not change.
      await page.route((url) => url.pathname === '/api/v1/galaxies/analytics/spaces', async (route) => {
        const real = await route.fetch();
        const answer = await real.json();
        const board = answer.items.find((space) => space.name === 'board');
        if (!input.manages) board.my_permissions = board.my_permissions.filter((p) => p !== 'space.settings.edit');
        return route.fulfill({ response: real, json: answer });
      });
      const button = (name) => page.getByRole('button', { name, exact: true });
      const panel = page.locator('#view section.panel:not(.volume)');
      // Presses the button of the panel; what was sent, or what the page says.
      const sent = async (place, key) => {
        last = null;
        await place.getByRole('button', { name: 'Review the change' }).click();
        await place.locator('[aria-live]').filter({ hasText: /./ }).waitFor();
        out.asked[key] = last ?? (await place.locator('[aria-live]').innerText());
      };
      await go(page, VOLUMES);
      out.view = await view(page);
      out.controls = await controls(page);

      await button('Connect to a space: shared').click();
      out.heading = await page.evaluate(() => document.activeElement.innerText);
      out.connect = await panel.innerText();
      out.folder = await page.locator('#connect-path').inputValue();
      await sent(panel, 'no_space');
      out.spaces = await panel.locator('input[name=connect-space]').evaluateAll((all) => all.map((radio) => radio.id));
      await page.locator('#connect-space-' + (input.manages ? 'board' : 'ingest')).check();
      await sent(panel, 'connect');
      await page.locator('#connect-mode-write').check();
      await page.locator('#connect-path').fill('/mnt/data');
      await sent(panel, 'connect_write');
      await panel.getByRole('button', { name: 'Close' }).click();
      out.focus = await page.evaluate(() => document.activeElement.getAttribute('aria-label'));

      await button('Disconnect ingest from shared').click();
      out.disconnect = await panel.innerText();
      await sent(panel, 'disconnect');

      await button('Change the limit of fast').click();
      out.limit_enforced = await panel.innerText();
      await sent(panel, 'same');
      await page.locator('#volume-limit').fill('ten');
      await sent(panel, 'no_number');
      await page.locator('#volume-limit').fill('0');
      await sent(panel, 'nothing');
      await page.locator('#volume-limit').fill('12.5');
      await sent(panel, 'limit');
      await page.locator('#volume-limit').fill('10');
      await page.locator('#volume-writers').uncheck();
      await sent(panel, 'writers');

      await button('Delete fast').click();
      out.delete = await panel.innerText();
      await sent(panel, 'delete');
      if (input.manages) {
        await button('Restore old').click();
        await sent(panel, 'restore');
      }

      const make = form(page, 'Make a volume');
      await make.locator('summary').click();
      await sent(make, 'no_name');
      await page.locator('#new-volume-name').fill('models');
      await sent(make, 'no_limit');
      await page.locator('#new-volume-limit').fill('5');
      await page.locator('#new-volume-kind-systemd').check();
      out.backend_hidden = await page.locator('#new-volume-backend').isHidden();
      await sent(make, 'make');
      await page.locator('#new-volume-kind-podman').check();
      await sent(make, 'no_backend');
      await page.locator('#new-volume-backend').fill('pod-main');
      await page.locator('#new-volume-writers').check();
      await sent(make, 'make_podman');
      out.overflow = await overflow(page);
      step('what each form asks');

      // A galaxy without a volume, and one that may have no more.
      await go(page, '#/galaxies/finance/volumes');
      out.none = await view(page);
      out.none_controls = await controls(page);
      await page.route(input.hub + '/api/v1/galaxies/analytics', async (route) => {
        const real = await route.fetch();
        const galaxy = await real.json();
        galaxy.bounds.max_volumes = galaxy.counts.volumes;
        return route.fulfill({ response: real, json: galaxy });
      });
      await go(page, VOLUMES);
      out.full = await view(page);
      out.full_controls = await controls(page);
      step('no room');

      // How a review ended: with a warning, and with a change that goes on.
      const back = async (id, review) => {
        answer = { id, page: '/auth/review/' + id };
        await page.route(input.hub + '/auth/review/' + id, (route) => route.fulfill({ contentType: 'text/html', body: '<h1>Review</h1>' }));
        await page.route(input.hub + '/api/v1/reviews/' + id, (route) => json(route, { id, ...review }));
        await button('Delete fast').click();
        await panel.getByRole('button', { name: 'Review the change' }).click();
        await page.waitForURL(input.hub + '/auth/review/' + id);
        await enter(page, input.dashboard + '/');
        await page.locator('#note p').first().waitFor();
        await settled(page);
        return page.locator('#note').innerText();
      };
      out.noted = await back('one', { state: 'done', note: 'The quota is \u202enot in force yet.' });
      out.noted_warns = await page.locator('#note .warn').count();
      out.back = new URL(page.url()).hash;
      out.begun = await back('two', { state: 'begun', change_ids: ['0193a5b0-0000-7000-8000-000000000050'] });
      let change = { state: 'starting', error: null };
      await page.route(input.hub + '/api/v1/changes/*', (route) => json(route, change));
      const look = button('See how it stands');
      const looked = async (words) => {
        await look.click();
        await page.locator('#note').getByText(words).waitFor();
        return page.locator('#note').innerText();
      };
      out.starting = await looked('are starting');
      change = { state: 'failed', error: { code: 'volume.writer_taken', message: 'ingest writes to it.' } };
      out.failed = await looked('did not work');
      out.look_again = await look.isVisible();
      step('how a review ended');

      // Reviews that stopped: what is known to be made, and what nobody knows.
      out.ended = {};
      for (const [key, review] of [
        ['refused', { error: 'volume.in_use', changes_made: 0, changes_total: 1 }],
        ['uncounted', { error: 'volume.in_use' }],
        ['part', { error: 'conflict.revision', changes_made: 1, changes_total: 2 }],
        ['unknown', { error: 'deploy.interrupted', changes_total: 1 }],
        ['unknown_bare', { error: 'deploy.interrupted' }],
        ['unknown_more', { error: 'storage.database_unavailable', changes_made: 1, changes_total: 3 }],
        ['unknown_code', { error: 'internal', changes_total: 1 }],
        ['nothing_made', { error: 'deploy.interrupted', changes_made: 0, changes_total: 1 }],
      ]) out.ended[key] = await back(key, { state: 'failed', ...review });
      out.ended.running = await back('running', { state: 'running' });
      step('reviews that stopped');

      // Who may restore volumes and manage none sees only that button.
      await page.route(input.hub + '/api/v1/galaxies/analytics', async (route) => {
        const real = await route.fetch();
        const galaxy = await real.json();
        galaxy.my_galaxy_permissions = ['galaxy.open'];
        return route.fulfill({ response: real, json: galaxy });
      });
      await go(page, '#/galaxies');
      await go(page, VOLUMES);
      out.only_restores = await controls(page);
    },

    // The forms of volumes with the Hub's own answers: each review is prepared,
    // agreed to on the Hub's page and made.
    async real_volumes() {
      const page = await open('gown');
      const card = (page) => page.locator('#view section.volume').innerText();
      const press = (page, name) => page.getByRole('button', { name, exact: true }).click();
      const panel = page.locator('#view section.panel:not(.volume)');
      await go(page, REAL_VOLUMES);
      await makeModels(page);
      await agree(page, 'make', 'models');
      out.made = await card(page);
      step('a volume is made');

      await press(page, 'Change the limit of models');
      out.limit_measured = await panel.innerText();
      await page.locator('#volume-limit').fill('0.125');
      await page.locator('#volume-writers').check();
      await review(panel);
      await agree(page, 'change', 'models');
      out.changed = await card(page);
      step('a volume is changed');

      // A folder that the Hub does not take: nothing is prepared, and what was
      // typed stays.
      await press(page, 'Connect to a space: models');
      await page.locator('#connect-space-ingest').check();
      await page.locator('#connect-mode-write').check();
      await page.locator('#connect-path').fill('/data');
      await review(panel);
      await panel.locator('.problem').waitFor();
      out.bad_folder = await panel.locator('.problem').innerText();
      out.bad_folder_kept = await page.locator('#connect-path').inputValue();
      await page.locator('#connect-path').fill('/mnt/models');
      await review(panel);
      await agree(page, 'connect', 'ingest');
      out.connected = await card(page);
      step('a space is connected');

      await press(page, 'Disconnect ingest from models');
      await review(panel);
      await agree(page, 'disconnect', 'ingest');
      out.disconnected = await card(page);
      step('a space is disconnected');

      // The volume changes while the person reads the Hub's page.
      await press(page, 'Delete models');
      await review(panel);
      await page.waitForURL(/\/auth\/review\//);
      out.meanwhile = await changeQuota(100 * 1024 * 1024);
      await refusedThere(page, 'overtaken', 'models');
      out.overtaken_card = await card(page);
      step('a review is overtaken');

      await press(page, 'Delete models');
      await review(panel);
      await agree(page, 'delete', 'models');
      out.deleted = await card(page);
      out.deleted_controls = await controls(page);
      const admin = await open('admin');
      await go(admin, REAL_VOLUMES);
      await press(admin, 'Restore models');
      await review(admin.locator('#view section.panel:not(.volume)'));
      await agree(admin, 'restore', 'models');
      out.restored = await card(admin);
      step('a volume is deleted and restored');
    },

    // The quota is stored and then somebody else changes the volume: the review
    // was made in part.
    async real_part() {
      const page = await open('gown');
      await go(page, REAL_VOLUMES);
      await page.getByRole('button', { name: 'Change the limit of models', exact: true }).click();
      await page.locator('#volume-limit').fill('0.125');
      await page.locator('#volume-writers').check();
      await review(page.locator('#view section.panel:not(.volume)'));
      await refusedThere(page, 'part', 'models');
      out.volume = await page.locator('#view section.volume').innerText();
    },

    // A Hub that keeps only enforced quotas, and a kind that has none.
    async real_no_quota() {
      const page = await open('gown');
      await go(page, REAL_VOLUMES);
      const make = await makeModels(page);
      await make.locator('.problem').waitFor();
      out.refused = await make.locator('.problem').innerText();
      out.kept = await page.locator('#new-volume-name').inputValue();
      await go(page, '#/galaxies');
      await go(page, REAL_VOLUMES);
      out.view = await view(page);
    },

    // The Hub refuses a review, and does not answer.
    async trouble() {
      const page = await open('gown');
      await go(page, MEMBERS);
      await page.getByRole('button', { name: 'Remove gown', exact: true }).click();
      await page.locator('#view .problem').waitFor();
      out.refused = await page.locator('#view .problem').innerText();
      const add = form(page, 'Add a member');
      await add.locator('summary').click();
      await page.locator('#new-member-name').fill('nobody-here');
      await page.locator('#new-member-member').check();
      await review(add);
      await add.locator('.problem').waitFor();
      out.unknown = await add.locator('.problem').innerText();
      await page.route(input.hub + '/api/v1/reviews', (route) => route.abort());
      await page.locator('#new-member-name').fill('newbie');
      await review(add);
      await add.locator('.problem', { hasText: 'did not answer' }).waitFor();
      out.lost = await add.locator('.problem').innerText();
      // What was typed is still there, and the same button works again.
      out.kept = await page.locator('#new-member-name').inputValue();
      await page.unroute(input.hub + '/api/v1/reviews');
      await review(add);
      await page.waitForURL(/\/auth\/review\//);
      step('a refusal, a lost connection, and again');
    },
  };
  await PARTS[input.part]();
});
