// The screens: the list of spaces, and a space's page (status, versions,
// deployments, logs), read only. Every screen has an address in the
// fragment (`#/...`), so that it can be linked and reloaded. Every string
// that came from the API goes through `h` as text.

interface SpaceRow {
  id?: string;
  name: string;
  title: string | null;
  state: string;
  url: string;
  owner: string;
  visibility: string;
  type: string;
  kind?: string;
  my_role?: string | null;
  // What the signed-in person may do in the space; read by `can`.
  my_permissions?: string[];
  active_version: number | null;
  created_at: string;
  updated_at: string;
  // Present for the owner only: the state the space is in, as the owner's
  // approval counts it.
  owner_approval?: { current_state?: string } | null;
  // Of a space that a galaxy owns: its name, what the person may do in it
  // (nothing for who may not open it), and the volumes the space uses.
  galaxy?: string;
  my_galaxy_permissions?: string[];
  mounts?: { volume: string; path: string; read_only: boolean }[];
}

interface InstanceRow {
  id: string;
  version: number;
  state: string;
  slots_in_use: number;
  slots: number;
  started_at: string;
  // Whether the instance runs the space's current settings (absent: the Hub
  // does not say).
  spec_current?: boolean;
  pod?: { name: string; phase?: string; restarts?: number; created_at: string; seen_at: string; stale?: boolean; node?: string };
}

interface VersionRow {
  number: number;
  active: boolean;
  interpreter_version: string | null;
  // Absent for a version that runs with an interpreter.
  program?: ProgramData | null;
  trigger: string;
  created_at: string;
  source?: { repository?: string; ref?: string; commit?: string } | null;
  // Set when a newer release wrote the version: it is listed and not activated.
  not_understood?: string | null;
}

interface DeploymentRow {
  id: string;
  state: string;
  phase: string | null;
  version: number | null;
  user: string;
  created_at: string;
  finished_at: string | null;
  error?: { code?: string; message?: string } | null;
}

interface LogLineData {
  at: string;
  instance: string;
  stream: string;
  text: string;
}

const MAX_LINES = 2000;
const LINE_CUT = 1000;

let stopCurrent: (() => void) | null = null;
// Counts the moves from screen to screen. A screen that waited for the Hub
// while the person moved on must not draw, and must not start a stream.
let screenCount = 0;

function stale(mine: number): boolean {
  return mine !== screenCount;
}

function root(): HTMLElement {
  const el = document.getElementById("view");
  if (el === null) {
    throw new Error("the page has no place for a screen");
  }
  return el;
}

// The tab's title is the name of the product's application, behind what the
// screen is. Every part is foreign text or may be: it is cut and made visible.
const APPLICATION = "OpenSeat dashboard";

function setTitle(...parts: string[]): void {
  document.title = [...parts.map((part) => visible(cut(part, 80))), APPLICATION].join(" \u00b7 ");
}

// The parts of a screen's title, from its address.
function titleOf(parts: string[]): string[] {
  const [first, name, tab] = parts;
  if (first === "admin") {
    // A part the person may not read has no name: `adminScreen` then sets the
    // title of "Not found".
    return [adminPart(name)?.[2] ?? "", "Administration"];
  }
  if (first === "spaces" && name !== undefined) {
    const label = TABS.find(([key]) => key === (tab ?? "status"));
    // A part the space does not show is the status (see `spaceScreen`).
    return [label === undefined ? "Status" : label[1], name];
  }
  if (first === "galaxies") {
    // The page of a galaxy names its part when it knows what it shows.
    return name === undefined ? ["Galaxies"] : ["Galaxy", name];
  }
  return [first === "tokens" ? "Tokens" : "Spaces"];
}

// The code of a refusal: a link to its entry in the documentation when it has
// the form of a code, otherwise the text, made visible and cut.
function codeLink(code: string): Kid {
  if (CODE_FORM.test(code)) {
    return link(TROUBLESHOOTING + codeAnchor(code), code);
  }
  return visible(cut(code, 60));
}

// A refusal of the Hub in words: its message, its code in brackets, and what
// to do about it.
// What to do to have a version: the one line that every list of a space with
// nothing deployed gives.
// Only a person who may deploy to the space is told how; the others read the
// reason alone.
function deployLine(): Kid[] {
  return ["Deploy one with ", command("openseat deploy"), " from the project's folder."];
}

function deployLineFor(space: SpaceRow): Kid[] {
  return can(space, "space.deploy") ? deployLine() : [];
}

// How much of a message stands in a line, and the most that is shown of one.
const SHORT_MESSAGE = 400;
const WHOLE_MESSAGE = 20_000;

// A message of the Hub. What fits in a line is the line. Of a longer one, or
// one with several lines (such as code to copy), the line is the beginning,
// and the whole stands below it with its line breaks, as text: closed when it
// is long. A `details` opens with the keyboard, and the text scrolls with it.
function messageParts(message: string): { line: string; whole: Kid } {
  const text = message.replace(/\r\n/g, "\n").trimEnd();
  const first = text.split("\n", 1)[0] ?? "";
  const line = visible(cut(first, SHORT_MESSAGE));
  const short = cut(text, SHORT_MESSAGE) === text;
  if (short && first === text) {
    return { line, whole: null };
  }
  const shown = cut(text, WHOLE_MESSAGE);
  const lines = shown.split("\n").map(visible).join("\n");
  const whole = h(
    "details",
    { class: "message", open: short },
    h("summary", null, "The whole message"),
    h("pre", { class: "log", role: "region", tabindex: "0", "aria-label": "The whole message" }, lines),
    shown === text ? null : h("p", null, "The message is longer: only its beginning is shown."),
  );
  return { line, whole };
}

function failureParts(e: unknown): Kid[] {
  const f = e as Partial<ApiFailure>;
  if (typeof f.status === "number" && typeof f.message === "string") {
    const code = typeof f.code === "string" ? f.code : "";
    const hint = hintFor(f.status, code);
    const { line, whole } = messageParts(f.message);
    return [
      line,
      code === "" ? null : " (",
      code === "" ? null : codeLink(code),
      code === "" ? null : ")",
      hint === null ? null : " " + hint,
      whole,
    ];
  }
  return ["Something went wrong."];
}

// The same words as plain text, for the assertive region and the sign-in
// problems.
function failureText(e: unknown): string {
  const f = e as Partial<ApiFailure>;
  if (typeof f.status === "number" && typeof f.message === "string") {
    const code = typeof f.code === "string" ? f.code : "";
    const hint = hintFor(f.status, code);
    return (
      messageParts(f.message).line +
      (code === "" ? "" : " (" + visible(cut(code, 60)) + ")") +
      (hint === null ? "" : " " + hint)
    );
  }
  return "Something went wrong.";
}

// A screen that could not be drawn: the words in its place, for everyone who
// sees the page, and once more in the page's assertive region, so that a
// screen reader says them without being asked. The visible copy has no role,
// so nothing is said twice. `before` is what the place shows ahead of them.
function stopped(place: Element, e: unknown, ...before: Kid[]): void {
  mount(place, ...before, failed(e));
  // Several parts of one screen can fail: each adds its words. `show()` empties
  // the region at the next screen.
  const alert = document.getElementById("alert");
  if (alert !== null) {
    add(alert, h("p", null, failureText(e)));
  }
}

function failed(e: unknown): HTMLElement {
  const again = (e as Partial<ApiFailure>).code === "auth.fresh_signin_required" ? [" ", freshSignInButton()] : [];
  return h("div", { class: "problem" }, ...failureParts(e), ...again);
}

// With `stack` a row is a block of its own on a narrow screen, where the cells
// carry their names and nothing waits beside the screen.
function table(head: string[], rows: Kid[][], stack = false): HTMLElement {
  return h(
    "div",
    { class: stack ? "scroll stack" : "scroll", role: "region", "aria-label": "Table", tabindex: "0" },
    h(
      "table",
      null,
      h("thead", null, h("tr", null, ...head.map((name) => h("th", { scope: "col" }, name)))),
      h("tbody", null, ...rows.map((cells) => h("tr", null, ...cells.map((cell, i) => h("td", { "data-name": stack && i > 0 && (head[i] ?? "") }, cell))))),
    ),
  );
}

function stateMark(state: string): HTMLElement {
  return h("span", { class: "state", "data-state": state }, stateWords(state));
}

// ---- the list --------------------------------------------------------------

// The filters of the list. The Hub's list has its own search (`q`) and its own
// "mine" (`owner`); the states are told apart here, on the rows that are
// loaded, so a screen that is filtered says so when more pages wait.
type ListFilter = "all" | "running" | "attention" | "mine";
const LIST_FILTERS: [ListFilter, string][] = [
  ["all", "All"],
  ["running", "Running"],
  ["attention", "Needs attention"],
  ["mine", "Mine"],
];
const RUNNING_STATES = ["starting", "serving", "at_capacity", "ready", "running"];
const ATTENTION_STATES = ["crash_loop", "platform_changed", "at_capacity"];

function fitsFilter(row: SpaceRow, filter: ListFilter): boolean {
  switch (filter) {
    case "running":
      return RUNNING_STATES.includes(row.state);
    case "attention":
      return ATTENTION_STATES.includes(row.state);
    default:
      return true;
  }
}

// What the list says about itself, honestly: how many rows are here, and that
// more are waiting when they are.
function listSummary(rows: SpaceRow[], shown: number, filter: ListFilter, more: boolean): string {
  const noun = (n: number): string => String(n) + (n === 1 ? " space" : " spaces");
  const attention = rows.filter((r) => ATTENTION_STATES.includes(r.state)).length;
  let text = noun(rows.length) + (more ? " on this page so far." : ".");
  if (filter === "running" || filter === "attention") {
    text = String(shown) + " of " + noun(rows.length) + " loaded" + (more ? " (on this page so far)." : ".");
  }
  if (attention > 0 && filter !== "attention") {
    text += " " + String(attention) + (attention === 1 ? " needs attention." : " need attention.");
  }
  return text;
}

async function listScreen(mine: number): Promise<void> {
  const view = root();
  mount(view, h("h1", null, "Spaces"), h("p", { "aria-busy": "true" }, "Loading."));
  let rows: SpaceRow[] = [];
  let next: string | null = null;
  let filter: ListFilter = "all";
  let query = "";
  let generation = 0;
  const more = h("button", { type: "button", hidden: true }, "Load more");
  const holder = h("div", null);
  const sub = h("p", { class: "sub", "aria-live": "polite" }, "");
  const search = h("input", { type: "text", id: "find", placeholder: "Search spaces", "aria-label": "Search spaces", autocomplete: "off" });
  const filters = LIST_FILTERS.map(([key, label]) =>
    on(h("button", { type: "button" }, label), {
      click: () => {
        filter = key;
        void load();
      },
    }),
  );
  const markFilters = (): void => {
    filters.forEach((b, i) => markCurrent(b, LIST_FILTERS[i]?.[0] === filter));
  };
  const draw = (): void => {
    const shown = rows.filter((r) => fitsFilter(r, filter));
    let body: HTMLElement;
    if (rows.length === 0 && query === "" && filter !== "mine") {
      body = may("server.spaces.create")
        ? emptyState("You have no spaces.", ...deployLine())
        : emptyState("You have no spaces.", "Ask the owner of a space to give you access.");
    } else if (shown.length === 0) {
      body = emptyState(
        "No space matches.",
        next === null ? "Change the search or the filter." : "More spaces are on the next page: load more to look further.",
      );
    } else {
      body = spacesList(shown);
    }
    mount(holder, body);
    mount(sub, listSummary(rows, shown.length, filter, next !== null));
    markFilters();
    more.hidden = next === null;
  };
  const fetchPage = async (mineGeneration: number): Promise<void> => {
    try {
      const after = next === null ? "" : "&after=" + encodeURIComponent(next);
      const q = query === "" ? "" : "&q=" + encodeURIComponent(query);
      const owner = filter === "mine" ? "&owner=" + encodeURIComponent(signedInName) : "";
      const answer = await call<Page<SpaceRow>>("/api/v1/spaces?limit=50" + after + q + owner);
      if (stale(mine) || mineGeneration !== generation) {
        return;
      }
      rows.push(...answer.items);
      next = answer.next;
      draw();
    } catch (e) {
      if (!stale(mine) && mineGeneration === generation) {
        stopped(holder, e);
      }
    }
  };
  // A new search or a new owner starts the list again; the other filters only
  // choose among the rows that are here.
  let loadedFor = "";
  const load = async (): Promise<void> => {
    const key = (filter === "mine" ? "mine" : "") + "|" + query;
    if (key === loadedFor && rows.length > 0) {
      draw();
      return;
    }
    loadedFor = key;
    generation += 1;
    rows = [];
    next = null;
    await fetchPage(generation);
  };
  on(more, {
    click: () => {
      void fetchPage(generation);
    },
  });
  on(search, {
    input: () => {
      query = (search as HTMLInputElement).value.trim();
      void load();
    },
  });
  const publish = may("server.spaces.create")
    ? h(
        "details",
        { class: "deploy" },
        h("summary", { class: "btn p" }, icon("up"), "Deploy an app"),
        h(
          "div",
          { class: "card" },
          h("p", null, "Deploy from the folder of the project:"),
          h("p", null, command("openseat deploy")),
          h("p", { class: "sub" }, "The command line signs in once, and then deploys the folder."),
        ),
      )
    : null;
  mount(
    view,
    h("div", { class: "top" }, h("div", null, h("h1", null, "Spaces"), sub), publish),
    h(
      "div",
      { class: "bar" },
      h("div", { class: "find" }, icon("find"), search),
      h("div", { class: "seg", role: "group", "aria-label": "Show" }, ...filters),
    ),
    holder,
    more,
  );
  markFilters();
  await load();
}

// `action` adds a button to the end of a row, for the rows that have one.
function spacesList(rows: SpaceRow[], action?: (space: SpaceRow) => HTMLElement | null): HTMLElement {
  return h(
    "ul",
    { class: "card" },
    ...rows.map((s) => {
      const open = addressLink(s.url) === null ? null : openButton(s);
      return h(
        "li",
        { class: action ? "row wide" : "row" },
        tile(s.title, s.name),
        h(
          "div",
          null,
          h("a", { href: route("spaces", s.name), class: "nm-link" }, h("span", { class: "nm" }, bdi(s.title === null || s.title === "" ? s.name : s.title))),
          h("span", { class: "mt" }, words(s.type), " · ", bdi(s.name)),
        ),
        h("div", null, stateMark(s.state)),
        h(
          "div",
          { class: "h" },
          h("span", { class: "nm" }, s.active_version === null ? "Nothing deployed" : "Version " + String(s.active_version)),
          h("span", { class: "mt" }, "Changed " + when(s.updated_at).slice(0, 10)),
        ),
        h("div", null, open, action?.(s)),
      );
    }),
  );
}

// The button that opens the app itself: a link to its address, which the page
// checks before it draws it. Its name says which app.
function openButton(space: SpaceRow): HTMLElement | null {
  const checked = checkedHref(space.url);
  if (checked === null || checked.startsWith("#") || !ADDRESSES.has(new URL(checked).protocol)) {
    return null;
  }
  const name = space.title === null || space.title === "" ? space.name : space.title;
  return h("a", { href: checked, class: "btn s", "aria-label": "Open " + visible(cut(name, 100)) }, "Open");
}

// ---- a space ---------------------------------------------------------------

const TABS: [string, string][] = [
  ["status", "Status"],
  ["versions", "Versions"],
  ["settings", "Settings"],
  ["secrets", "Secrets"],
  ["access", "Access"],
  ["integrations", "Integrations"],
  ["deployments", "Deployments"],
  ["logs", "Logs"],
  ["runs", "Runs"],
  ["schedule", "Schedule"],
  ["params", "Parameters"],
  ["addresses", "Addresses"],
  ["source", "Source"],
  ["mail", "Mail"],
  ["notify", "Notifications"],
];

// The content types whose runs publish a document: a run of one takes no
// values (the Hub refuses them with `params.use_variant`).
const DOCUMENT_TYPES = ["quarto", "rmarkdown", "static"];

function isDocument(space: SpaceRow): boolean {
  return space.kind === "job" && DOCUMENT_TYPES.includes(space.type);
}

// The tabs a space shows (DB-36): those of its kind, for what the person may
// read. A service has no runs, schedule or parameters.
// Every screen of a space, with the permission the Hub asks for the reads it
// is made of (the route table), and whether only a job has it. A screen is
// listed here or it is not drawn: a new screen must be decided.
const READERS: { [key: string]: { perm: SpacePermission; job?: true } } = {
  status: { perm: "space.open" },
  versions: { perm: "space.deployments.read" },
  settings: { perm: "space.settings.read" },
  secrets: { perm: "space.settings.read" },
  access: { perm: "space.access.read" },
  integrations: { perm: "space.settings.read" },
  deployments: { perm: "space.deployments.read" },
  logs: { perm: "space.logs.read" },
  runs: { perm: "space.runs.read", job: true },
  schedule: { perm: "space.settings.read", job: true },
  params: { perm: "space.open", job: true },
  addresses: { perm: "space.access.read" },
  source: { perm: "space.settings.read" },
  mail: { perm: "space.settings.read" },
  notify: { perm: "space.settings.read" },
};

function tabsOf(space: SpaceRow): [string, string][] {
  return TABS.filter(([key]) => {
    const reader = READERS[key];
    return reader !== undefined && (!reader.job || space.kind === "job") && can(space, reader.perm);
  });
}

// What a part says in place of the buttons the person has no permission for.
function notLet(what: string): string {
  return "Your role in this space does not let you " + what + ".";
}

// The caller's role in a space, for the line "Your role" of the status and for
// nothing else: buttons and tabs ask `can`. The space's own answer does not
// carry it; the list does (absent when no seeded role fits), and it can be
// asked for one space by its id. A role that cannot be learned is none.
async function roleIn(space: SpaceRow): Promise<string | null> {
  if (space.id === undefined) {
    return null;
  }
  try {
    const answer = await call<Page<SpaceRow>>("/api/v1/spaces?limit=1&id=" + encodeURIComponent(space.id));
    const row = answer.items.find((r) => r.name === space.name);
    return row?.my_role ?? null;
  } catch {
    return null;
  }
}

// The five parts of a space (FE-38) and the screens each holds (FE-39). A part
// is drawn when it holds a screen the Hub would give this person; a screen the
// Hub would refuse them is not drawn, though its address still shows the
// Hub's refusal.
const PARTS: [string, string, string[]][] = [
  ["overview", "Overview", ["status"]],
  ["deploys", "Deploys", ["versions", "deployments", "source", "runs", "schedule"]],
  ["logs", "Logs", ["logs"]],
  ["access", "Access", ["access", "addresses"]],
  ["settings", "Settings", ["settings", "params", "secrets", "integrations", "mail", "notify"]],
];
function partsOf(space: SpaceRow, name: string, tab: string): HTMLElement[] {
  // A screen that is not drawn is still the one shown when its address is typed.
  const drawn = tabsOf(space).map(([key]) => key);
  if (!drawn.includes(tab)) {
    drawn.push(tab);
  }
  const labelOf = (key: string): string => TABS.find(([k]) => k === key)?.[1] ?? key;
  const links = PARTS.map(([key, label, keys]) => ({ key, label, tabs: keys.filter((k) => drawn.includes(k)) })).filter(
    (part) => part.tabs.length > 0,
  );
  const current = links.find((part) => part.tabs.includes(tab));
  const nav = h(
    "nav",
    { "aria-label": "Parts of the space" },
    h(
      "div",
      { class: "tabs" },
      ...links.map((part) =>
        h(
          "a",
          { href: route("spaces", name, part.tabs[0] ?? "status"), "aria-current": part === current ? "true" : false },
          part.label,
        ),
      ),
    ),
  );
  // The links of each part. A row is drawn for the part that is shown when it
  // has more than one; the others wait, hidden.
  const rows = links
    .map((part) =>
      h(
        "nav",
        { class: "more", "aria-label": "More of " + part.label, hidden: part !== current || part.tabs.length < 2 },
        ...part.tabs.map((key) =>
          h("a", { href: route("spaces", name, key), "aria-current": key === tab ? "page" : false }, labelOf(key)),
        ),
      ),
    );
  return [nav, ...rows];
}

// The address as plain text: its host. The button beside the header is the link.
function addressText(address: string): Kid {
  const checked = checkedHref(address);
  if (checked === null || checked.startsWith("#") || !ADDRESSES.has(new URL(checked).protocol)) {
    return null;
  }
  return h("span", { class: "m" }, bdi(new URL(checked).host));
}

// The button that opens the app itself, when it has an address.
function openApp(space: SpaceRow): HTMLElement | null {
  const checked = checkedHref(space.url);
  if (checked === null || checked.startsWith("#") || !ADDRESSES.has(new URL(checked).protocol)) {
    return null;
  }
  return h("a", { href: checked, class: "btn p" }, "Open app", icon("out"));
}

async function spaceScreen(mine: number, name: string, tab: string, id: string | null): Promise<void> {
  const view = root();
  mount(view, h("p", { "aria-busy": "true" }, "Loading."));
  let space: SpaceRow;
  try {
    space = await call<SpaceRow>("/api/v1/spaces/" + encodeURIComponent(name));
    space.my_role = await roleIn(space);
  } catch (e) {
    if (!stale(mine)) {
      stopped(view, e, link(route(), "All spaces"));
    }
    return;
  }
  if (stale(mine)) {
    return;
  }
  const body = h("div", { id: "tab" });
  const shown = tabsOf(space);
  // A tab the space does not show is no screen of it: the status is.
  if (!shown.some(([key]) => key === tab) && ["runs", "schedule", "params", "notify", "settings", "secrets", "access", "integrations"].includes(tab)) {
    tab = "status";
    id = null;
  }
  // The title names the part that is shown, which may not be the one asked for.
  const shownTab = TABS.find(([key]) => key === tab);
  setTitle(shownTab === undefined ? "Status" : shownTab[1], name);
  const open = openApp(space);
  mount(
    view,
    h("a", { href: route(), class: "crumb" }, icon("back"), "All spaces"),
    h(
      "div",
      { class: "top" },
      h(
        "div",
        { class: "head" },
        tile(space.title, space.name),
        h(
          "div",
          null,
          h("h1", null, bdi(space.title === null || space.title === "" ? space.name : space.title)),
          h(
            "p",
            { class: "sub" },
            stateMark(space.state),
            " ",
            ...(spaceStateWords(space.state) === "" ? [] : [spaceStateWords(space.state), " "]),
            space.title === null || space.title === "" ? null : h("span", { class: "m" }, bdi(space.name), " \u00b7 "),
            addressText(space.url),
          ),
        ),
      ),
      open,
    ),
    ...partsOf(space, name, tab),
    body,
  );
  switch (tab) {
    case "versions":
      await versionsTab(mine, body, space, name);
      break;
    case "settings":
      await settingsTab(mine, body, space, name);
      break;
    case "secrets":
      await secretsTab(mine, body, space, name);
      break;
    case "access":
      await accessTab(mine, body, space, name);
      break;
    case "integrations":
      await integrationsTab(mine, body, space, name);
      break;
    case "deployments":
      if (id === null) {
        await deploymentsTab(mine, body, space, name);
      } else {
        await deploymentTab(mine, body, space, name, id);
      }
      break;
    case "logs":
      await logsTab(mine, body, name, id);
      break;
    case "runs":
      if (id === null) {
        await runsTab(mine, body, space, name);
      } else {
        await runTab(mine, body, space, name, id);
      }
      break;
    case "schedule":
      await scheduleTab(mine, body, space, name);
      break;
    case "params":
      await paramsTab(mine, body, space, name);
      break;
    case "addresses":
      await addressesTab(mine, body, space, name);
      break;
    case "source":
      await sourceTab(mine, body, space, name);
      break;
    case "mail":
      await mailTab(mine, body, space, name);
      break;
    case "notify":
      await notifyTab(mine, body, space, name);
      break;
    default:
      await statusTab(mine, body, space, name);
  }
}

// A card of the Overview: a heading, a link on the right when there is one,
// and its content.
function card(title: string, more: Kid, ...kids: Kid[]): HTMLElement {
  return h("section", { class: "card" }, h("header", null, h("h2", null, title), more), ...kids);
}

// The slots of an instance as bars; the words are the label.
function slotBars(used: number, total: number): HTMLElement {
  const count = Math.max(0, Math.min(total, 12));
  const bars = [];
  for (let i = 0; i < count; i += 1) {
    bars.push(h("span", { class: i < used ? "f" : "" }));
  }
  return h("span", { class: "slots", role: "img", "aria-label": String(used) + " of " + String(total) + " slots in use" }, ...bars);
}

function fact(label: string, value: Kid): Kid[] {
  return [h("dt", null, label), h("dd", null, value)];
}

// Who owns the space: a person, or a galaxy, with a link for who may open it.
function ownerOf(space: SpaceRow): HTMLElement {
  const { galaxy } = space;
  return galaxy ? h("span", null, "The galaxy ", space.my_galaxy_permissions?.[0] ? h("a", { href: route("galaxies", galaxy) }, bdi(galaxy)) : bdi(galaxy)) : bdi(space.owner);
}

function mountWords(mount: { path: string; read_only: boolean }): HTMLElement {
  return h("span", null, mount.read_only ? "only reads it at " : "writes to it at ", h("code", null, visible(mount.path)));
}

// The last lines of the log, written out once: a plain call, no stream, so
// nothing is left open when the screen is left.
async function latestLines(mine: number, holder: HTMLElement, name: string): Promise<void> {
  try {
    const answer = await call<Page<LogLineData>>("/api/v1/spaces/" + encodeURIComponent(name) + "/logs?limit=8");
    if (stale(mine)) {
      return;
    }
    if (answer.items.length === 0) {
      mount(holder, h("p", { class: "quiet" }, "No line yet. Lines appear here when an instance writes them."));
      return;
    }
    mount(
      holder,
      h(
        "pre",
        { class: "log", role: "region", tabindex: "0", "aria-label": "Latest log lines" },
        ...answer.items.map((line) =>
          h(
            "span",
            null,
            h("span", { class: "at" }, when(line.at).slice(11, 19) + " "),
            h("span", { class: line.stream === "stderr" ? "err" : "" }, lineText(line.text)),
            "\n",
          ),
        ),
      ),
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

async function statusTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  // More than a space gives through its visibility: opening it and its runs.
  const more = space.my_permissions?.some((perm) => perm !== "space.open" && perm !== "space.runs.read");
  const uploaded = h("div", null);
  if (space.active_version !== null && can(space, "space.deployments.read")) {
    void uploadedNote(mine, uploaded, space);
  }
  const running = card(
    "Running now",
    null,
    h(
      "dl",
      null,
      ...fact("Version", space.active_version === null ? "None" : String(space.active_version)),
      ...fact("State", words(space.state)),
      ...fact("Type", space.type === "" ? "None yet" : bdi(space.type)),
      ...fact("Title", space.title === null ? "None" : bdi(space.title)),
      ...fact("Last changed", whenShort(space.updated_at)),
    ),
    uploaded,
  );
  const access = card(
    "Who can open it",
    null,
    h(
      "dl",
      null,
      ...fact("Visible to", words(space.visibility)),
      ...fact("Owner", ownerOf(space)),
      ...fact("Your role", space.my_role ? words(space.my_role) : more ? "By permissions" : "None"),
      ...(space.mounts?.[0] ? fact("Volumes it uses", h("ul", null, ...space.mounts.map((m) => h("li", null, bdi(m.volume), ": ", mountWords(m))))) : []),
    ),
  );
  if (!can(space, "space.logs.read")) {
    // The Hub would refuse the instances and the log: the page asks for neither.
    mount(
      body,
      h(
        "div",
        { class: "g" },
        card("Instances", null, h("p", { class: "quiet" }, notLet("see its instances"))),
        h("div", null, running, access),
      ),
    );
    return;
  }
  const count = h("span", { class: "mt" }, "");
  const instances = h("div", null, h("p", { "aria-busy": "true", class: "quiet" }, "Loading."));
  const lines = h("div", null, h("p", { "aria-busy": "true", class: "quiet" }, "Loading."));
  const pods = h("div", null);
  mount(
    body,
    h(
      "div",
      { class: "g" },
      h("div", null, card("Instances", count, instances), card("Latest log lines", link(route("spaces", name, "logs"), "Open the log"), lines)),
      h("div", null, running, access),
    ),
    pods,
  );
  void latestLines(mine, lines, name);
  try {
    const answer = await call<Page<InstanceRow> | InstanceRow[]>(
      "/api/v1/spaces/" + encodeURIComponent(name) + "/instances",
    );
    if (stale(mine)) {
      return;
    }
    const rows = itemsOf(answer);
    mount(count, instanceCounts(rows));
    if (rows.length === 0) {
      mount(
        instances,
        emptyState(
          "No instance runs.",
          ...(space.active_version !== null ? ["One starts on the next request."] : deployLineFor(space)),
        ),
      );
      return;
    }
    mount(
      instances,
      h(
        "ul",
        null,
        ...rows.map((i) =>
          h(
            "li",
            { class: "li" },
            h(
              "div",
              { class: "x" },
              h("span", { class: "nm", title: i.id }, "Instance " + shortId(i.id)),
              h("span", { class: "mt" }, "Version " + String(i.version) + " \u00b7 started " + whenShort(i.started_at)),
              slotBars(i.slots_in_use, i.slots),
            ),
            stateMark(i.state),
            link(route("spaces", name, "logs", i.id), "Log", h("span", { class: "visually-hidden" }, " of instance " + shortId(i.id))),
          ),
        ),
      ),
    );
    mount(pods, podsTable(rows));
  } catch (e) {
    if (!stale(mine)) {
      stopped(instances, e);
    }
  }
}

// How many instances run, and how many are in each other state: the list also
// has those that start, stop or have ended.
function instanceCounts(rows: InstanceRow[]): string {
  const known = ["starting", "draining", "stopping", "exited", "crashed", "lost"];
  const others = new Set([...known, ...rows.map((i) => i.state)]);
  others.delete("ready");
  const of = (state: string): number => rows.filter((i) => i.state === state).length;
  return [
    String(of("ready")) + " running",
    ...[...others].filter((state) => of(state) > 0).map((state) => String(of(state)) + " " + words(state)),
  ].join(", ");
}

function podsTable(rows: InstanceRow[]): Kid {
  const withPod = rows.filter((i) => i.pod !== undefined);
  if (withPod.length === 0) {
    return null;
  }
  const nodes = withPod.some((i) => i.pod?.node !== undefined);
  const stale = withPod.some((i) => i.pod?.stale === true);
  return h(
    "div",
    null,
    h("h2", null, "Pods"),
    stale
      ? h("p", { role: "alert", class: "problem" }, "The Hub has read no complete list of the pods for a while: a row below is as last seen at the time it gives.")
      : null,
    table(
      ["Pod", "Phase", "Restarts", "Created", "Seen"].concat(nodes ? ["Node"] : []),
      withPod.map((i) => {
        const p = i.pod;
        const cells: Kid[] = [
          bdi(visible(cut(p?.name ?? "", 120))),
          p?.phase === undefined ? "Unknown" : words(p.phase),
          p?.restarts === undefined ? "Unknown" : String(p.restarts),
          when(p?.created_at),
          (p?.stale === true ? "As last seen at " : "") + when(p?.seen_at),
        ];
        if (nodes) {
          cells.push(p?.node === undefined ? "" : bdi(visible(cut(p.node, 120))));
        }
        return cells;
      }),
    ),
  );
}

// The program of a version. Of the hash of an uploaded one the beginning is
// shown; the whole is in the title, and read by a screen reader in its place.
function programCell(v: VersionRow): HTMLElement {
  const words = bdi(programWords(v.program, v.interpreter_version));
  const hash = uploadedHash(v.program);
  if (hash === "") {
    return words;
  }
  const whole = "SHA-256 " + hash;
  return h("span", { title: whole }, words, " ", h("span", { "aria-hidden": "true" }, h("code", null, cut(hash, 12))), h("span", { class: "visually-hidden" }, whole));
}

// Says on the Overview that the Hub did not build the program of the version
// in service, when that is so or when it cannot be known.
async function uploadedNote(mine: number, holder: HTMLElement, space: SpaceRow): Promise<void> {
  let note = "Where the program of this version came from could not be read.";
  try {
    const answer = await call<Page<VersionRow>>("/api/v1/spaces/" + encodeURIComponent(space.name) + "/versions?limit=200");
    const now = answer.items.find((v) => v.number === space.active_version);
    if (now !== undefined) {
      note = now.program?.kind === "uploaded" ? "The program that " + (space.kind === "job" ? "runs" : "serves") + " was uploaded. The Hub did not build it." : "";
    }
  } catch {
    // The note says so.
  }
  if (!stale(mine) && note !== "") {
    mount(holder, h("p", { class: "quiet" }, note));
  }
}

async function versionsTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  const at = route("spaces", name, "versions");
  mount(body, h("h2", null, "Versions"), h("p", { "aria-busy": "true" }, "Loading."));
  try {
    const answer = await call<Page<VersionRow> | VersionRow[]>(
      "/api/v1/spaces/" + encodeURIComponent(name) + "/versions",
    );
    if (stale(mine)) {
      return;
    }
    const rows = itemsOf(answer);
    const message = h("p", { "aria-live": "polite" });
    const keep = h("input", { type: "checkbox", id: "rollback-keep" });
    const change = can(space, "space.deploy");
    mount(
      body,
      h("h2", null, "Versions"),
      rows.length === 0
        ? emptyState("No version yet.", ...deployLineFor(space))
        : table(
            ["Number", "Serving", "Made", "How", "Source", "Program", "Action"],
            rows.map((v) => [
              String(v.number),
              v.active ? "Serving" : "",
              when(v.created_at),
              words(v.trigger),
              v.source ? bdi(sourceText(v.source)) : "",
              programCell(v),
              change && !v.active && !v.not_understood
                ? on(h("button", { type: "button", "aria-label": "Roll back to version " + String(v.number) }, "Roll back"), {
                    click: () => {
                      const rollback: { kind: string; version: number; keep_settings?: boolean } = { kind: "rollback", version: v.number };
                      if ((keep as HTMLInputElement).checked) {
                        rollback.keep_settings = true;
                      }
                      void reviewChange(name, rollback, at, message);
                    },
                  })
                : "",
            ]),
          ),
      change && rows.length > 0
        ? h(
            "div",
            null,
            h("p", null, h("label", null, keep, " Keep the settings the space has now; otherwise the version's own settings come back")),
            h("p", null, "A rollback is agreed to on a page of the Hub. If the space follows its Git source, following stops."),
          )
        : null,
      message,
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(body, e, h("h2", null, "Versions"));
    }
  }
}

function sourceText(source: { repository?: string; ref?: string; commit?: string }): string {
  const commit = source.commit === undefined ? "" : source.commit.slice(0, 12);
  return [source.repository, source.ref, commit].filter((p) => p).join(" ");
}

async function deploymentsTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  mount(body, h("h2", null, "Deployments"), h("p", { "aria-busy": "true" }, "Loading."));
  try {
    const answer = await call<Page<DeploymentRow> | DeploymentRow[]>(
      "/api/v1/spaces/" + encodeURIComponent(name) + "/deployments",
    );
    if (stale(mine)) {
      return;
    }
    const rows = itemsOf(answer);
    // The screen of one deployment is its log.
    const logs = can(space, "space.logs.read");
    mount(
      body,
      h("h2", null, "Deployments"),
      rows.length === 0
        ? emptyState("No deployment yet.", ...deployLineFor(space))
        : table(
            ["Started", "State", "Phase", "Version", "By", "Ended", "Log"],
            rows.map((d) => [
              when(d.created_at),
              stateMark(d.state),
              d.phase === null ? "" : stepWords(d.phase),
              d.version === null ? "" : String(d.version),
              bdi(d.user),
              when(d.finished_at),
              logs ? link(route("spaces", name, "deployments", d.id), "Open") : "",
            ]),
          ),
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(body, e, h("h2", null, "Deployments"));
    }
  }
}

// Whether it has ended, also in a state this release does not know.
function isOver(row: DeploymentRow): boolean {
  return row.finished_at !== null || ENDED.includes(row.state);
}

// How a deployment or a run ended: its state, and the message of its error.
function endParts(state: string, error: { message?: string } | null | undefined): Kid[] {
  const { line, whole } = messageParts(error?.message ?? "");
  return ["Ended: " + stateWords(state) + "." + (line === "" ? "" : " " + line), whole];
}

// Shows an end in `place`. The same end again changes nothing: a message that
// was opened stays open.
function endView(place: Element): (state: string, error: { message?: string } | null | undefined) => void {
  let shown: string | null = null;
  return (state, error) => {
    const end = JSON.stringify([state, error?.message ?? ""]);
    if (end !== shown) {
      shown = end;
      mount(place, ...endParts(state, error));
    }
  };
}

// The cancelling of one deployment, for who may deploy and only while the Hub
// would still do it. It asks first.
interface Canceller {
  box: HTMLElement;
  // The state it is in now; `migrated` when its migration has succeeded.
  now(state: string, migrated: boolean): void;
  // It has ended: nothing is offered or said here from then on.
  over(): void;
}

function canceller(mine: number, id: string, ended: (row: DeploymentRow) => void): Canceller {
  const path = "/api/v1/deployments/" + encodeURIComponent(id);
  const place = h("div", null);
  const said = h("div", { "aria-live": "polite" });
  const question = h("p", { "aria-live": "polite" });
  let at: { state: string; migrated: boolean } = { state: "", migrated: false };
  let step: "offer" | "ask" | "asked" | "none" = "none";
  let isEnded = false;

  const offer = on(h("button", { type: "button" }, "Cancel the deployment"), {
    click: () => {
      step = "ask";
      mount(said);
      mount(question, cancelQuestion(at.state, at.migrated));
      mount(place, h("div", { class: "card ask" }, question, h("p", null, yes, " ", no)));
      focusNode(question);
    },
  });
  const show = (): void => {
    step = CANCELLABLE.includes(at.state) ? "offer" : "none";
    mount(place, step === "offer" ? offer : null);
  };
  const no = on(h("button", { type: "button" }, "Let it go on"), {
    click: () => {
      show();
      if (step === "offer") {
        offer.focus();
      }
    },
  });
  const ask = async (): Promise<void> => {
    step = "asked";
    mount(place);
    mount(said, "Asking the Hub to cancel it.");
    focusNode(said);
    // Whether the answer is of no use any more: the page shows another screen,
    // or the end, which is shown as it was, whatever was asked.
    const done = (row: DeploymentRow | null): boolean => {
      if (!stale(mine) && !isEnded && row !== null && isOver(row)) {
        ended(row);
      }
      return stale(mine) || isEnded;
    };
    try {
      const row = await send<DeploymentRow>(path + "/cancel", null);
      if (done(row)) {
        return;
      }
      mount(
        said,
        CANCELLABLE.includes(row.state)
          ? "Cancel asked. The Hub stops the step that goes on."
          : tooLateWords(row.state),
      );
    } catch (e) {
      // It may have ended meanwhile, and then there is nothing to refuse.
      const row = await call<DeploymentRow>(path).catch(() => null);
      if (done(row)) {
        return;
      }
      mount(said, ...failureParts(e));
      show();
    }
  };
  const yes = on(h("button", { type: "button" }, "Cancel the deployment"), {
    click: () => {
      void ask();
    },
  });
  // Takes the question away; the keyboard does not fall out of the page.
  const close = (words: string): void => {
    const held = place.contains(document.activeElement);
    mount(place);
    mount(said, words);
    if (held) {
      focusNode(said, true);
    }
  };
  return {
    box: h("div", null, place, said),
    now(state, migrated) {
      at = { state, migrated };
      if (step === "ask" && CANCELLABLE.includes(state)) {
        const asked = cancelQuestion(state, migrated);
        if (question.textContent !== asked) {
          mount(question, asked);
        }
      } else if (step === "ask") {
        step = "none";
        close(tooLateWords(state));
      } else if (step !== "asked" && (step === "offer") !== CANCELLABLE.includes(state)) {
        const held = place.contains(document.activeElement);
        show();
        if (held) {
          focusNode(said, true);
        } else if (step === "offer") {
          mount(said);
        }
      }
    },
    over() {
      isEnded = true;
      step = "none";
      mount(place);
      mount(said);
    },
  };
}

// One deployment: its state, its phases and its log, followed until it ends.
async function deploymentTab(mine: number, body: HTMLElement, space: SpaceRow, name: string, id: string): Promise<void> {
  if (stale(mine)) {
    return;
  }
  const back = link(route("spaces", name, "deployments"), "All deployments");
  const phases = h("ol", { class: "phases" });
  const log = h("pre", { class: "log tall", role: "region", tabindex: "0", "aria-label": "Deployment log" });
  const state = h("p", null);
  const result = h("div", { class: "result", "aria-live": "polite" }, "Following the log.");
  const path = "/api/v1/deployments/" + encodeURIComponent(id);
  const showEnd = endView(result);
  let over = false;
  let ended = false;
  const end = (row: { state: string; error?: { message?: string } | null | undefined }): void => {
    // The keyboard goes from what is taken away to the end.
    const held = cancel.box.contains(document.activeElement);
    over = true;
    ended = true;
    cancel.over();
    mount(state, stateMark(row.state));
    showEnd(row.state, row.error);
    if (held) {
      focusNode(result, true);
    }
  };
  const cancel = canceller(mine, id, end);
  mount(body, back, h("h2", null, "Deployment"), state, result, cancel.box, h("h3", null, "Phases"), phases, h("h3", null, "Log"), log);
  // The log says each phase, but not that the deployment waits for its turn or
  // that it is over. Without this answer, its first phase says the state.
  const row = await call<DeploymentRow>(path).catch(() => null);
  if (stale(mine)) {
    return;
  }
  const offers = can(space, "space.deploy");
  if (row !== null) {
    over = isOver(row);
    mount(state, stateMark(row.state));
    if (offers && !over) {
      cancel.now(row.state, false);
    }
  }
  const controller = new AbortController();
  stopCurrent = () => controller.abort();
  const lines = logView(log, MAX_LINES, null);
  let migrated = false;
  // The log is over. Without its result, the record says whether there is an end.
  const closed = async (...otherwise: Kid[]): Promise<void> => {
    if (ended) {
      return;
    }
    const last = await call<DeploymentRow>(path).catch(() => null);
    if (stale(mine) || ended) {
      return;
    }
    if (last !== null && isOver(last)) {
      end(last);
    } else {
      mount(result, ...otherwise, " This page follows the deployment no more: load it again to see how it went on.");
    }
  };
  try {
    await follow(
      path + "/log?follow=true",
      controller.signal,
      (frame) => {
        let data: { name?: string; status?: string; text?: string; state?: string; error?: { message?: string } | null };
        try {
          data = JSON.parse(frame.data) as typeof data;
        } catch {
          return;
        }
        if (frame.event === "phase" && data.name !== undefined) {
          add(phases, h("li", null, stepWords(data.name) + ": " + words(data.status ?? "")));
          migrated = migrated || (data.name === "migrate" && data.status === "succeeded");
          if (!over && data.status === "started") {
            const now = STATE_OF_PHASE.get(data.name) ?? data.name;
            mount(state, stateMark(now));
            if (offers) {
              cancel.now(now, migrated);
            }
          }
        } else if (frame.event === "line" && typeof data.text === "string") {
          lines.push(lineText(data.text));
        } else if (frame.event === "result") {
          end({ state: data.state ?? "", error: data.error });
        }
      },
    );
    await closed("The log has ended.");
  } catch (e) {
    if (!controller.signal.aborted) {
      await closed(...failureParts(e));
    }
  }
}

// A log as the page draws it: one text node per line, in a `<pre>`. A line
// that arrives is kept for the next animation frame, and all that arrived by
// then are added together; the oldest beyond `cap` go. Nothing is rebuilt
// from the whole log, except when the filter changes. `empty`, if given, is
// shown while no line is.
interface LogView {
  push(line: string, stream?: string): void;
  filter(needle: string, hidden?: readonly string[]): void;
}

// A line is kept with the stream it came from. It shows when it holds the
// needle and its stream is not one of the hidden ones.
interface KeptLine {
  text: string;
  stream: string;
}

// One line of the log as a node: the text, with each hit of the search marked,
// and the lines of the error stream in their own colour. Still only text.
function lineNode(line: KeptLine, needle: string): Kid {
  // An ordinary line is one text node; only a marked or an error line is a span.
  if (needle === "" && line.stream !== "stderr") {
    return line.text + "\n";
  }
  const kids: Kid[] = [];
  if (needle === "") {
    kids.push(line.text);
  } else {
    let from = 0;
    for (let at = line.text.indexOf(needle); at >= 0; at = line.text.indexOf(needle, from)) {
      kids.push(line.text.slice(from, at), h("span", { class: "hit" }, needle));
      from = at + needle.length;
    }
    kids.push(line.text.slice(from));
  }
  kids.push("\n");
  return h("span", { class: line.stream === "stderr" ? "err" : "" }, ...kids);
}

function logView(pre: HTMLElement, cap: number, empty: HTMLElement | null): LogView {
  const lines: KeptLine[] = [];
  let waiting: KeptLine[] = [];
  let scheduled = false;
  let needle = "";
  let hidden: readonly string[] = [];
  const matches = (line: KeptLine): boolean =>
    (needle === "" || line.text.includes(needle)) && !hidden.includes(line.stream);
  const showEmpty = (): void => {
    if (empty !== null) {
      empty.hidden = pre.childNodes.length > 0;
    }
  };
  const flush = (): void => {
    scheduled = false;
    const batch = waiting;
    waiting = [];
    for (const line of batch) {
      if (matches(line)) {
        add(pre, lineNode(line, needle));
      }
    }
    while (pre.childNodes.length > cap && pre.firstChild !== null) {
      pre.firstChild.remove();
    }
    showEmpty();
  };
  showEmpty();
  return {
    push(line: string, stream = ""): void {
      const kept = { text: line, stream };
      lines.push(kept);
      if (lines.length > cap) {
        lines.shift();
      }
      waiting.push(kept);
      if (waiting.length > cap) {
        waiting.splice(0, waiting.length - cap);
      }
      if (!scheduled) {
        scheduled = true;
        window.requestAnimationFrame(flush);
      }
    },
    filter(text: string, away: readonly string[] = []): void {
      needle = text;
      hidden = away;
      waiting = [];
      mount(pre, ...lines.filter(matches).slice(-cap).map((line) => lineNode(line, needle)));
      showEmpty();
    },
  };
}

function lineText(text: string): string {
  return visible(cut(text, LINE_CUT));
}

// ---- logs ------------------------------------------------------------------

// The first characters of an instance's id: enough to tell the running
// processes of a space apart. The full id is kept in a `title`.
function shortId(id: string): string {
  return visible(id.slice(0, 8));
}

// What one instance is, at the moment the screen opened: a picture, not
// refreshed.
function instanceHeader(i: InstanceRow): HTMLElement {
  const rows: Kid[] = [
    h("dt", null, "Instance"),
    h("dd", null, bdi(i.id)),
    h("dt", null, "Version"),
    h("dd", null, String(i.version)),
    h("dt", null, "State"),
    h("dd", null, stateMark(i.state)),
    h("dt", null, "Slots in use"),
    h("dd", null, String(i.slots_in_use) + " of " + String(i.slots)),
    h("dt", null, "Started"),
    h("dd", null, when(i.started_at)),
  ];
  if (typeof i.spec_current === "boolean") {
    rows.push(
      h("dt", null, "Settings"),
      h("dd", null, i.spec_current ? "Runs the current settings" : "Runs older settings; it is replaced when it ends"),
    );
  }
  if (i.pod !== undefined) {
    rows.push(h("dt", null, "Pod"), h("dd", null, bdi(visible(cut(i.pod.name, 120)))));
    if (i.pod.node !== undefined) {
      rows.push(h("dt", null, "Node"), h("dd", null, bdi(visible(cut(i.pod.node, 120)))));
    }
  }
  return h("section", { "aria-label": "Instance " + shortId(i.id), class: "instance" }, h("dl", null, ...rows));
}

// The instances of a space, for the chooser; `null` if they cannot be read.
async function instancesOf(name: string): Promise<InstanceRow[] | null> {
  try {
    return itemsOf(await call<Page<InstanceRow> | InstanceRow[]>("/api/v1/spaces/" + encodeURIComponent(name) + "/instances"));
  } catch {
    return null;
  }
}

// The log of a space: the lines of all its instances, each with the short id
// of the instance that wrote it, or, when the address names an instance
// (`#/spaces/name/logs/<instance id>`), that instance's lines alone.
async function logsTab(mine: number, body: HTMLElement, name: string, instance: string | null): Promise<void> {
  mount(body, h("h2", null, "Logs"), h("p", { "aria-busy": "true" }, "Loading."));
  const rows = await instancesOf(name);
  if (stale(mine)) {
    return;
  }
  const log = h("pre", { class: "log tall", role: "region", tabindex: "0", "aria-label": instance === null ? "Log of all instances" : "Log of instance " + shortId(instance) });
  const note = h("p", { "aria-live": "polite" }, "Connecting.");
  const search = h("input", { type: "text", id: "search", placeholder: "Text to find", "aria-label": "Find in the loaded lines" });
  const empty = emptyState("Nothing to show.", "Lines appear here when an instance writes them.");
  const lines = logView(log, MAX_LINES, empty);
  // The lines of the Hub's own stream always show; the two of the instance can
  // be put away. The search and the boxes act together on the lines loaded.
  const box = (id: string, label: string): [HTMLInputElement, HTMLElement] => {
    const input = h("input", { type: "checkbox", id }) as HTMLInputElement;
    input.checked = true;
    return [input, h("label", null, input, " " + label)];
  };
  const [outBox, outLabel] = box("stream-stdout", "Standard output");
  const [errBox, errLabel] = box("stream-stderr", "Standard error");
  const refilter = (): void => {
    const away: string[] = [];
    if (!outBox.checked) {
      away.push("stdout");
    }
    if (!errBox.checked) {
      away.push("stderr");
    }
    lines.filter((search as HTMLInputElement).value, away);
  };
  on(search, { input: refilter });
  on(outBox, { click: refilter });
  on(errBox, { click: refilter });
  const streams = h("div", { class: "seg", role: "group", "aria-label": "Streams to show" }, outLabel, " ", errLabel);
  const controller = new AbortController();
  stopCurrent = () => controller.abort();
  const stop = on(h("button", { type: "button" }, "Stop following"), {
    click: () => controller.abort(),
  });
  const choice = (id: string | null, text: string): HTMLElement =>
    h(
      "li",
      null,
      h("a", { href: id === null ? route("spaces", name, "logs") : route("spaces", name, "logs", id), "aria-current": id === instance ? "true" : false, title: id ?? false }, text),
    );
  const options = (rows ?? []).map((i) =>
    choice(i.id, shortId(i.id) + " \u00b7 version " + String(i.version) + " \u00b7 " + words(i.state)),
  );
  if (instance !== null && !(rows ?? []).some((i) => i.id === instance)) {
    options.push(choice(instance, shortId(instance)));
  }
  const chooser = h(
    "nav",
    { "aria-label": "Instance to read the log of" },
    h("ul", { class: "seg" }, choice(null, "All instances"), ...options),
  );
  const shown = instance === null ? undefined : (rows ?? []).find((i) => i.id === instance);
  const header = shown === undefined ? null : instanceHeader(shown);
  mount(
    body,
    h("h2", null, "Logs"),
    chooser,
    header,
    h(
      "div",
      { class: "bar" },
      h("label", { class: "find" }, icon("find"), h("span", { class: "visually-hidden" }, "Find in the lines loaded "), search),
      streams,
      stop,
    ),
    note,
    empty,
    log,
  );
  const run = async (): Promise<void> => {
    try {
      mount(
        note,
        instance === null
          ? "Following. The newest " + String(MAX_LINES) + " lines are kept."
          : "Following the log of instance " + shortId(instance) + ". The newest " + String(MAX_LINES) + " lines are kept.",
      );
      const wanted = instance === null ? "" : "&instance=" + encodeURIComponent(instance);
      await follow(
        "/api/v1/spaces/" + encodeURIComponent(name) + "/logs?follow=true&limit=200" + wanted,
        controller.signal,
        (frame) => {
          if (frame.event !== "line") {
            return;
          }
          let data: LogLineData;
          try {
            data = JSON.parse(frame.data) as LogLineData;
          } catch {
            return;
          }
          const prefix = instance === null ? shortId(String(data.instance)) + " " : "";
          lines.push(prefix + when(data.at) + " " + words(data.stream) + " " + lineText(data.text), data.stream);
        },
      );
      if (instance === null) {
        mount(note, "The stream ended.");
        return;
      }
      const now = await instancesOf(name);
      const gone = now !== null && !now.some((i) => i.id === instance && !["exited", "crashed", "lost"].includes(i.state));
      mount(note, gone ? "This instance has ended." : "The stream ended.");
    } catch (e) {
      if (controller.signal.aborted) {
        mount(note, "Stopped following.");
      } else {
        mount(note, ...failureParts(e), " ", link(route("spaces", name, "logs"), "All instances"));
      }
    }
  };
  void run();
}

// ---- the route -------------------------------------------------------------

function notFound(): void {
  setTitle("Not found");
  mount(root(), h("h1", null, "Not found"), h("p", null, "There is no such screen. "), link(route(), "All spaces"));
}

async function show(): Promise<void> {
  screenCount += 1;
  const mine = screenCount;
  markSide();
  // A note about a review that ended belongs to the screen it came back to.
  const note = document.getElementById("note");
  if (note !== null) {
    mount(note);
  }
  const alert = document.getElementById("alert");
  if (alert !== null) {
    mount(alert);
  }
  if (stopCurrent !== null) {
    stopCurrent();
    stopCurrent = null;
  }
  const parts = routeParts();
  // An address the dashboard has no screen for is no screen. The first part
  // is empty (the list), `spaces`, `galaxies`, `admin` or `tokens`.
  if (parts === null || (parts[0] !== undefined && !["", "spaces", "galaxies", "admin", "tokens"].includes(parts[0]))) {
    notFound();
    focusHeading();
    return;
  }
  const [first, name, tab, id] = parts;
  setTitle(...titleOf(parts));
  if (first === "admin") {
    await adminScreen(mine, parts.slice(1));
  } else if (first === "tokens") {
    await tokensScreen(mine);
  } else if (first === "galaxies" && !hasGalaxies) {
    mount(root(), h("h1", null, "Galaxies"), h("p", null, "Galaxies are turned off on this Hub."));
  } else if (first === "galaxies") {
    await (name ? galaxyScreen(mine, name, tab) : galaxiesScreen(mine));
  } else if (first === "spaces" && name !== undefined) {
    await spaceScreen(mine, name, tab ?? "status", id ?? null);
  } else {
    await listScreen(mine);
  }
  if (!stale(mine)) {
    focusHeading();
  }
}
