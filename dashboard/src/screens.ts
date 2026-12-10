// The screens: the list of spaces, and a space's page (status, versions,
// deployments, logs), read only. Every screen has an address in the
// fragment (`#/...`), so that it can be linked and reloaded. Every string
// that came from the API goes through `h` as text.

interface SpaceRow {
  name: string;
  title: string | null;
  state: string;
  url: string;
  owner: string;
  visibility: string;
  type: string;
  my_role?: string | null;
  active_version: number | null;
  created_at: string;
  updated_at: string;
}

interface InstanceRow {
  id: string;
  version: number;
  state: string;
  slots_in_use: number;
  slots: number;
  started_at: string;
}

interface VersionRow {
  number: number;
  active: boolean;
  interpreter_version: string | null;
  trigger: string;
  created_at: string;
  source?: { repository?: string; ref?: string; commit?: string } | null;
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

function root(): HTMLElement {
  const el = document.getElementById("view");
  if (el === null) {
    throw new Error("the page has no place for a screen");
  }
  return el;
}

function failureText(e: unknown): string {
  const f = e as Partial<ApiFailure>;
  if (typeof f.status === "number" && typeof f.message === "string") {
    const code = f.code ? " (" + visible(cut(f.code, 60)) + ")" : "";
    return visible(cut(f.message, 400)) + code;
  }
  return "Something went wrong.";
}

function failed(e: unknown): HTMLElement {
  return h("p", { role: "alert", class: "problem" }, failureText(e));
}

function table(head: string[], rows: Kid[][]): HTMLElement {
  return h(
    "div",
    { class: "scroll", role: "region", "aria-label": "Table", tabindex: "0" },
    h(
      "table",
      null,
      h("thead", null, h("tr", null, ...head.map((name) => h("th", { scope: "col" }, name)))),
      h("tbody", null, ...rows.map((cells) => h("tr", null, ...cells.map((cell) => h("td", null, cell))))),
    ),
  );
}

function stateMark(state: string): HTMLElement {
  return h("span", { class: "state", "data-state": state }, words(state));
}

// ---- the list --------------------------------------------------------------

async function listScreen(): Promise<void> {
  const view = root();
  mount(view, h("h1", null, "Spaces"), h("p", { "aria-busy": "true" }, "Loading."));
  const rows: SpaceRow[] = [];
  let next: string | null = null;
  const more = h("button", { type: "button", hidden: true }, "Load more");
  const holder = h("div", null);
  const draw = (): void => {
    const body = rows.length === 0 ? h("p", null, "You have no spaces.") : spacesTable(rows);
    mount(holder, body);
    more.hidden = next === null;
  };
  on(more, {
    click: () => {
      void page();
    },
  });
  const page = async (): Promise<void> => {
    try {
      const after = next === null ? "" : "&after=" + encodeURIComponent(next);
      const answer = await call<Page<SpaceRow>>("/api/v1/spaces?limit=50" + after);
      rows.push(...answer.items);
      next = answer.next;
      draw();
    } catch (e) {
      mount(holder, failed(e));
    }
  };
  mount(view, h("h1", null, "Spaces"), holder, more);
  await page();
}

function spacesTable(rows: SpaceRow[]): HTMLElement {
  return table(
    ["Name", "Title", "State", "Your role", "Address"],
    rows.map((s) => [
      link(route("spaces", s.name), bdi(s.name)),
      s.title === null ? "" : bdi(s.title),
      stateMark(s.state),
      s.my_role ? words(s.my_role) : "",
      addressLink(s.url),
    ]),
  );
}

// ---- a space ---------------------------------------------------------------

const TABS: [string, string][] = [
  ["status", "Status"],
  ["versions", "Versions"],
  ["deployments", "Deployments"],
  ["logs", "Logs"],
];

async function spaceScreen(name: string, tab: string, id: string | null): Promise<void> {
  const view = root();
  mount(view, h("p", { "aria-busy": "true" }, "Loading."));
  let space: SpaceRow;
  try {
    space = await call<SpaceRow>("/api/v1/spaces/" + encodeURIComponent(name));
  } catch (e) {
    mount(view, link(route(), "All spaces"), failed(e));
    return;
  }
  const body = h("div", { id: "tab" });
  const tabs = h(
    "nav",
    { "aria-label": "Parts of the space" },
    h(
      "ul",
      { class: "tabs" },
      ...TABS.map(([key, label]) =>
        h(
          "li",
          null,
          h("a", { href: route("spaces", name, key), "aria-current": key === tab ? "page" : false }, label),
        ),
      ),
    ),
  );
  mount(
    view,
    link(route(), "All spaces"),
    h("h1", null, bdi(space.name)),
    h(
      "p",
      null,
      stateMark(space.state),
      " ",
      spaceStateWords(space.state),
      " ",
      addressLink(space.url),
    ),
    tabs,
    body,
  );
  switch (tab) {
    case "versions":
      await versionsTab(body, name);
      break;
    case "deployments":
      if (id === null) {
        await deploymentsTab(body, name);
      } else {
        await deploymentTab(body, name, id);
      }
      break;
    case "logs":
      logsTab(body, name);
      break;
    default:
      await statusTab(body, space, name);
  }
}

async function statusTab(body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  const facts = h(
    "dl",
    null,
    h("dt", null, "Owner"),
    h("dd", null, bdi(space.owner)),
    h("dt", null, "Title"),
    h("dd", null, space.title === null ? "None" : bdi(space.title)),
    h("dt", null, "Type"),
    h("dd", null, space.type === "" ? "None yet" : bdi(space.type)),
    h("dt", null, "Visible to"),
    h("dd", null, words(space.visibility)),
    h("dt", null, "Active version"),
    h("dd", null, space.active_version === null ? "None" : String(space.active_version)),
    h("dt", null, "Last changed"),
    h("dd", null, when(space.updated_at)),
  );
  mount(body, facts, h("h2", null, "Instances"), h("p", { "aria-busy": "true" }, "Loading."));
  try {
    const answer = await call<Page<InstanceRow> | InstanceRow[]>(
      "/api/v1/spaces/" + encodeURIComponent(name) + "/instances",
    );
    const rows = itemsOf(answer);
    const counts = new Map<string, number>();
    for (const i of rows) {
      const key = "Version " + String(i.version) + ", " + words(i.state);
      counts.set(key, (counts.get(key) ?? 0) + 1);
    }
    const summary =
      rows.length === 0
        ? h("p", null, "No instance runs.")
        : h("ul", null, ...Array.from(counts, ([label, n]) => h("li", null, String(n) + " × " + label)));
    mount(
      body,
      facts,
      h("h2", null, "Instances"),
      summary,
      rows.length === 0
        ? null
        : table(
            ["Version", "State", "Slots in use", "Started"],
            rows.map((i) => [
              String(i.version),
              stateMark(i.state),
              String(i.slots_in_use) + " of " + String(i.slots),
              when(i.started_at),
            ]),
          ),
    );
  } catch (e) {
    mount(body, facts, h("h2", null, "Instances"), failed(e));
  }
}

async function versionsTab(body: HTMLElement, name: string): Promise<void> {
  mount(body, h("h2", null, "Versions"), h("p", { "aria-busy": "true" }, "Loading."));
  try {
    const answer = await call<Page<VersionRow> | VersionRow[]>(
      "/api/v1/spaces/" + encodeURIComponent(name) + "/versions",
    );
    const rows = itemsOf(answer);
    mount(
      body,
      h("h2", null, "Versions"),
      rows.length === 0
        ? h("p", null, "No version yet.")
        : table(
            ["Number", "Serving", "Made", "How", "Source", "Interpreter"],
            rows.map((v) => [
              String(v.number),
              v.active ? "Serving" : "",
              when(v.created_at),
              words(v.trigger),
              v.source ? bdi(sourceText(v.source)) : "",
              v.interpreter_version === null ? "" : bdi(v.interpreter_version),
            ]),
          ),
    );
  } catch (e) {
    mount(body, h("h2", null, "Versions"), failed(e));
  }
}

function sourceText(source: { repository?: string; ref?: string; commit?: string }): string {
  const commit = source.commit === undefined ? "" : source.commit.slice(0, 12);
  return [source.repository, source.ref, commit].filter((p) => p).join(" ");
}

async function deploymentsTab(body: HTMLElement, name: string): Promise<void> {
  mount(body, h("h2", null, "Deployments"), h("p", { "aria-busy": "true" }, "Loading."));
  try {
    const answer = await call<Page<DeploymentRow> | DeploymentRow[]>(
      "/api/v1/spaces/" + encodeURIComponent(name) + "/deployments",
    );
    const rows = itemsOf(answer);
    mount(
      body,
      h("h2", null, "Deployments"),
      rows.length === 0
        ? h("p", null, "No deployment yet.")
        : table(
            ["Started", "State", "Phase", "Version", "By", "Ended", "Log"],
            rows.map((d) => [
              when(d.created_at),
              stateMark(d.state),
              d.phase === null ? "" : words(d.phase),
              d.version === null ? "" : String(d.version),
              bdi(d.user),
              when(d.finished_at),
              link(route("spaces", name, "deployments", d.id), "Open"),
            ]),
          ),
    );
  } catch (e) {
    mount(body, h("h2", null, "Deployments"), failed(e));
  }
}

// One deployment: its phases and its log, followed until it ends.
async function deploymentTab(body: HTMLElement, name: string, id: string): Promise<void> {
  const back = link(route("spaces", name, "deployments"), "All deployments");
  const phases = h("ol", { class: "phases" });
  const log = h("pre", { class: "log", tabindex: "0", "aria-label": "Deployment log" });
  const result = h("p", { "aria-live": "polite" }, "Following the log.");
  mount(body, back, h("h2", null, "Deployment"), result, h("h3", null, "Phases"), phases, h("h3", null, "Log"), log);
  const controller = new AbortController();
  stopCurrent = () => controller.abort();
  const lines: string[] = [];
  try {
    await follow(
      "/api/v1/deployments/" + encodeURIComponent(id) + "/log?follow=true",
      controller.signal,
      (frame) => {
        let data: { name?: string; status?: string; text?: string; state?: string; error?: { message?: string } | null };
        try {
          data = JSON.parse(frame.data) as typeof data;
        } catch {
          return;
        }
        if (frame.event === "phase" && data.name !== undefined) {
          add(phases, h("li", null, words(data.name) + ": " + words(data.status ?? "")));
        } else if (frame.event === "line" && typeof data.text === "string") {
          lines.push(lineText(data.text));
          if (lines.length > MAX_LINES) {
            lines.shift();
          }
          mount(log, lines.join("\n"));
        } else if (frame.event === "result") {
          const why = data.error?.message ? " " + visible(cut(data.error.message, 400)) : "";
          mount(result, "Ended: " + words(data.state ?? "") + "." + why);
        }
      },
    );
    if (result.textContent === "Following the log.") {
      mount(result, "The log has ended.");
    }
  } catch (e) {
    if (!controller.signal.aborted) {
      mount(result, failureText(e));
    }
  }
}

function lineText(text: string): string {
  return visible(cut(text, LINE_CUT));
}

// ---- logs ------------------------------------------------------------------

function logsTab(body: HTMLElement, name: string): void {
  const lines: string[] = [];
  const log = h("pre", { class: "log", tabindex: "0", "aria-label": "Instance log" });
  const note = h("p", { "aria-live": "polite" }, "Connecting.");
  const search = h("input", { type: "text", id: "search", placeholder: "Text to find", "aria-label": "Find in the loaded lines" });
  let needle = "";
  const draw = (): void => {
    const shown = needle === "" ? lines : lines.filter((l) => l.includes(needle));
    mount(log, shown.length === 0 ? "Nothing to show." : shown.join("\n"));
  };
  on(search, {
    input: () => {
      needle = (search as HTMLInputElement).value;
      draw();
    },
  });
  const controller = new AbortController();
  stopCurrent = () => controller.abort();
  const stop = on(h("button", { type: "button" }, "Stop following"), {
    click: () => controller.abort(),
  });
  mount(
    body,
    h("h2", null, "Logs"),
    h("p", null, h("label", null, "Find in the lines loaded ", search), " ", stop),
    note,
    log,
  );
  const run = async (): Promise<void> => {
    try {
      mount(note, "Following. The newest " + String(MAX_LINES) + " lines are kept.");
      await follow(
        "/api/v1/spaces/" + encodeURIComponent(name) + "/logs?follow=true&limit=200",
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
          lines.push(when(data.at) + " " + words(data.stream) + " " + lineText(data.text));
          if (lines.length > MAX_LINES) {
            lines.shift();
          }
          draw();
        },
      );
      mount(note, "The stream ended.");
    } catch (e) {
      mount(note, controller.signal.aborted ? "Stopped following." : failureText(e));
    }
  };
  draw();
  void run();
}

// ---- the route -------------------------------------------------------------

async function show(): Promise<void> {
  if (stopCurrent !== null) {
    stopCurrent();
    stopCurrent = null;
  }
  const [first, name, tab, id] = routeParts();
  if (first === "spaces" && name !== undefined) {
    await spaceScreen(name, tab ?? "status", id ?? null);
  } else {
    await listScreen();
  }
  focusHeading();
}
