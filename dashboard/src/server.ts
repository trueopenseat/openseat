// The Hub's own parts of the Administration (stage D4b, design §4 C7, §5):
// integrations, backends and their state (changes, each a review of the
// Hub's, "Strong"), and the reads of nodes, images, interpreters, content
// types, the server-wide event log and the server's status. The reads need
// a sign-in within the last 15 minutes, as the users do. A client secret is
// typed here, sent to the Hub with the review, sealed there and never
// shown again, here or on the Hub's page.

// ---- integrations ----------------------------------------------------------

interface IntegrationRow {
  name: string;
  display_name: string;
  template: string;
  kind: string;
  base_url?: string;
  endpoints?: {
    authorize_url?: string;
    token_url?: string;
    userinfo_url?: string;
    revoke_url?: string;
    account_id_field?: string;
    account_name_field?: string;
  };
  client_id: string;
  scopes: string[];
  redirect_uri: string;
  connections?: number;
}

// What `GET /integration-discovery` answers: only what the form takes.
interface Discovered {
  issuer: string;
  authorize_url: string;
  token_url: string;
  userinfo_url?: string;
  revoke_url?: string;
  account_id_field?: string;
  account_name_field?: string;
  scopes_supported: string[];
  client_credentials: boolean;
}

// The services an integration can be of: the template, how it is named, one
// line on it, and where the Hub is registered at it.
const SERVICES: [string, string, string, string][] = [
  ["github", "GitHub", "GitHub.com, as an OAuth App.", "At GitHub: Settings, Developer settings, OAuth Apps, New OAuth App. Enter it as the authorization callback URL."],
  ["gitlab", "GitLab (GitLab.com or your own)", "Users connect their GitLab account.", "At GitLab: Preferences or Admin, Applications. Enter it as the redirect URI."],
  ["oauth2", "Another OAuth 2 or OpenID Connect service", "Its addresses are typed, or read from the service.", "In the service's client or application settings, enter it as the redirect address."],
];

const NAME_RULE = /^[a-z][a-z0-9-]{0,39}$/;

function nameProblem(name: string): string | null {
  if (name === "") {
    return "Give the integration a name.";
  }
  if (!NAME_RULE.test(name) || name.endsWith("-")) {
    return "Use lower-case letters, digits and -, beginning with a letter, at most 40.";
  }
  return null;
}

// The scopes as typed: separated by spaces or commas.
function scopesOf(input: HTMLElement): string[] {
  return (input as HTMLInputElement).value
    .split(/[\s,]+/)
    .filter((part) => part !== "");
}

function valueOf(input: HTMLElement): string {
  return (input as HTMLInputElement).value.trim();
}

// A text input with its label, its help and the place of its error.
interface Ctl {
  box: HTMLElement;
  input: HTMLInputElement;
  err: HTMLElement;
  id: string;
  help: string | null;
}

function control(label: string, id: string, kind: "text" | "password", help: string | null, value: string = ""): Ctl {
  const attrs: Attrs = {
    type: kind,
    id,
    value,
    autocomplete: kind === "password" ? "new-password" : "off",
    "data-1p-ignore": true,
    "data-lpignore": true,
    ...(help === null ? {} : { "aria-describedby": id + "-help" }),
  };
  const input = h("input", attrs) as HTMLInputElement;
  const err = h("p", { class: "err", id: id + "-err", hidden: true });
  const box = h("div", { class: "field" }, h("label", null, h("span", null, label), input), help === null ? null : h("p", { class: "help", id: id + "-help" }, help), err);
  return { box, input, err, id, help };
}

// Shows what is wrong with a field under it, or clears it.
function flag(c: Ctl, text: string | null): void {
  const help = c.help === null ? "" : c.id + "-help ";
  if (text === null) {
    mount(c.err);
    c.err.hidden = true;
    setAria(c.input, "aria-invalid", null);
    setAria(c.input, "aria-describedby", c.help === null ? null : c.id + "-help");
    return;
  }
  mount(c.err, text);
  c.err.hidden = false;
  setAria(c.input, "aria-invalid", "true");
  setAria(c.input, "aria-describedby", help + c.id + "-err");
}

// An address that is https, with a host.
function httpsProblem(text: string): string | null {
  try {
    const url = new URL(text);
    return url.protocol === "https:" && url.hostname !== "" ? null : "The address must begin with https://.";
  } catch {
    return "This is not an address. It must begin with https://.";
  }
}

// Opens a panel in its place and puts the keyboard at its heading; closing it
// puts the keyboard back on the button that opened it.
function openPanel(host: HTMLElement, panel: HTMLElement): void {
  mount(host, panel);
  const heading = panel.querySelector("h3");
  if (heading instanceof HTMLElement) {
    focusNode(heading);
  }
}

function closePanel(host: HTMLElement, opener: HTMLElement): void {
  mount(host);
  opener.focus();
}

// The address to register at the service, as the Hub makes it from its own
// origin (the one the page was served for) and the name.
function redirectFor(name: string): string {
  return getHubOrigin() + "/auth/integrations/" + (name === "" ? "<name>" : encodeURIComponent(name)) + "/callback";
}

// A live message that belongs to one place of a panel, right under the
// button that causes it; it goes with the panel when the panel closes.
function note(id: string): HTMLElement {
  return h("p", { "aria-live": "polite", id });
}

// A read-only address with a button that copies it; if copying is refused,
// the text is selected and the person told.
function copyField(label: string, id: string, value: string, message: HTMLElement): [HTMLElement, HTMLInputElement, HTMLButtonElement] {
  const input = h("input", { type: "text", id, value, readonly: true }) as HTMLInputElement;
  const copy = on(h("button", { type: "button", "aria-label": "Copy " + label.toLowerCase() }, "Copy"), {
    click: () => {
      navigator.clipboard.writeText(input.value).then(
        () => mount(message, "Copied the " + label.toLowerCase() + "."),
        () => {
          input.focus();
          input.select();
          mount(message, "Copying was refused. The address is selected: press Ctrl+C.");
        },
      );
    },
  }) as HTMLButtonElement;
  return [h("div", { class: "field" }, h("label", null, h("span", null, label), h("span", { class: "inline" }, input, copy))), input, copy];
}

async function integrationsScreen(mine: number, body: HTMLElement): Promise<void> {
  const at = route("admin", "integrations");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const panel = h("div", { id: "integration-panel" });
  const add = on(h("button", { type: "button", class: "p" }, "Add an integration"), {
    click: () => openPanel(panel, addPanel(at, () => closePanel(panel, add))),
  });
  mount(
    body,
    h("h2", null, "Integrations"),
    h("p", null, "An integration lets people connect their account at another service, such as GitHub, GitLab or a company login. Every change is agreed to on a page of the Hub, which never shows the client secret."),
    h("p", { class: "actions" }, add),
    panel,
    holder,
  );
  try {
    const answer = await call<Page<IntegrationRow> | IntegrationRow[]>("/api/v1/integrations");
    if (stale(mine)) {
      return;
    }
    const rows = itemsOf(answer);
    mount(holder, rows.length === 0 ? emptyState("There are no integrations.", "Choose Add an integration above to register the first one.") : integrationsTable(rows, at, panel));
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

// The service an integration is for: where it is, when the template alone does
// not say that.
function serviceName(i: IntegrationRow): string {
  if (i.template === "github") {
    return "GitHub";
  }
  const where = i.template === "gitlab" ? i.base_url : i.endpoints?.authorize_url;
  const host = where === undefined || httpsProblem(where) !== null ? "" : visible(cut(new URL(where).host, 80));
  return i.template === "gitlab" ? (host === "gitlab.com" || host === "" ? "GitLab" : "GitLab at " + host) : host === "" ? "OAuth 2 service" : "OAuth 2 service at " + host;
}

function whoseAccount(kind: string): string {
  return kind === "service" ? "One shared account of the Hub" : "Each person's own account";
}

function integrationsTable(rows: IntegrationRow[], at: string, panel: HTMLElement): HTMLElement {
  const head = ["Name", "Service", "Whose account it uses"];
  const shown = rows.some((i) => i.connections !== undefined);
  return table(
    shown ? [...head, "Connections", "Action"] : [...head, "Action"],
    rows.map((i) => {
      const edit = on(h("button", { type: "button", "aria-label": "Edit " + visible(cut(i.name, 60)) }, "Edit"), {
        click: () => openPanel(panel, managePanel(i, at, () => closePanel(panel, edit))),
      });
      return [
        h("span", null, h("span", { class: "nm" }, bdi(i.display_name)), h("span", { class: "mt" }, bdi(i.name))),
        serviceName(i),
        whoseAccount(i.kind),
        ...(shown ? [i.connections === undefined ? "" : String(i.connections)] : []),
        edit,
      ];
    }),
  );
}

// Changes and removal of one integration. What it points at cannot change.
function managePanel(i: IntegrationRow, at: string, close: () => void): HTMLElement {
  const copied = note("manage-copy-note");
  const message = note("manage-note");
  const removal = note("manage-delete-note");
  const [redirect] = copyField("Redirect address", "manage-redirect", i.redirect_uri, copied);
  const e = i.endpoints;
  const facts: [string, string | undefined][] = [
    ["Address of the GitLab", i.base_url],
    ["Authorization address", e?.authorize_url],
    ["Token address", e?.token_url],
    ["User-info address", e?.userinfo_url],
    ["Revocation address", e?.revoke_url],
    ["Field holding the account id", e?.account_id_field],
    ["Field holding the account name", e?.account_name_field],
  ];
  const given = facts.flatMap(([k, v]) => (v === undefined ? [] : fact(k, bdi(v))));
  const display = control("Display name", "manage-display", "text", null, i.display_name);
  const scopes = control("Scopes", "manage-scopes", "text", "Separated by spaces. Changing them makes every user connect again.", i.scopes.join(" "));
  const secret = control("Replace the client secret", "manage-secret", "password", "Leave empty to keep the current one. The Hub seals the new one and never shows it.");
  const change = on(h("button", { type: "button", class: "p" }, "Review the change"), {
    click: () => {
      const update: { display_name?: string; scopes?: string[]; client_secret?: string } = {};
      if (valueOf(display.input) !== i.display_name) {
        update.display_name = valueOf(display.input);
      }
      const wanted = scopesOf(scopes.input);
      if (wanted.slice().sort().join(" ") !== i.scopes.slice().sort().join(" ")) {
        update.scopes = wanted;
      }
      if (secret.input.value !== "") {
        update.client_secret = secret.input.value;
      }
      if (Object.keys(update).length === 0) {
        mount(message, "Nothing is different from what the integration has.");
        return;
      }
      void adminReview({ kind: "integration_update", name: i.name, update }, at, message).then(() => {
        secret.input.value = "";
      });
    },
  });
  return h(
    "section",
    { class: "card panel", "aria-label": "Edit " + visible(cut(i.name, 60)) },
    h("h3", null, "Edit ", bdi(i.display_name)),
    h("dl", null, ...fact("Service", serviceName(i)), ...fact("Whose account it uses", whoseAccount(i.kind)), ...fact("Client id", bdi(i.client_id))),
    given.length === 0 ? null : h("details", null, h("summary", null, "Advanced: addresses"), h("dl", null, ...given)),
    h("p", { class: "help" }, "These cannot change: delete the integration and add it again for another service or client id."),
    redirect,
    copied,
    h("p", { class: "help" }, "The redirect address is the one to enter at the service."),
    h("h4", null, "Change"),
    secret.box,
    display.box,
    scopes.box,
    h("p", { class: "actions" }, change, on(h("button", { type: "button" }, "Close"), { click: close })),
    message,
    h("h4", null, "Delete"),
    h("p", null, "This removes the integration, every connection to it and every space source that uses it. The service is asked to revoke the tokens. The review names the spaces that use it, and counts those you cannot open."),
    h("p", { class: "actions" }, on(h("button", { type: "button" }, "Review deleting it"), { click: () => void adminReview({ kind: "integration_delete", name: i.name }, at, removal) })),
    removal,
  );
}

// The panel that registers one integration, as steps from the top down.
function addPanel(at: string, close: () => void): HTMLElement {
  const copied = note("new-integration-copy-note");
  const findNote = note("new-integration-find-note");
  const message = note("new-integration-note");
  let service = "github";
  let kind = "user";
  const c = (label: string, id: string, help: string | null, type: "text" | "password" = "text"): Ctl => control(label, "new-integration-" + id, type, help);
  const name = c("Name", "name", "A short name for the Hub, such as github. It becomes a part of the redirect address. Lower-case letters, digits and -, at most 40.");
  const display = c("Display name (optional)", "display", "Shown on pages. The name, if left empty.");
  const [redirectBox, redirect, copy] = copyField("Redirect address", "new-integration-redirect", redirectFor(""), copied);
  const hint = h("p", { class: "help" });
  const clientId = c("Client id", "client", null);
  const secret = c("Client secret", "secret", "The Hub seals it and never shows it again.", "password");
  const base = c("Address of your GitLab", "base", "Leave empty for GitLab.com.");
  const discover = c("Discovery address", "discover", "The issuer, or the address of its metadata document. The Hub reads the service's addresses there. Without one, give them under Advanced.");
  const authorize = c("Authorization address", "authorize", null);
  const token = c("Token address", "token", null);
  const userinfo = c("User-info address (optional)", "userinfo", "Where the Hub reads whose account it is. Needed when each user connects their own.");
  const revoke = c("Revocation address (optional)", "revoke", null);
  const idField = c("Field holding the account id", "id-field", "Empty means sub.");
  const nameField = c("Field holding the account name", "name-field", "Empty means preferred_username.");
  const scopes = c("Scopes", "scopes", "Separated by spaces. Examples: repo (GitHub), read_api (GitLab). Empty asks for none.");
  const offered = h("div", { hidden: true });
  const creds = h("p", { class: "help", id: "new-integration-creds" });
  const find = on(h("button", { type: "button", id: "new-integration-find" }, "Fill in from the service"), { click: () => void discovery() }) as HTMLButtonElement;
  const who = choices("Whose account does it use?", "new-integration-kind", [["user", whoseAccount("user"), "People connect it themselves."], ["service", whoseAccount("service"), "The Hub gets a token with the client id and secret alone (client credentials)."]], kind, (v) => {
    kind = v;
  });
  // What few need to look at: closed until the person must fill something in.
  const advanced = h("details", null, h("summary", null, "Advanced: addresses and names of fields"), authorize.box, token.box, userinfo.box, revoke.box, idField.box, nameField.box) as HTMLElement & { open: boolean };
  const lacks = (): boolean => valueOf(authorize.input) === "" || valueOf(token.input) === "" || (kind === "user" && valueOf(userinfo.input) === "");
  const oauth = h("div", null, discover.box, h("p", { class: "actions" }, find), findNote, who, creds);
  const checks: [string, HTMLInputElement][] = [];
  const sync = (): void => {
    const wanted = scopesOf(scopes.input);
    for (const [scope, box] of checks) {
      box.checked = wanted.includes(scope);
    }
  };
  on(scopes.input, { input: sync });
  const show = (): void => {
    mount(hint, (SERVICES.find(([key]) => key === service) ?? [])[3] ?? "");
    base.box.hidden = service !== "gitlab";
    oauth.hidden = advanced.hidden = service !== "oauth2";
  };
  on(name.input, {
    input: () => {
      const text = valueOf(name.input);
      redirect.value = redirectFor(text);
      copy.disabled = nameProblem(text) !== null;
      flag(name, text === "" ? null : nameProblem(text));
    },
  });
  copy.disabled = true;
  show();

  const discovery = async (): Promise<void> => {
    const url = valueOf(discover.input);
    const problem = url === "" ? "Give the issuer or the address of the metadata document." : httpsProblem(url);
    flag(discover, problem);
    if (problem !== null) {
      discover.input.focus();
      mount(findNote, "Nothing was filled in: " + problem);
      return;
    }
    find.disabled = true;
    mount(findNote, "Reading the service.");
    try {
      const found = await call<Discovered>("/api/v1/integration-discovery?url=" + encodeURIComponent(url));
      const given: [Ctl, string | undefined][] = [
        [authorize, found.authorize_url],
        [token, found.token_url],
        [userinfo, found.userinfo_url],
        [revoke, found.revoke_url],
        [idField, found.account_id_field],
        [nameField, found.account_name_field],
      ];
      // What the answer leaves out is emptied, so that nothing of an earlier
      // service stays in the form.
      let count = 0;
      for (const [ctl, value] of given) {
        ctl.input.value = value ?? "";
        flag(ctl, null);
        count += value === undefined ? 0 : 1;
      }
      const empty = scopesOf(scopes.input).length === 0;
      checks.length = 0;
      mount(
        offered,
        h(
          "fieldset",
          null,
          h("legend", null, "Scopes the service offers"),
          h(
            "div",
            { class: "picks" },
            ...found.scopes_supported.map((scope) => {
              const box = h("input", { type: "checkbox", id: "new-integration-offered-" + scope }) as HTMLInputElement;
              on(box, {
                input: () => {
                  const rest = scopesOf(scopes.input).filter((s) => s !== scope);
                  scopes.input.value = (box.checked ? [...rest, scope] : rest).join(" ");
                },
              });
              checks.push([scope, box]);
              return h("label", { class: "pick" }, box, scope);
            }),
          ),
        ),
      );
      offered.hidden = found.scopes_supported.length === 0;
      if (empty && found.scopes_supported.includes("openid")) {
        scopes.input.value = "openid";
      }
      sync();
      mount(creds, found.client_credentials ? "" : "This service does not say it offers client credentials.");
      flag(discover, null);
      advanced.open = lacks();
      mount(findNote, "Filled in from " + visible(cut(found.issuer, 120)) + ": " + String(count) + (count === 1 ? " field, " : " fields, ") + String(found.scopes_supported.length) + (found.scopes_supported.length === 1 ? " scope" : " scopes") + " offered. " + (lacks() ? "It did not give every address: fill in the rest under Advanced." : "You can look at them under Advanced."));
    } catch (e) {
      flag(discover, failureText(e));
      advanced.open = true;
      mount(findNote, "The service could not be read, so nothing was changed. " + failureText(e));
    } finally {
      find.disabled = false;
    }
  };

  const review = (): void => {
    const problems: [Ctl, string][] = [];
    const need = (ctl: Ctl, text: string | null): void => {
      flag(ctl, text);
      if (text !== null) {
        problems.push([ctl, text]);
      }
    };
    const address = (ctl: Ctl, why: string | null): void => {
      const text = valueOf(ctl.input);
      need(ctl, text === "" ? why : httpsProblem(text));
    };
    need(name, nameProblem(valueOf(name.input)));
    need(clientId, valueOf(clientId.input) === "" ? "Paste the client id the service gave you." : null);
    need(secret, secret.input.value === "" ? "Paste the client secret the service gave you." : null);
    if (service === "gitlab") {
      address(base, null);
    }
    if (service === "oauth2") {
      address(authorize, "Give the address where users agree.");
      address(token, "Give the address where the Hub gets tokens.");
      address(userinfo, kind === "user" ? "Needed to know whose account connects. Give it, or choose the shared identity." : null);
      address(revoke, null);
    }
    const first = problems[0];
    if (first !== undefined) {
      if (problems.some(([ctl]) => advanced.contains(ctl.input))) {
        advanced.open = true;
      }
      first[0].input.focus();
      mount(message, String(problems.length) + (problems.length === 1 ? " thing to fix: " : " things to fix; the first: ") + first[1]);
      return;
    }
    const integration: { [key: string]: unknown } = {
      name: valueOf(name.input),
      template: service,
      kind: service === "oauth2" ? kind : "user",
      client_id: valueOf(clientId.input),
      client_secret: secret.input.value,
      scopes: scopesOf(scopes.input),
    };
    const own: [string, Ctl][] = [["display_name", display]];
    if (service === "gitlab") {
      own.push(["base_url", base]);
    }
    if (service === "oauth2") {
      own.push(["authorize_url", authorize], ["token_url", token], ["userinfo_url", userinfo], ["revoke_url", revoke], ["account_id_field", idField], ["account_name_field", nameField]);
    }
    for (const [key, ctl] of own) {
      if (valueOf(ctl.input) !== "") {
        integration[key] = valueOf(ctl.input);
      }
    }
    if (service === "gitlab" && integration.base_url === undefined) {
      integration.base_url = "https://gitlab.com";
    }
    void adminReview({ kind: "integration_create", integration }, at, message).then(() => {
      secret.input.value = "";
    });
  };

  return h(
    "section",
    { class: "card panel", "aria-label": "Add an integration" },
    h("h3", null, "Add an integration"),
    h(
      "ol",
      { class: "steps" },
      h("li", null, h("h4", null, "Choose the service"), choices("Service", "new-integration-service", SERVICES.map(([k, title, line]) => [k, title, line]), service, (v) => {
        service = v;
        show();
      }), base.box, oauth),
      h("li", null, h("h4", null, "Register the Hub at the service"), name.box, redirectBox, copied, hint),
      h("li", null, h("h4", null, "Paste what the service gave you"), clientId.box, secret.box),
      h("li", null, h("h4", null, "Say what it may do, and how pages name it"), scopes.box, offered, display.box),
    ),
    advanced,
    h(
      "p",
      { class: "actions" },
      on(h("button", { type: "button", class: "p", id: "new-integration-review" }, "Review and create"), { click: review }),
      on(h("button", { type: "button" }, "Cancel"), { click: close }),
    ),
    message,
  );
}

// ---- backends --------------------------------------------------------------

interface ProtectionLevelData {
  state?: string;
  from?: string;
  limit?: string;
  reason?: string;
}

interface ProtectionData {
  name: string;
  decided_at?: string;
  instances: ProtectionLevelData;
  builds: ProtectionLevelData;
  runs: ProtectionLevelData;
  required: boolean;
}

interface SweepData {
  state: string;
  why?: string;
  unknown_pods?: string[];
  to_open?: string;
}

interface ApiTokenData {
  level: string;
  ends_at?: string;
  text: string;
  context?: string;
  server?: string;
  credential?: string;
}

interface HubLockData {
  mode: string;
  gate: string;
  confirmed_secs_ago?: number;
  why?: string;
}

interface KubernetesData {
  namespace: string;
  mode: string;
  route?: string;
  relay_address?: string;
  api_read_at?: string;
  hub_lock?: HubLockData;
  stood_down?: string;
}

interface BackendData {
  name: string;
  kind: string;
  state: string;
  default: boolean;
  testing_only: boolean;
  unprotected: boolean;
  warning?: string;
  protections: ProtectionData[];
  established_at?: string;
  spaces: number;
  instances: number;
  publishers: string[];
  sweep?: SweepData;
  api_token?: ApiTokenData;
  kubernetes?: KubernetesData;
  // The parts the Hub did not read (`database`, `api_token`) and why.
  unknown?: string[];
  unknown_why?: string[];
}

function levelWords(level: ProtectionLevelData): string {
  const detail = level.from ?? level.limit ?? level.reason;
  const state = level.state === undefined ? "unknown" : words(level.state);
  return detail === undefined ? state : state + " (" + visible(cut(detail, 120)) + ")";
}

async function backendsScreen(mine: number, body: HTMLElement): Promise<void> {
  const at = route("admin", "backends");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const message = h("p", { "aria-live": "polite" });
  mount(
    body,
    h("h2", null, "Backends"),
    h("p", null, "Where content runs. Closing a backend lets its spaces go on and takes no new one; stopping it stops its instances and runs and makes its spaces unavailable. Each change is a review on a page of the Hub."),
    holder,
    message,
  );
  try {
    const rows = itemsOf(await call<Page<BackendData> | BackendData[]>("/api/v1/admin/backends"));
    if (stale(mine)) {
      return;
    }
    mount(
      holder,
      rows.length === 0 ? emptyState("There are no backends.", "The operator sets them in the Hub's configuration.") : backendsTable(rows, at, message),
      ...rows.map((b) => kubernetesPanel(b)),
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

function backendsTable(rows: BackendData[], at: string, message: HTMLElement): HTMLElement {
  const manage = may("server.backends.manage");
  return table(
    ["Name", "Kind", "State", "Spaces", "Instances", "Notes", "Protections"],
    rows.map((b, i) => [
      bdi(b.name),
      bdi(b.kind),
      manage ? backendState(b, String(i), at, message) : words(b.state),
      unreadOf(b, "database") ? "Unknown" : String(b.spaces),
      unreadOf(b, "database") ? "Unknown" : String(b.instances),
      backendNotes(b),
      protectionsOf(b),
    ]),
  );
}

function unreadOf(b: BackendData, part: string): boolean {
  return b.unknown !== undefined && b.unknown.includes(part);
}

function backendNotes(b: BackendData): HTMLElement {
  const notes: string[] = [];
  if (b.unknown !== undefined && b.unknown.length > 0) {
    // Not read is not absent: the numbers and the token are not known.
    notes.push(
      "Not read: " +
        b.unknown.map((p) => visible(cut(p, 40))).join(", ") +
        (b.unknown_why === undefined || b.unknown_why.length === 0 ? "" : " (" + b.unknown_why.map((w) => visible(cut(w, 160))).join("; ") + ")") +
        ".",
    );
    if (unreadOf(b, "database")) {
      notes.push("Backends the configuration no longer has may be missing from this list.");
    }
  }
  if (b.default) {
    notes.push("The default backend.");
  }
  if (b.testing_only) {
    notes.push("For testing only.");
  }
  if (b.unprotected) {
    notes.push("Content on it could read what the Hub holds.");
  }
  if (b.publishers.length > 0) {
    notes.push("Publishers: " + b.publishers.map((p) => visible(cut(p, 60))).join(", ") + ".");
  }
  if (b.warning !== undefined) {
    notes.push(visible(cut(b.warning, 300)));
  }
  return h("div", { class: "notes" }, notes.length === 0 ? "None" : notes.join(" "));
}

function protectionsOf(b: BackendData): HTMLElement {
  if (b.protections.length === 0) {
    return h("span", null, "None known");
  }
  return h(
    "details",
    null,
    h("summary", null, String(b.protections.length) + " protections"),
    h(
      "ul",
      null,
      ...b.protections.map((p) =>
        h(
          "li",
          null,
          bdi(p.name),
          p.required ? " (required)" : "",
          ": instances " + levelWords(p.instances) + "; builds " + levelWords(p.builds) + "; runs " + levelWords(p.runs),
          p.decided_at === undefined ? "" : "; decided " + when(p.decided_at),
        ),
      ),
    ),
  );
}

// How long ago, in the units a person reads.
function ago(seconds: number): string {
  if (seconds < 120) {
    return String(seconds) + " s ago";
  }
  if (seconds < 7200) {
    return String(Math.floor(seconds / 60)) + " min ago";
  }
  return String(Math.floor(seconds / 3600)) + " h ago";
}

// What the Hub knows of how it reaches a `kubernetes` backend, as it last
// found it (read only; the Hub asks the cluster nothing for this page):
// the namespace, whether the Hub is in the cluster or outside it and by
// which route, the credential, the protections, `hub.lock` and the sweep of
// pods without a row. Text of the cluster and of the configuration is
// foreign text.
function kubernetesPanel(b: BackendData): Kid {
  const k = b.kubernetes;
  if (k === undefined) {
    return null;
  }
  const pair = (name: string, value: Kid): Kid[] => [name, value];
  const text = (value: string, max: number): HTMLElement => bdi(visible(cut(value, max)));
  const rows: Kid[][] = [
    pair("Namespace", text(k.namespace, 120)),
    pair("Hub", k.mode === "outside" ? "Outside the cluster" : k.mode === "inside" ? "In the cluster" : words(k.mode)),
  ];
  if (k.route !== undefined) {
    rows.push(pair("Route to the pods", words(k.route)));
  }
  if (k.relay_address !== undefined) {
    rows.push(pair("Relay address", text(k.relay_address, 120)));
  }
  rows.push(
    pair(
      "The API",
      k.api_read_at === undefined
        ? "No complete list of pods was read since the Hub started."
        : "Answered when the Hub last read the pods, " + when(k.api_read_at) + ".",
    ),
  );
  const t = b.api_token;
  if (t !== undefined) {
    rows.push(
      pair(
        "Credential",
        h(
          "span",
          null,
          t.credential === undefined ? "A token" : text(t.credential, 80),
          t.context === undefined ? "" : ", context ",
          t.context === undefined ? null : text(t.context, 80),
          ": " + words(t.level) + ". ",
          text(t.text, 300),
          t.ends_at === undefined ? "" : " Ends " + when(t.ends_at) + ".",
        ),
      ),
    );
  }
  const l = k.hub_lock;
  if (l !== undefined) {
    rows.push(
      pair(
        "hub.lock",
        h(
          "span",
          null,
          words(l.mode) + ", gate " + (l.gate === "open" ? "open" : l.gate === "shut" ? "shut" : "not known"),
          l.confirmed_secs_ago === undefined ? ", not confirmed yet" : ", last confirmed " + ago(l.confirmed_secs_ago),
          l.why === undefined ? "" : ": ",
          l.why === undefined ? null : text(l.why, 300),
        ),
      ),
    );
  }
  if (k.stood_down !== undefined) {
    rows.push(pair("Stood down", text(k.stood_down, 300)));
  }
  const sweep = b.sweep;
  if (sweep !== undefined) {
    rows.push(
      pair(
        "Sweep of pods without a row",
        h(
          "span",
          null,
          words(sweep.state),
          sweep.why === undefined ? "" : ": ",
          sweep.why === undefined ? null : text(sweep.why, 300),
          sweep.unknown_pods === undefined || sweep.unknown_pods.length === 0
            ? ""
            : " Found: " + sweep.unknown_pods.slice(0, 20).map((p) => visible(cut(p, 80))).join(", ") + ".",
          sweep.to_open === undefined ? "" : " To turn it on: ",
          sweep.to_open === undefined ? null : text(sweep.to_open, 300),
        ),
      ),
    );
  }
  rows.push(pair("Protections examined", b.established_at === undefined ? "Not yet" : when(b.established_at)));
  return h(
    "div",
    null,
    h("h3", null, "Kubernetes: " + visible(cut(b.name, 60))),
    table(["Part", "Value"], rows),
    b.protections.length === 0
      ? h("p", null, "No protection is known yet.")
      : table(
          ["Protection", "Required", "Instances", "Builds", "Runs", "Decided"],
          b.protections.map((p) => [
            bdi(p.name),
            p.required ? "Yes" : "No",
            levelWords(p.instances),
            levelWords(p.builds),
            levelWords(p.runs),
            p.decided_at === undefined ? "" : when(p.decided_at),
          ]),
        ),
  );
}

const BACKEND_STATES: [string, string][] = [
  ["open", "Open"],
  ["closed", "Closed"],
  ["stopped", "Stopped"],
];

// The state of a backend, for a person who may set it; `row` tells the controls
// of the table apart. A state that nobody sets (missing) is said beside it. A
// stop that failed in part leaves things running, so a stop can be made again.
function backendState(b: BackendData, row: string, at: string, message: HTMLElement): HTMLElement {
  const set = (state: string): Promise<void> => adminReview({ kind: "backend_state", name: b.name, state }, at, message);
  const name = visible(cut(b.name, 60));
  return h(
    "div",
    { class: "stack" },
    BACKEND_STATES.some(([state]) => state === b.state) ? null : words(b.state),
    stateControl(
      "State of " + name,
      "backend-state-" + row,
      BACKEND_STATES.map(([state, title]) => [state, title, "", state === "closed" && b.default ? "not for the default backend" : null]),
      b.state,
      set,
      true,
    ),
    b.state === "stopped" ? on(h("button", { type: "button", "aria-label": "Stop again: " + name }, "Stop again"), { click: () => void set("stopped") }) : null,
  );
}

// ---- nodes -----------------------------------------------------------------

interface NodeUnavailableVersion {
  version_id: string;
  space?: string;
  number?: number;
  not_understood?: string;
}

interface NodeData {
  id: string;
  name: string;
  state: string;
  release: string;
  platform: string;
  pid: number;
  started_at: string;
  heartbeat_age_ms?: number;
  ended_at?: string;
  ended?: string;
  this?: boolean;
  storage?: string;
  warnings?: string[];
  drain_deadline?: string;
  drained_at?: string;
  empty?: boolean;
  instances?: number;
  unavailable_versions?: NodeUnavailableVersion[];
  differences?: { item: string; enforced: boolean }[];
  likeness?: string;
}

async function nodesScreen(mine: number, body: HTMLElement): Promise<void> {
  const at = route("admin", "nodes");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const message = h("p", { "aria-live": "polite" });
  mount(
    body,
    h("h2", null, "Nodes"),
    h(
      "p",
      null,
      "The members of the cluster; an installation with one node lists that node. Draining a node takes it out of the balancer: its instances end as others take their place and no new work starts there. A drain is a review on a page of the Hub, and it has no way back: a drained node is stopped and started again as a new member.",
    ),
    holder,
    message,
  );
  try {
    const answer = await call<{ nodes: NodeData[] }>("/api/v1/admin/nodes");
    if (stale(mine)) {
      return;
    }
    mount(holder, answer.nodes.length === 0 ? emptyState("There are no nodes.", "A node appears here when its Hub joins.") : nodesTable(answer.nodes, at, message));
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

function nodesTable(nodes: NodeData[], at: string, message: HTMLElement): HTMLElement {
  const deadline = h("input", { type: "text", id: "drain-deadline", "aria-label": "Deadline of a drain, for example 30m or 2h; empty for none" });
  const active = nodes.filter((n) => n.state === "active").length;
  const manage = may("server.nodes.manage");
  return h(
    "div",
    null,
    table(
      ["Name", "State", "Release", "Platform", "Process", "Started", "Heartbeat", "Storage", "Instances", "Notes", ...(manage ? ["Actions"] : [])],
      nodes.map((n) => [
        h("span", null, bdi(n.name), n.this === true ? " (this node)" : ""),
        nodeState(n),
        bdi(n.release),
        bdi(n.platform),
        String(n.pid),
        when(n.started_at),
        n.heartbeat_age_ms === undefined ? "" : String(Math.round(n.heartbeat_age_ms / 1000)) + " s ago",
        n.storage === undefined ? "" : words(n.storage),
        n.instances === undefined ? "" : String(n.instances),
        nodeNotes(n),
        ...(manage ? [nodeActions(n, active, deadline, at, message)] : []),
      ]),
    ),
    manage ? h("div", { class: "field" }, h("label", null, "Deadline of a drain (optional, for example 30m or 2h) ", deadline)) : null,
  );
}

// The state in words: whether the node drains, since when, until when, and
// whether nothing is left on it (DB-38).
function nodeState(n: NodeData): string {
  if (n.ended !== undefined) {
    return words(n.state) + ", " + words(n.ended);
  }
  if (n.state !== "draining") {
    return words(n.state);
  }
  const parts = [n.drained_at === undefined ? "Draining" : "Draining since " + when(n.drained_at)];
  parts.push(
    n.drain_deadline === undefined ? "no deadline" : "what is left stops at " + when(n.drain_deadline),
  );
  if (n.empty === true) {
    parts.push("nothing is left on it");
  }
  return parts.join(", ");
}

// A node that is active drains by a review, unless it is the last that is
// active: the Hub refuses that, so no button is offered.
function nodeActions(n: NodeData, active: number, deadline: HTMLElement, at: string, message: HTMLElement): HTMLElement {
  if (n.state !== "active") {
    return h("span", null, "");
  }
  if (active < 2) {
    return h("span", null, "The only active node: it cannot be drained.");
  }
  return on(h("button", { type: "button", "aria-label": "Drain " + visible(cut(n.name, 60)) }, "Drain"), {
    click: () => {
      const change: { kind: string; name: string; deadline?: string } = { kind: "node_drain", name: n.name };
      const given = (deadline as HTMLInputElement).value.trim();
      if (given !== "") {
        change.deadline = given;
      }
      void adminReview(change, at, message);
    },
  });
}

function nodeNotes(n: NodeData): string {
  const notes: string[] = [];
  for (const w of n.warnings ?? []) {
    notes.push(visible(cut(w, 200)));
  }
  for (const v of n.unavailable_versions ?? []) {
    const number = v.number === undefined ? "a version" : "version " + String(v.number);
    const which = v.space === undefined ? number : number + " of " + visible(cut(v.space, 60));
    notes.push(
      "Cannot run " +
        which +
        (v.not_understood === undefined ? "." : ": a newer release wrote its " + visible(cut(v.not_understood, 60)) + ", which this release cannot read."),
    );
  }
  for (const d of n.differences ?? []) {
    notes.push("Differs: " + visible(cut(d.item, 100)) + (d.enforced ? " (enforced)" : ""));
  }
  if (n.likeness !== undefined) {
    notes.push("Likeness: " + words(n.likeness));
  }
  return notes.join(" ");
}

// ---- images, interpreters and content types --------------------------------

interface ImageIdData {
  id: string;
  state: string;
  reason?: string;
  os: string;
  os_version: string;
  arch: string;
  spaces: number;
  versions: number;
  environments: number;
}

interface ImageData {
  name: string;
  reference: string;
  configured: boolean;
  current: ImageIdData | null;
  older: ImageIdData[];
}

async function imagesScreen(mine: number, body: HTMLElement): Promise<void> {
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  mount(body, h("h2", null, "Images"), h("p", null, "The images backends run content in, with each id stored versions still need. Read only."), holder);
  try {
    const rows = itemsOf(await call<Page<ImageData> | ImageData[]>("/api/v1/admin/images"));
    if (stale(mine)) {
      return;
    }
    const lines: Kid[][] = [];
    for (const image of rows) {
      const ids: [string, ImageIdData][] = [];
      if (image.current !== null) {
        ids.push(["Current", image.current]);
      }
      for (const older of image.older) {
        ids.push(["Older", older]);
      }
      if (ids.length === 0) {
        lines.push([bdi(image.name), bdi(image.reference), image.configured ? "" : "Not configured", "No id yet", "", "", ""]);
      }
      for (const [which, id] of ids) {
        lines.push([
          bdi(image.name),
          bdi(image.reference),
          image.configured ? which : which + ", not configured",
          bdi(id.id),
          id.state === "usable" ? "Usable" : "Unusable" + (id.reason === undefined ? "" : ": " + visible(cut(id.reason, 200))),
          bdi(id.os + " " + id.os_version + " " + id.arch),
          String(id.spaces) + " spaces, " + String(id.versions) + " versions, " + String(id.environments) + " environments",
        ]);
      }
    }
    mount(holder, lines.length === 0 ? emptyState("There are no images.", "The operator sets them in the Hub's configuration.") : table(["Name", "Reference", "Which", "Id", "State", "System", "Used by"], lines));
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

interface InterpretersData {
  python: { version: string }[];
  r: { version: string }[];
  tools: { name: string; version: string }[];
}

interface ContentTypeData {
  name: string;
  kind: string;
  api_version: number;
  definition_version: string;
  origin?: string;
  load_error?: string;
  unstable?: string[];
}

interface ContentTypesData {
  items: ContentTypeData[];
  skipped?: { file: string; error: string }[];
}

async function typesScreen(mine: number, body: HTMLElement): Promise<void> {
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  mount(body, h("h2", null, "Content types and interpreters"), h("p", null, "What the Hub can run. Read only: the operator's definitions are reloaded with the command line."), holder);
  try {
    const [interpreters, types] = await Promise.all([
      call<InterpretersData>("/api/v1/interpreters"),
      call<ContentTypesData>("/api/v1/content-types"),
    ]);
    if (stale(mine)) {
      return;
    }
    const versions = (list: { version: string }[]): string => (list.length === 0 ? "None" : list.map((v) => visible(cut(v.version, 40))).join(", "));
    mount(
      holder,
      h("h3", null, "Interpreters and tools"),
      table(
        ["What", "Versions"],
        [
          ["Python", versions(interpreters.python)],
          ["R", versions(interpreters.r)],
          ...interpreters.tools.map((t): Kid[] => [bdi(t.name), bdi(t.version)]),
        ],
      ),
      h("h3", null, "Content types"),
      types.items.length === 0
        ? emptyState("There are no content types.", "The operator sets them in the Hub's configuration.")
        : table(
            ["Name", "Kind", "Api", "Definition", "Origin", "Notes"],
            types.items.map((t) => [
              bdi(t.name),
              bdi(t.kind),
              String(t.api_version),
              bdi(t.definition_version),
              t.origin === "operator" ? "The operator's" : "Built in",
              visible(cut([...(t.unstable ?? []).map((u) => "Unstable: " + u), ...(t.load_error === undefined ? [] : [t.load_error])].join(" "), 300)),
            ]),
          ),
      (types.skipped ?? []).length === 0
        ? null
        : h(
            "p",
            { role: "alert", class: "problem" },
            "Definitions that were skipped: " + (types.skipped ?? []).map((s) => visible(cut(s.file, 80)) + " (" + visible(cut(s.error, 160)) + ")").join("; "),
          ),
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

// ---- the event log ---------------------------------------------------------

interface HubEventData {
  id: string;
  at: string;
  kind: string;
  reason?: string | null;
  actor?: string | null;
  space?: string | null;
  space_gone?: boolean;
  actor_gone?: boolean;
  detail: unknown;
}

const EVENT_WINDOWS: [string, number][] = [
  ["The last hour", 3_600_000],
  ["The last 24 hours", 86_400_000],
  ["The last 7 days", 7 * 86_400_000],
  ["All", 0],
];

// The events of the Hub, or of one galaxy: `path` is their address in the API.
async function eventsScreen(mine: number, body: HTMLElement, path = "events", title = "Event log", what = "What the Hub recorded, of every space and of its own."): Promise<void> {
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const more = h("button", { type: "button", hidden: true }, "Load more");
  const note = h("p", { "aria-live": "polite" });
  const search = h("input", { type: "text", id: "event-search", "aria-label": "Search in the events loaded" });
  const bar = h("p", null, "From: ");
  let window_ = 1;
  const rows: HubEventData[] = [];
  let next: string | null = null;
  const draw = (): void => {
    const needle = valueOf(search).toLowerCase();
    const shown = needle === "" ? rows : rows.filter((e) => eventText(e).toLowerCase().includes(needle));
    mount(
      holder,
      rows.length === 0
        ? emptyState("There are no events in this window.", next === null ? "Choose an earlier time." : "The Hub has not looked through all of them: load more.")
        : h("div", null, h("p", null, String(shown.length) + " of " + String(rows.length) + " events loaded, oldest first."), eventsTable(shown)),
    );
    more.hidden = next === null;
  };
  const load = async (fresh: boolean): Promise<void> => {
    if (fresh) {
      rows.length = 0;
      next = null;
      mount(holder, h("p", { "aria-busy": "true" }, "Loading."));
    }
    try {
      const [, span] = EVENT_WINDOWS[window_] ?? EVENT_WINDOWS[1] ?? ["", 0];
      const since = span === 0 ? "" : "&since=" + encodeURIComponent(new Date(Date.now() - span).toISOString());
      const after = next === null ? "" : "&after=" + encodeURIComponent(next);
      const answer = await call<Page<HubEventData>>("/api/v1/" + path + "?limit=100" + since + after);
      if (stale(mine)) {
        return;
      }
      rows.push(...answer.items);
      next = answer.next;
      draw();
    } catch (e) {
      if (!stale(mine)) {
        stopped(holder, e);
      }
    }
  };
  EVENT_WINDOWS.forEach(([label], index) => {
    add(
      bar,
      on(h("button", { type: "button", "aria-current": index === window_ ? "true" : false }, label), {
        click: () => {
          window_ = index;
          void load(true);
        },
      }),
    );
    add(bar, " ");
  });
  on(search, { input: draw });
  on(more, {
    click: () => {
      void load(false);
    },
  });
  mount(
    body,
    h("h2", null, title),
    h("p", null, what + " Searching looks only at the events loaded."),
    bar,
    h("div", { class: "field" }, h("label", null, "Search ", search)),
    holder,
    more,
    note,
  );
  await load(true);
}

function eventText(e: HubEventData): string {
  return [e.kind, eventWords(e) ?? "", e.actor ?? nobodyNamed(e), e.space ?? "", e.reason ?? "", JSON.stringify(e.detail ?? null)].join(" ");
}

// What an event of a galaxy, a volume or an owner tells beside its kind.
interface EventDetail {
  galaxy?: string;
  owner?: string;
  user?: string;
  kind?: string;
  name?: string;
  role_old?: { key: string; name?: string | null } | null;
  role_new?: { key: string; name?: string | null } | null;
  volume?: { name: string };
  space?: string;
  quota?: number;
  reason?: string;
  from?: { name?: string };
  to?: { name?: string };
}

// Who caused an event that names no account.
function nobodyNamed(e: HubEventData): string {
  return e.actor_gone === true ? "An account since deleted" : "The Hub";
}

// The event in a sentence, or null where its kind and its details must do.
function eventWords(e: HubEventData): string | null {
  const d = (e.detail ?? {}) as EventDetail;
  const by = e.actor ?? nobodyNamed(e);
  const galaxy = d.galaxy ?? "";
  const member = (d.kind === "group" ? "the group " : "") + (d.name ?? "");
  const volume = "the volume " + (d.volume?.name ?? "");
  const was = d.role_old?.name ?? d.role_old?.key;
  const is = d.role_new?.name ?? d.role_new?.key;
  switch (e.kind) {
    case "galaxy.created":
      return `${by} created the galaxy ${galaxy}, with ${d.owner} as its owner.`;
    case "galaxy.updated":
      return `${by} changed the title or the description of ${galaxy}.`;
    case "galaxy.bounds_changed":
      return `${by} changed the limits of ${galaxy}.`;
    case "galaxy.deleted":
      return `${by} deleted the galaxy ${galaxy}.`;
    case "galaxy.ownerless":
      return `${galaxy} has no owner now: ${d.user} was the last one.`;
    case "galaxy.member_changed":
      return is === undefined ? `${by} removed ${member} from ${galaxy}.` : was === undefined ? `${by} made ${member} a member of ${galaxy}, with the role ${is}.` : `${by} changed the role of ${member} in ${galaxy} from ${was} to ${is}.`;
    case "volume.created":
      return `${by} made ${volume}.`;
    case "volume.create_failed":
      return `It was not possible to make ${volume}.`;
    case "volume.resized":
      return `${by} changed ${volume}. Its storage limit is ${size(d.quota ?? 0)}.`;
    case "volume.deleted":
      return `${by} deleted ${volume}.`;
    case "volume.restored":
      return `${by} brought back ${volume}.`;
    case "volume.removed":
      return `The files of ${volume} are gone for good.`;
    case "volume.removal_delayed":
      return `The files of ${volume} could not be removed yet.`;
    case "volume.over_quota":
      return `What ${volume} holds is over its storage limit, or could not be measured.`;
    case "volume.mounted":
      return `${by} connected ${volume} to the space ${d.space}.`;
    case "volume.unmounted":
      return `${by} disconnected ${volume} from the space ${d.space}.`;
    case "space.offered":
      return `${by} offered the space to a person.`;
    case "space.offer_ended":
      return `The offer of the space ended: ${words(d.reason ?? "")}.`;
    case "space.owner_changed":
      return d.to?.name ? `${by} moved the space into the galaxy ${d.to.name}.` : d.from?.name ? `${by} owns the space now. It was in the galaxy ${d.from.name}.` : null;
    default:
      return null;
  }
}

function eventDetail(e: HubEventData): Kid {
  if (e.detail === null || e.detail === undefined) {
    return "";
  }
  const raw = h("code", null, visible(cut(JSON.stringify(e.detail), 300)));
  const said = eventWords(e);
  return said === null ? raw : h("div", null, visible(cut(said, 300)), h("details", null, h("summary", null, "Details"), raw));
}

function eventsTable(rows: HubEventData[]): HTMLElement {
  return table(
    ["When", "Event", "Space", "By", "Reason", "Detail"],
    rows.map((e) => [
      when(e.at),
      bdi(e.kind),
      e.space === null || e.space === undefined ? (e.space_gone === true ? "A space since deleted" : "") : bdi(e.space),
      e.actor === null || e.actor === undefined ? nobodyNamed(e) : bdi(e.actor),
      e.reason === null || e.reason === undefined ? "" : bdi(e.reason),
      eventDetail(e),
    ]),
    true,
  );
}

// ---- the server's status ---------------------------------------------------

interface StatusData {
  node: { id: string; host: string; platform: string };
  backend: { name: string; kind: string; ready: boolean; protections: { name: string; present: boolean; required: boolean; pending?: boolean; held_missing?: string }[] };
  database: { kind: string; available: boolean; schema_version: number };
  versions: { hub: string; api: string[]; project_schema: number[]; plan: number; uv: string | null; renv: string | null };
  host_budget: { instances: number; max_instances: number; memory: string | number; max_memory: string | number | null };
  content_mode: string;
  warnings: string[];
  // The parts the Hub did not read (the gate of hub.lock was shut, or the read did not answer in time): their
  // values below are not known, and the warnings say why.
  unknown?: string[];
  backends?: BackendData[];
  environments_held?: { key: string; backend: string | null; code: string; message: string; since: string; tries: number }[];
}

async function statusScreen(mine: number, body: HTMLElement): Promise<void> {
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  mount(body, h("h2", null, "Server status"), holder);
  try {
    const s = await call<StatusData>("/api/v1/admin/status");
    if (stale(mine)) {
      return;
    }
    const pair = (name: string, value: Kid): Kid[] => [name, value];
    const unread = (part: string): boolean => (s.unknown ?? []).includes(part);
    mount(
      holder,
      s.warnings.length === 0
        ? h("p", null, "No warnings.")
        : h("div", { role: "alert", class: "problem" }, h("ul", null, ...s.warnings.map((w) => h("li", null, visible(cut(w, 400)))))),
      h("h3", null, "The Hub"),
      table(
        ["Part", "Value"],
        [
          pair("Version", bdi(s.versions.hub)),
          pair("Api versions", bdi(s.versions.api.join(", "))),
          pair("Project schemas", bdi(s.versions.project_schema.join(", "))),
          pair("Plan version", String(s.versions.plan)),
          pair("uv", unread("versions.uv") ? "Unknown" : s.versions.uv === null ? "Not found" : bdi(s.versions.uv)),
          pair("renv", s.versions.renv === null ? "Not found" : bdi(s.versions.renv)),
          pair("Content mode", bdi(s.content_mode)),
          pair("Database", unread("database") ? h("span", null, bdi(s.database.kind), ", unknown, schema " + String(s.database.schema_version)) : h("span", null, bdi(s.database.kind), s.database.available ? ", available" : ", not available", ", schema " + String(s.database.schema_version))),
          pair("This node", h("span", null, bdi(s.node.id), " on ", bdi(s.node.host), ", ", bdi(s.node.platform))),
          pair("Instances", String(s.host_budget.instances) + " of at most " + String(s.host_budget.max_instances)),
          pair("Memory", h("span", null, bdi(String(s.host_budget.memory)), s.host_budget.max_memory === null ? "" : " of at most ", s.host_budget.max_memory === null ? null : bdi(String(s.host_budget.max_memory)))),
        ],
      ),
      h("h3", null, "The default backend " + visible(cut(s.backend.name, 60)) + " (" + visible(cut(s.backend.kind, 60)) + ")"),
      h("p", null, s.backend.ready ? "It can start instances." : "It cannot start instances: a required protection is missing."),
      table(
        ["Protection", "In effect", "Required", "Notes"],
        s.backend.protections.map((p) => [
          bdi(p.name),
          p.present ? "Yes" : p.pending === true ? "Pending" : "No",
          p.required ? "Yes" : "No",
          p.held_missing === undefined ? "" : visible(cut(p.held_missing, 200)),
        ]),
      ),
      unread("backends") ? h("p", null, "The backends were not read: what they show is not known.") : null,
      ...(s.backends ?? []).map((b) => kubernetesPanel(b)),
      (s.environments_held ?? []).length === 0
        ? null
        : h(
            "div",
            null,
            h("h3", null, "Environments held back"),
            table(
              ["Environment", "Backend", "Why", "Since", "Tries"],
              (s.environments_held ?? []).map((e) => [
                bdi(e.key),
                e.backend === null ? "" : bdi(e.backend),
                visible(cut(e.code + ": " + e.message, 300)),
                when(e.since),
                String(e.tries),
              ]),
            ),
          ),
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}
