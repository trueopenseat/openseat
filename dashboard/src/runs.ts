// The runs of a space (stage 2a): the list, one run with its state and its
// log, and the two things the dashboard's token may do about them itself:
// start a run and cancel one (design §4). Every string that came from the API
// goes through `h` as text.

interface RunRow {
  id: string;
  version: number | null;
  trigger: string;
  attempt: number;
  requested_by: string | null;
  state: string;
  exit_code: number | null;
  reason: string | null;
  message?: string | null;
  created_at: string;
  started_at: string | null;
  finished_at: string | null;
  scheduled_for?: string | null;
  params?: { [name: string]: unknown } | null;
  variant?: string | null;
}

interface ParamDecl {
  type: string;
  default: unknown;
  choices?: unknown[] | null;
}

// A value of the API as text: what a person would type for it.
function valueText(value: unknown): string {
  const text = typeof value === "string" ? value : JSON.stringify(value);
  return visible(cut(text === undefined ? "" : text, 200));
}

// Whether the caller's role lets them start and cancel runs. The API says
// the role (`my_role`), which is absent for a space seen only through its
// visibility. Only a collaborator or an owner may, so only they are shown the
// buttons; the API's refusal of anything else is shown as it is.
function mayRun(space: SpaceRow): boolean {
  return space.my_role === "collaborator" || space.my_role === "owner";
}

// The runs of a deployment or a rollback are steps of it: to end one is to
// make the deployment fail, which the dashboard's token may not do (it may
// cancel a deployment on its own screen).
function mayCancel(run: RunRow): boolean {
  return (run.state === "queued" || run.state === "running") && run.trigger !== "deploy" && run.trigger !== "rollback";
}

function runPath(id: string): string {
  return "/api/v1/runs/" + encodeURIComponent(id);
}

// ---- the list --------------------------------------------------------------

async function runsTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  const base = "/api/v1/spaces/" + encodeURIComponent(name);
  const rows: RunRow[] = [];
  let next: string | null = null;
  const holder = h("div", null);
  const more = h("button", { type: "button", hidden: true }, "Load more");
  const message = h("p", { "aria-live": "polite" });
  const draw = (): void => {
    mount(
      holder,
      rows.length === 0
        ? emptyState(
            "No run yet.",
            ...(mayRun(space)
              ? ["Start one here, or with ", command("openseat run"), "."]
              : ["A collaborator or the owner can start one."]),
          )
        : table(
            ["Started", "State", "How", "Version", "By", "Variant", "Ended", "Details", "Action"],
            rows.map((r) => [
              when(r.created_at),
              stateMark(r.state),
              words(r.trigger),
              r.version === null ? "" : String(r.version),
              r.requested_by === null ? "" : bdi(r.requested_by),
              r.variant ? bdi(r.variant) : "",
              when(r.finished_at),
              link(route("spaces", name, "runs", r.id), "Open"),
              mayRun(space) && mayCancel(r) ? cancelButton(r, message, draw) : "",
            ]),
          ),
    );
    more.hidden = next === null;
  };
  const page = async (): Promise<void> => {
    try {
      const after = next === null ? "" : "&after=" + encodeURIComponent(next);
      const answer = await call<Page<RunRow>>(base + "/runs?limit=50" + after);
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
  on(more, {
    click: () => {
      void page();
    },
  });
  const start = h("div", null);
  mount(body, h("h2", null, "Runs"), start, message, holder, more);
  mount(holder, h("p", { "aria-busy": "true" }, "Loading."));
  const starting = mayRun(space)
    ? startPanel(mine, name, message, isDocument(space)).then((panel) => {
        if (!stale(mine)) {
          mount(start, panel);
        }
      })
    : Promise.resolve();
  await Promise.all([starting, page()]);
}

// A button that cancels a run, in a table of runs. The row is replaced by
// what the Hub answers.
function cancelButton(run: RunRow, message: HTMLElement, redraw: () => void): HTMLElement {
  return on(h("button", { type: "button", "aria-label": "Cancel the run of " + when(run.created_at) }, "Cancel"), {
    click: () => {
      void (async () => {
        try {
          const answer = await send<RunRow>(runPath(run.id) + "/cancel", null);
          run.state = answer.state;
          run.finished_at = answer.finished_at;
          mount(message, "Cancel asked: the run is " + words(answer.state) + ".");
          redraw();
        } catch (e) {
          mount(message, ...failureParts(e));
        }
      })();
    },
  });
}

// "Start a run": a button, and the values of the space's parameters, if it
// declares any, for the run to use. A value left empty is the default; a
// value is sent as the text typed, which the API reads in the type's form.
// A document takes no values for one run: it has the button only ("Render
// now"), and its values are its variants'.
async function startPanel(mine: number, name: string, message: HTMLElement, document: boolean): Promise<HTMLElement> {
  const holder = h("div", null);
  let declared: { [name: string]: ParamDecl } = {};
  try {
    if (document) {
      throw new Error("no values for a document");
    }
    declared = await call<{ [name: string]: ParamDecl }>("/api/v1/spaces/" + encodeURIComponent(name) + "/params");
  } catch {
    declared = {};
  }
  if (stale(mine)) {
    return holder;
  }
  const inputs: [string, HTMLElement][] = Object.keys(declared)
    .sort()
    .map((key): [string, HTMLElement] => {
      const decl = declared[key];
      const choices = decl?.choices ? ", one of " + decl.choices.map((c) => valueText(c)).join(", ") : "";
      const input = h("input", {
        type: "text",
        placeholder: valueText(decl?.default),
        "aria-label": "Value of " + visible(cut(key, 60)),
      });
      return [key, h("div", null, h("label", null, bdi(key), " (", words(decl?.type ?? ""), choices, ") ", input))];
    });
  const start = on(h("button", { type: "button" }, "Start a run"), {
    click: () => {
      const params: { [name: string]: string } = {};
      for (const [key, field] of inputs) {
        const input = field.querySelector("input");
        const value = input === null ? "" : input.value;
        if (value !== "") {
          params[key] = value;
        }
      }
      void startRun(name, Object.keys(params).length === 0 ? null : { params }, message);
    },
  });
  mount(
    holder,
    h(
      "details",
      { open: true },
      h("summary", null, "Start a run"),
      document
        ? h("p", null, "A document takes no values for one run; its variants render with values. This renders the default.")
        : inputs.length === 0
          ? h("p", null, "This space declares no parameters.")
          : h("p", null, "Leave a value empty to use its default."),
      ...inputs.map(([, field]) => field),
      h("p", null, start),
    ),
  );
  return holder;
}

// Asks the Hub for a run and moves to its screen.
async function startRun(name: string, body: { params?: { [name: string]: string }; variant?: string } | null, message: HTMLElement): Promise<void> {
  try {
    const run = await send<RunRow>("/api/v1/spaces/" + encodeURIComponent(name) + "/runs", body);
    goToRoute(route("spaces", name, "runs", run.id));
  } catch (e) {
    mount(message, ...failureParts(e));
  }
}

// ---- one run ---------------------------------------------------------------

async function runTab(mine: number, body: HTMLElement, space: SpaceRow, name: string, id: string): Promise<void> {
  const back = link(route("spaces", name, "runs"), "All runs");
  const facts = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const message = h("p", { "aria-live": "polite" });
  const result = h("p", { "aria-live": "polite" }, "Following the log.");
  const log = h("pre", { class: "log", role: "region", tabindex: "0", "aria-label": "Run log" });
  mount(body, back, h("h2", null, "Run"), facts, message, h("h3", null, "Log"), result, log);
  const draw = (run: RunRow): void => {
    const rows: Kid[] = [
      h("dt", null, "State"),
      h("dd", null, stateMark(run.state)),
      h("dt", null, "How"),
      h("dd", null, words(run.trigger) + (run.attempt > 1 ? ", attempt " + String(run.attempt) : "")),
      h("dt", null, "Version"),
      h("dd", null, run.version === null ? "None yet" : String(run.version)),
      h("dt", null, "Asked by"),
      h("dd", null, run.requested_by === null ? "Nobody: the Hub" : bdi(run.requested_by)),
      h("dt", null, "Variant"),
      h("dd", null, run.variant ? bdi(run.variant) : "The default"),
      h("dt", null, "Made"),
      h("dd", null, when(run.created_at)),
      h("dt", null, "Started"),
      h("dd", null, when(run.started_at)),
      h("dt", null, "Ended"),
      h("dd", null, when(run.finished_at)),
    ];
    if (run.scheduled_for) {
      rows.push(h("dt", null, "Firing"), h("dd", null, when(run.scheduled_for)));
    }
    if (run.exit_code !== null) {
      rows.push(h("dt", null, "Exit code"), h("dd", null, String(run.exit_code)));
    }
    if (run.reason) {
      rows.push(
        h("dt", null, "Why it did not succeed"),
        h("dd", null, bdi(run.reason), run.message ? " " : null, run.message ? bdi(run.message) : null),
      );
    }
    const params = run.params ? Object.keys(run.params).sort() : [];
    if (params.length > 0) {
      rows.push(
        h("dt", null, "Parameters"),
        h(
          "dd",
          null,
          h(
            "ul",
            null,
            ...params.map((key) => h("li", null, bdi(key), " = ", h("code", null, valueText(run.params?.[key])))),
          ),
        ),
      );
    }
    mount(
      facts,
      h("dl", null, ...rows),
      mayRun(space) && mayCancel(run)
        ? h(
            "p",
            null,
            on(h("button", { type: "button" }, "Cancel this run"), {
              click: () => {
                void (async () => {
                  try {
                    const answer = await send<RunRow>(runPath(id) + "/cancel", null);
                    mount(message, "Cancel asked: the run is " + words(answer.state) + ".");
                    draw(answer);
                  } catch (e) {
                    mount(message, ...failureParts(e));
                  }
                })();
              },
            }),
          )
        : null,
    );
  };
  const read = async (): Promise<void> => {
    try {
      const run = await call<RunRow>(runPath(id));
      if (!stale(mine)) {
        draw(run);
      }
    } catch (e) {
      if (!stale(mine)) {
        stopped(facts, e);
      }
    }
  };
  await read();
  if (stale(mine)) {
    return;
  }
  const controller = new AbortController();
  stopCurrent = () => controller.abort();
  const lines = logView(log, MAX_LINES, null);
  try {
    await follow(runPath(id) + "/log?follow=true", controller.signal, (frame) => {
      let data: { text?: string; stream?: string; state?: string; message?: string | null };
      try {
        data = JSON.parse(frame.data) as typeof data;
      } catch {
        return;
      }
      if (frame.event === "line" && typeof data.text === "string") {
        lines.push((data.stream === undefined ? "" : words(data.stream) + " ") + lineText(data.text));
      } else if (frame.event === "result") {
        const why = data.message ? " " + visible(cut(data.message, 400)) : "";
        mount(result, "Ended: " + words(data.state ?? "") + "." + why);
        void read();
      }
    });
    if (result.textContent === "Following the log.") {
      mount(result, "The log has ended.");
    }
  } catch (e) {
    if (!controller.signal.aborted) {
      mount(result, ...failureParts(e));
    }
  }
}
