// Drives a headless Chromium through what the dashboard shows of a Kubernetes
// backend (dashboard piece, Kubernetes views): the Administration's Backends
// part, with the namespace, the mode, the route, the credential, the
// protections, `hub.lock` and the sweep of a `kubernetes` entry, and a space's
// Status with its pods, the node for an administrator only. No Hub here runs
// a cluster, so the Hub's answers for the backends and for the instances are
// taken from the Hub and given what a Kubernetes backend adds, as the Hub
// words it; the text of the cluster in them is hostile on purpose. See
// e2e_dashboard_browser.rs, which decides from what this prints.
//
// Input: the environment variable OPENSEAT_BROWSER_TEST, a JSON object:
//   hub, dashboard  the origins
//   admin, owner    the session cookies, "name=value", of an administrator and
//                   of the owner of `space`, who is no administrator
//   space           the name of a space
//   hostile         a text that is markup, a script and a control character
'use strict';

const { run, watchConsole } = require('./common.cjs');

const input = JSON.parse(process.env.OPENSEAT_BROWSER_TEST);

const kubernetes = {
  namespace: input.hostile,
  mode: 'outside',
  route: 'relay',
  relay_address: '192.0.2.30:30444',
  api_read_at: '2026-12-05T10:00:00.000Z',
  hub_lock: { mode: 'exclusive', gate: 'shut', confirmed_secs_ago: 45, why: input.hostile },
};
const protection = (name, state) => ({
  name,
  instances: state,
  builds: state,
  runs: state,
  required: true,
  decided_at: '2026-12-05T09:00:00.000Z',
});
// The Hub gives `node` to an administrator with a fresh sign-in and to no one
// else; the script does not add it, it adds only what the Hub says of a pod
// for `withNode`.
const pod = (name, withNode, extra) => Object.assign({
  name,
  phase: 'Running',
  restarts: 3,
  created_at: '2026-12-05T10:00:00.000Z',
  seen_at: '2026-12-05T10:01:00.000Z',
}, withNode ? { node: input.hostile } : {}, extra);

run([], async (browser, out, step) => {
  out.posts = [];
  const open = async (cookie, withNode) => {
    const context = await browser.newContext({ viewport: { width: 1000, height: 800 } });
    context.setDefaultTimeout(30000);
    const eq = cookie.indexOf('=');
    await context.addCookies([{ name: cookie.slice(0, eq), value: cookie.slice(eq + 1), url: input.hub }]);
    const page = await context.newPage();
    watchConsole(page, out);
    page.on('pageerror', (e) => out.console_errors.push('pageerror: ' + String(e)));
    page.on('request', (r) => {
      if (r.method() !== 'GET' && r.url().startsWith(input.hub + '/api/')) {
        out.posts.push(r.method() + ' ' + r.url().slice(input.hub.length));
      }
    });
    // What the Hub answers, with what a Kubernetes backend adds to it.
    await page.route(input.hub + '/api/v1/admin/backends', async (route) => {
      const response = await route.fetch();
      const list = await response.json();
      const rows = Array.isArray(list) ? list : list.items;
      rows[0] = Object.assign(rows[0], {
        kind: 'kubernetes',
        kubernetes,
        established_at: '2026-12-05T10:00:00.000Z',
        protections: [protection('fs_isolation', { state: 'tested' }), protection('network_policy', { state: 'pending', reason: input.hostile })],
        sweep: { state: 'shut', why: input.hostile, unknown_pods: ['openseat-pod-zzz'], to_open: 'stop the Hub' },
        api_token: { level: 'warning', ends_at: '2026-12-09T08:00:00.000Z', text: 'the token ends in 3 days: below seven days', context: input.hostile, credential: 'a client certificate' },
      });
      await route.fulfill({ response, json: list });
    });
    // The status as the Hub words it while the gate of `hub.lock` is shut:
    // the parts it did not read are named in `unknown`, with warnings.
    await page.route(input.hub + '/api/v1/admin/status', async (route) => {
      const response = await route.fetch();
      const status = await response.json();
      status.database.available = false;
      status.warnings = [
        'hub.lock: PROBLEM: hub.lock was last confirmed 45 s ago, more than 20 s',
        'status: the gate of hub.lock is shut, so the database is not read (the volume does not answer); shown as unknown: database, host_budget.memory, backends',
        input.hostile,
      ];
      status.unknown = ['database', 'host_budget.memory', 'backends', 'versions.uv'];
      await route.fulfill({ response, json: status });
    });
    await page.route(input.hub + '/api/v1/spaces/' + input.space + '/instances*', async (route) => {
      const response = await route.fetch();
      const list = await response.json();
      const rows = Array.isArray(list) ? list : list.items;
      rows.push(
        { id: 'k3v7abcd2345', version: 1, state: 'ready', slots_in_use: 1, slots: 4, started_at: '2026-12-05T10:00:00.000Z', spec_current: true,
          pod: pod('openseat-pod-k3v7abcd2345', withNode, {}) },
        // A pod of a list the Hub has not read again for a while, and one
        // whose phase and restarts the cluster gave nothing of.
        { id: 'k3v7abcd2346', version: 1, state: 'ready', slots_in_use: 0, slots: 4, started_at: '2026-12-05T10:00:00.000Z', spec_current: true,
          pod: pod('openseat-pod-k3v7abcd2346', withNode, { stale: true, phase: undefined, restarts: undefined }) },
      );
      await route.fulfill({ response, json: list });
    });
    return page;
  };
  const view = (page) => page.evaluate(() => document.getElementById('view').innerText);
  const loaded = (page) => page.waitForFunction(() => document.querySelector('#view [aria-busy]') === null);

  const admin = await open(input.admin, true);
  await admin.goto(input.dashboard + '/#/admin/backends');
  await admin.getByRole('heading', { name: /^Kubernetes: /, level: 3 }).waitFor();
  await loaded(admin);
  out.backends = await view(admin);
  out.pwned_after_backends = await admin.evaluate(() => window.__pwned === undefined);
  out.injected_elements = await admin.evaluate(() => document.querySelectorAll('#view img, #view script').length);
  step('the backends part shows the Kubernetes backend');

  await admin.goto(input.dashboard + '/#/admin/status');
  await admin.getByRole('heading', { name: 'The Hub', level: 3 }).waitFor();
  await loaded(admin);
  out.status_unread = await view(admin);
  out.status_rows = await admin.evaluate(() =>
    Array.from(document.querySelectorAll('#view tr')).map((tr) => tr.innerText.replace(/\s+/g, ' ').trim()));
  out.pwned_after_status = await admin.evaluate(() => window.__pwned === undefined);
  step('the status shows what was not read as unknown');

  await admin.goto(input.dashboard + '/#/spaces/' + input.space);
  await admin.getByRole('heading', { name: 'Pods', level: 2 }).waitFor();
  await loaded(admin);
  out.pods_admin = await view(admin);
  out.pods_admin_headings = await admin.evaluate(() =>
    Array.from(document.querySelectorAll('#view th')).map((th) => th.textContent));
  step('an administrator sees the pod with its node');

  const owner = await open(input.owner, false);
  await owner.goto(input.dashboard + '/#/spaces/' + input.space);
  await owner.getByRole('heading', { name: 'Pods', level: 2 }).waitFor();
  await loaded(owner);
  out.pods_owner = await view(owner);
  out.pods_owner_headings = await owner.evaluate(() =>
    Array.from(document.querySelectorAll('#view th')).map((th) => th.textContent));
  out.pwned_after_pods = await owner.evaluate(() => window.__pwned === undefined);
  step('the owner sees the pod without its node');
});
