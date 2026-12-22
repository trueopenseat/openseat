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
  endpoints?: { authorize_url?: string; token_url?: string; userinfo_url?: string };
  client_id: string;
  scopes: string[];
  redirect_uri: string;
  connections?: number;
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

// A text input with its label, in the shape the forms of the Administration have.
function field(label: string, id: string, kind: "text" | "password", value: string = ""): [HTMLElement, HTMLElement] {
  const input = h("input", { type: kind, id, "aria-label": label, value });
  return [h("div", { class: "field" }, h("label", null, label + " ", input)), input];
}

async function integrationsScreen(mine: number, body: HTMLElement): Promise<void> {
  const at = route("admin", "integrations");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const message = h("p", { "aria-live": "polite" });
  mount(
    body,
    h("h2", null, "Integrations"),
    h("p", null, "An integration is an OAuth client of another service that users connect their accounts to. Every change is a review on a page of the Hub; the client secret is sealed there and never shown."),
    holder,
    message,
    h(
      "div",
      null,
      createIntegrationForm("GitHub", "github", [], at, message),
      createIntegrationForm("GitLab", "gitlab", ["base_url"], at, message),
      createIntegrationForm(
        "another OAuth 2 service",
        "oauth2",
        ["authorize_url", "token_url", "userinfo_url", "revoke_url", "account_id_field", "account_name_field"],
        at,
        message,
      ),
    ),
  );
  try {
    const answer = await call<Page<IntegrationRow> | IntegrationRow[]>("/api/v1/integrations");
    if (stale(mine)) {
      return;
    }
    const rows = itemsOf(answer);
    mount(holder, rows.length === 0 ? emptyState("There are no integrations.", "Create one here.") : integrationsTable(rows, at, message));
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

function integrationsTable(rows: IntegrationRow[], at: string, message: HTMLElement): HTMLElement {
  return table(
    ["Name", "Display name", "Template", "Kind", "Client id", "Scopes", "Redirect address", "Actions"],
    rows.map((i) => [
      bdi(i.name),
      bdi(i.display_name),
      i.template,
      i.kind === "service" ? "Service (one identity)" : "Users connect their own",
      bdi(i.client_id),
      i.scopes.length === 0 ? "None" : bdi(i.scopes.join(" ")),
      h("code", null, visible(cut(i.redirect_uri, 200))),
      integrationActions(i, at, message),
    ]),
  );
}

function integrationActions(i: IntegrationRow, at: string, message: HTMLElement): HTMLElement {
  const [nameField, display] = field("Display name", "display-" + i.name, "text", i.display_name);
  const [scopeField, scopes] = field("Scopes", "scopes-" + i.name, "text", i.scopes.join(" "));
  const [secretField, secret] = field("New client secret (leave empty to keep it)", "secret-" + i.name, "password");
  const change = on(h("button", { type: "button" }, "Review the change"), {
    click: () => {
      const update: { display_name?: string; scopes?: string[]; client_secret?: string } = {};
      if (valueOf(display) !== i.display_name) {
        update.display_name = valueOf(display);
      }
      const wanted = scopesOf(scopes);
      if (wanted.slice().sort().join(" ") !== i.scopes.slice().sort().join(" ")) {
        update.scopes = wanted;
      }
      const given = (secret as HTMLInputElement).value;
      if (given !== "") {
        update.client_secret = given;
      }
      if (Object.keys(update).length === 0) {
        mount(message, "Nothing is different from what the integration has.");
        return;
      }
      void adminReview({ kind: "integration_update", name: i.name, update }, at, message).then(() => {
        (secret as HTMLInputElement).value = "";
      });
    },
  });
  return h(
    "span",
    null,
    h("details", null, h("summary", null, "Change " + visible(cut(i.name, 60))), nameField, scopeField, secretField, h("p", null, change)),
    on(h("button", { type: "button", "aria-label": "Delete " + visible(cut(i.name, 60)) }, "Delete"), {
      click: () => {
        void adminReview({ kind: "integration_delete", name: i.name }, at, message);
      },
    }),
  );
}

// The form that registers one integration of a template. `extra` are the
// addresses and fields that template takes, by the names of the API.
function createIntegrationForm(label: string, template: string, extra: string[], at: string, message: HTMLElement): HTMLElement {
  const [nameField, name] = field("Name (lower-case letters, digits and -)", "new-integration-" + template + "-name", "text");
  const [displayField, display] = field("Display name (optional)", "new-integration-" + template + "-display", "text");
  const [idField, clientId] = field("Client id", "new-integration-" + template + "-client", "text");
  const [secretField, secret] = field("Client secret", "new-integration-" + template + "-secret", "password");
  const [scopeField, scopes] = field("Scopes", "new-integration-" + template + "-scopes", "text");
  const inputs: { [key: string]: HTMLElement } = {};
  const extras = extra.map((key) => {
    const [wrapper, input] = field(key.replace(/_/g, " "), "new-integration-" + template + "-" + key, "text");
    inputs[key] = input;
    return wrapper;
  });
  const create = (kind: string, text: string): HTMLElement =>
    on(h("button", { type: "button" }, text), {
      click: () => {
        const integration: { [key: string]: unknown } = {
          name: valueOf(name),
          template,
          kind,
          client_id: valueOf(clientId),
          client_secret: (secret as HTMLInputElement).value,
          scopes: scopesOf(scopes),
        };
        if (valueOf(display) !== "") {
          integration.display_name = valueOf(display);
        }
        for (const key of extra) {
          const input = inputs[key];
          if (input !== undefined && valueOf(input) !== "") {
            integration[key] = valueOf(input);
          }
        }
        void adminReview({ kind: "integration_create", integration }, at, message).then(() => {
          (secret as HTMLInputElement).value = "";
        });
      },
    });
  return h(
    "details",
    null,
    h("summary", null, "Register " + label),
    h("p", null, "You agree to the change on a page of the Hub, which does not show the secret."),
    nameField,
    displayField,
    idField,
    secretField,
    scopeField,
    ...extras,
    h(
      "p",
      null,
      ...(template === "oauth2"
        ? [create("user", "Review: users connect their own accounts"), " ", create("service", "Review: one identity of its own")]
        : [create("user", "Review the registration")]),
    ),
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
  return table(
    ["Name", "Kind", "State", "Spaces", "Instances", "Notes", "Protections", "Actions"],
    rows.map((b) => [
      bdi(b.name),
      bdi(b.kind),
      words(b.state),
      unreadOf(b, "database") ? "Unknown" : String(b.spaces),
      unreadOf(b, "database") ? "Unknown" : String(b.instances),
      backendNotes(b),
      protectionsOf(b),
      backendActions(b, at, message),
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
  return h("span", null, notes.length === 0 ? "None" : notes.join(" "));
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

// One button for each state a backend can be set to. The Hub refuses what it
// refuses (the default backend closed, the state it has already).
function backendActions(b: BackendData, at: string, message: HTMLElement): HTMLElement {
  const button = (label: string, state: string): HTMLElement =>
    on(h("button", { type: "button", "aria-label": label + " " + visible(cut(b.name, 60)) }, label), {
      click: () => {
        void adminReview({ kind: "backend_state", name: b.name, state }, at, message);
      },
    });
  return h("span", null, button("Open", "open"), " ", button("Close", "closed"), " ", button("Stop", "stopped"));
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
  return h(
    "div",
    null,
    table(
      ["Name", "State", "Release", "Platform", "Process", "Started", "Heartbeat", "Storage", "Instances", "Notes", "Actions"],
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
        nodeActions(n, active, deadline, at, message),
      ]),
    ),
    h("div", { class: "field" }, h("label", null, "Deadline of a drain (optional, for example 30m or 2h) ", deadline)),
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
  detail: unknown;
}

const EVENT_WINDOWS: [string, number][] = [
  ["The last hour", 3_600_000],
  ["The last 24 hours", 86_400_000],
  ["The last 7 days", 7 * 86_400_000],
  ["All", 0],
];

async function eventsScreen(mine: number, body: HTMLElement): Promise<void> {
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
        ? emptyState("There are no events in this window.", "Choose an earlier time.")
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
      const answer = await call<Page<HubEventData>>("/api/v1/events?limit=100" + since + after);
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
    h("h2", null, "Event log"),
    h("p", null, "What the Hub recorded, of every space and of its own. Searching looks only at the events loaded."),
    bar,
    h("div", { class: "field" }, h("label", null, "Search ", search)),
    holder,
    more,
    note,
  );
  await load(true);
}

function eventText(e: HubEventData): string {
  return [e.kind, e.actor ?? "", e.space ?? "", e.reason ?? "", JSON.stringify(e.detail ?? null)].join(" ");
}

function eventsTable(rows: HubEventData[]): HTMLElement {
  return table(
    ["When", "Event", "Space", "By", "Reason", "Detail"],
    rows.map((e) => [
      when(e.at),
      bdi(e.kind),
      e.space === null || e.space === undefined ? (e.space_gone === true ? "A space since deleted" : "") : bdi(e.space),
      e.actor === null || e.actor === undefined ? "The Hub" : bdi(e.actor),
      e.reason === null || e.reason === undefined ? "" : bdi(e.reason),
      e.detail === null || e.detail === undefined ? "" : h("code", null, visible(cut(JSON.stringify(e.detail), 300))),
    ]),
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
