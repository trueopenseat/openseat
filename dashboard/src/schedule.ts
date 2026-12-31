// A space's schedule, its parameters and its variants (stages 2a and 3d), and
// what a change of them goes through. Pausing and resuming a schedule, and
// rendering a variant now, the dashboard's token does itself (design §4).
// Setting and clearing a schedule are a review (design §5, "Confirm"): the
// dashboard prepares it, and the Hub's own page shows it and asks for the
// button. What no route of the API changes (the parameters a document
// declares, a variant's values and schedule) is shown, with where it is
// changed.

interface ScheduleData {
  schedule: string;
  timezone: string;
  missed: string;
  state: string;
  next: string[];
  last: { scheduled_for: string; run_id: string } | null;
}

interface VariantData {
  name: string;
  params: { [name: string]: unknown };
  schedule: { schedule: string; timezone: string; state: string } | null;
  address: string;
  output: { run_id: string; version: number; published_at: string } | null;
}

// What a state of a schedule says, in words.
function scheduleStateWords(state: string): string {
  switch (state) {
    case "active":
      return "Firings start runs.";
    case "paused":
      return "Firings do not happen, and are not made up afterwards.";
    case "waiting":
      return "The space has no active version: firings start nothing until it has one.";
    default:
      return "";
  }
}

interface ReviewData {
  state?: string;
  error?: string | null;
  changes_made?: number | null;
  changes_total?: number | null;
  // What the Hub warned of when it made the change.
  note?: string;
  // Of a review that is `begun`: the changes that go on.
  change_ids?: string[];
}

const LOOK_FIRST = "Look at what is there before you prepare it again.";

// The words a review's outcome is shown in, after the Hub's page sent the
// browser back.
function reviewWords(review: ReviewData): string {
  switch (review.state) {
    case "done":
      return "The change was made.";
    case "begun":
      return "The Hub took the change and is making it. It was not refused.";
    case "failed": {
      const { error, changes_made: made, changes_total: total } = review;
      const code = error ? " (" + visible(cut(error, 60)) + ")" : "";
      const counts = typeof made === "number" && typeof total === "number" ? String(made) + " of " + String(total) + " changes were made." : "";
      // The Hub gives no count where it does not know what was made. With these
      // two codes there can be more than it counts.
      if (made !== 0 && (error === "deploy.interrupted" || error === "storage.database_unavailable" || (counts === "" && typeof total === "number"))) {
        return `The Hub or its database stopped while it made the change${code}. ${counts === "" ? "Nobody knows whether it was made." : "At least " + counts} ${LOOK_FIRST}`;
      }
      return made ? `The Hub made a part of the change and then stopped${code}. ${counts} ${LOOK_FIRST}` : `The change was refused${code}. ${counts}`.trim();
    }
    case "expired":
      return "The review ran out before it was agreed to. Nothing changed.";
    case "running":
      return "The Hub is making the change. If this stays, the Hub stopped before it ended. " + LOOK_FIRST;
    case "waiting":
      return "The review is still waiting on the Hub's page. Nothing changed yet.";
    default:
      return "The Hub did not say how the review ended.";
  }
}

// A change that the Hub took and that ends later. The page has no timer, so the
// person asks how it stands.
function begunChange(id: string): HTMLElement {
  const said = h("div", null, "The space is being brought to the change. ");
  const look = on(h("button", { type: "button", class: "btn s" }, "See how it stands"), {
    click: () => {
      void (async () => {
        try {
          const { state, error, note } = await call<{ state: string; error: { message?: string } | null; note?: string }>("/api/v1/changes/" + encodeURIComponent(id));
          const words = new Map([
            ["queued", "It waits for another change of the space. "],
            ["starting", "The new instances are starting. "],
            ["succeeded", "It is done: the space runs with the change. "],
            ["failed", "It did not work. "],
          ]);
          const { line, whole } = messageParts(error?.message ?? note ?? "");
          mount(said, words.get(state) ?? "The Hub did not say how it stands. ", line, " ", whole);
          look.hidden = state === "succeeded" || state === "failed";
        } catch (e) {
          mount(said, ...failureParts(e), " ");
        }
      })();
    },
  });
  return h("div", { "aria-live": "polite" }, said, look);
}

// Shows how the review the browser came back from ended, in the place the
// frame keeps for notes.
async function showReviewOutcome(id: string, mine: number): Promise<void> {
  const place = document.getElementById("note");
  if (place === null) {
    return;
  }
  try {
    const review = await call<ReviewData>("/api/v1/reviews/" + encodeURIComponent(id));
    if (stale(mine)) {
      return;
    }
    mount(place, h("p", { class: "note" }, reviewWords(review)), review.note ? h("p", { class: "warn" }, visible(cut(review.note, 400))) : null, ...(review.change_ids ?? []).map(begunChange));
  } catch (e) {
    if (stale(mine)) {
      return;
    }
    mount(place, failed(e));
  }
  // The outcome is what the person came back for: the keyboard goes to it.
  focusNode(place);
}

// Prepares a review of one change to the space, and sends the browser to the
// Hub's page for it. `at` is the screen to come back to. A refusal of the
// Hub, when it prepares, is shown in `message`: nothing was prepared.
async function reviewChange(space: string, change: object, at: string, message: HTMLElement, changed?: () => void): Promise<void> {
  try {
    const review = await send<{ id?: unknown; page?: unknown }>("/api/v1/reviews", {
      space,
      changes: [change],
      return_to: "/",
    });
    if (typeof review.id !== "string" || typeof review.page !== "string" || !goToReview(review.id, review.page, at)) {
      mount(message, "The Hub's answer was not a review the dashboard can send you to.");
    }
  } catch (e) {
    if (changed !== undefined && (e as Partial<ApiFailure>).code === "conflict.revision") {
      changed();
      return;
    }
    mount(message, ...failureParts(e));
  }
}

// ---- the schedule ----------------------------------------------------------

async function scheduleTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  const path = "/api/v1/spaces/" + encodeURIComponent(name) + "/schedule";
  const at = route("spaces", name, "schedule");
  const holder = h("div", null);
  const message = h("p", { "aria-live": "polite" });
  mount(body, h("h2", null, "Schedule"), holder, message);
  mount(holder, h("p", { "aria-busy": "true" }, "Loading."));
  const edits = can(space, "space.schedule.edit");
  const form = edits ? scheduleForm(name, at, message) : null;
  const draw = (data: ScheduleData | null): void => {
    if (data === null) {
      mount(
        holder,
        emptyState("No schedule is set.", ...(edits ? ["Set one here, or with ", command("openseat schedule"), "."] : [])),
        form,
      );
      return;
    }
    const paused = data.state === "paused";
    mount(
      holder,
      h(
        "dl",
        null,
        h("dt", null, "Schedule"),
        h("dd", null, h("code", null, visible(cut(data.schedule, 100)))),
        h("dt", null, "Time zone"),
        h("dd", null, bdi(data.timezone)),
        h("dt", null, "Missed firings"),
        h("dd", null, data.missed === "run_once" ? "The newest runs, once" : "None of them runs"),
        h("dt", null, "State"),
        h("dd", null, stateMark(data.state), " ", scheduleStateWords(data.state)),
        h("dt", null, "Next firings"),
        h("dd", null, data.next.length === 0 ? "None" : h("ul", null, ...data.next.map((t) => h("li", null, visible(cut(t, 40)))))),
        h("dt", null, "Last firing"),
        h(
          "dd",
          null,
          data.last === null
            ? "None yet"
            : h("span", null, visible(cut(data.last.scheduled_for, 40)), " ", runLink(space, name, data.last.run_id, "Open its run")),
        ),
      ),
      edits
        ? h(
            "div",
            { class: "actions" },
            on(h("button", { type: "button" }, paused ? "Resume the schedule" : "Pause the schedule"), {
              click: () => {
                void (async () => {
                  try {
                    const answer = await send<ScheduleData>(path + (paused ? "/resume" : "/pause"), null);
                    mount(message, paused ? "The schedule is resumed." : "The schedule is paused.");
                    draw(answer);
                  } catch (e) {
                    mount(message, ...failureParts(e));
                  }
                })();
              },
            }),
            on(h("button", { type: "button" }, "Clear the schedule"), {
              click: () => {
                void reviewChange(name, { kind: "schedule_clear" }, at, message);
              },
            }),
          )
        : null,
      form,
    );
  };
  try {
    const data = await call<ScheduleData>(path);
    if (!stale(mine)) {
      draw(data);
    }
  } catch (e) {
    if (stale(mine)) {
      return;
    }
    if ((e as Partial<ApiFailure>).code === "schedule.not_set") {
      draw(null);
    } else {
      stopped(holder, e);
    }
  }
}

// The form that sets a schedule: its fields, a zone, and whether one missed
// firing is made up. "Review the change" prepares the review; nothing is set
// until the person agrees on the Hub's page.
function scheduleForm(name: string, at: string, message: HTMLElement): HTMLElement {
  const fields = h("input", { type: "text", id: "schedule-fields", placeholder: "0 7 * * 1-5", "aria-label": "Schedule, five fields" });
  const zone = h("input", { type: "text", id: "schedule-zone", placeholder: "UTC", "aria-label": "Time zone" });
  const missed = h("input", { type: "checkbox", id: "schedule-missed" });
  const review = on(h("button", { type: "button" }, "Review the change"), {
    click: () => {
      const text = (fields as HTMLInputElement).value.trim();
      if (text === "") {
        mount(message, "Give the five fields of the schedule.");
        return;
      }
      const change: { kind: string; schedule: string; timezone?: string; missed?: string } = { kind: "schedule_set", schedule: text };
      const where = (zone as HTMLInputElement).value.trim();
      if (where !== "") {
        change.timezone = where;
      }
      if ((missed as HTMLInputElement).checked) {
        change.missed = "run_once";
      }
      void reviewChange(name, change, at, message);
    },
  });
  return h(
    "details",
    null,
    h("summary", null, "Set a schedule"),
    h(
      "p",
      null,
      "A schedule set here lasts until the next deployment, which takes the schedule from the project file. You agree to the change on a page of the Hub.",
    ),
    h("div", { class: "field" }, h("label", null, "Five fields: minute, hour, day of the month, month, day of the week ", fields)),
    h("div", { class: "field" }, h("label", null, "Time zone, empty for UTC ", zone)),
    h("div", { class: "field" }, h("label", null, missed, " If firings are missed, run the newest once")),
    h("p", null, review),
  );
}

// A link to a run, for a person who may read it; the same words for another.
function runLink(space: SpaceRow, name: string, id: string, text: string): Kid {
  return can(space, "space.runs.read") ? link(route("spaces", name, "runs", id), text) : text;
}

// ---- parameters and variants -----------------------------------------------

async function paramsTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  const base = "/api/v1/spaces/" + encodeURIComponent(name);
  const declared = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const variants = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const message = h("p", { "aria-live": "polite" });
  mount(
    body,
    h("h2", null, "Parameters"),
    declared,
    h("h2", null, "Variants"),
    message,
    variants,
    h(
      "p",
      null,
      "The parameters a document declares and its variants are written in the project file (",
      h("code", null, "[params]"),
      " and ",
      h("code", null, "[variants.<name>]"),
      ") and change with a deployment: edit the file, then run ",
      h("code", null, "openseat deploy"),
      ". Values for one run are given when you start it, on the Runs screen.",
    ),
  );
  const drawParams = async (): Promise<void> => {
    // The variants are for everyone who may open the space (DB-36), the
    // declarations for who may read its settings: nobody else asks for them.
    if (!can(space, "space.settings.read")) {
      mount(declared, h("p", null, notLet("read the parameters it declares")));
      return;
    }
    try {
      const answer = await call<{ [name: string]: ParamDecl }>(base + "/params");
      if (stale(mine)) {
        return;
      }
      const keys = Object.keys(answer).sort();
      mount(
        declared,
        keys.length === 0
          ? emptyState(
              "The active version declares no parameters.",
              "Declare them in the project file under ",
              command("[params]"),
              ", then deploy again.",
            )
          : table(
              ["Name", "Type", "Default", "Choices"],
              keys.map((key) => {
                const decl = answer[key];
                return [
                  bdi(key),
                  words(decl?.type ?? ""),
                  h("code", null, valueText(decl?.default)),
                  decl?.choices ? decl.choices.map((c) => valueText(c)).join(", ") : "",
                ];
              }),
            ),
      );
    } catch (e) {
      if (!stale(mine)) {
        stopped(declared, e);
      }
    }
  };
  const drawVariants = async (): Promise<void> => {
    try {
      const answer = await call<VariantData[]>(base + "/variants");
      if (stale(mine)) {
        return;
      }
      mount(
        variants,
        answer.length === 0
          ? emptyState(
            "This space has no variants.",
            "Declare them in the project file under ",
            command("[variants.<name>]"),
            ", then deploy again.",
          )
          : table(
              ["Name", "Values", "Schedule", "Serves", "Address", "Action"],
              answer.map((v) => [
                bdi(v.name),
                valuesText(v.params),
                v.schedule === null
                  ? "None"
                  : h(
                      "span",
                      null,
                      h("code", null, visible(cut(v.schedule.schedule, 100))),
                      " (",
                      bdi(v.schedule.timezone),
                      ") ",
                      stateMark(v.schedule.state),
                    ),
                v.output === null
                  ? "No output yet"
                  : h(
                      "span",
                      null,
                      "Version " + String(v.output.version) + ", ",
                      runLink(space, name, v.output.run_id, "run"),
                      ", " + when(v.output.published_at),
                    ),
                addressLink(v.address),
                variantActions(space, base, name, v, message, () => void drawVariants()),
              ]),
            ),
      );
    } catch (e) {
      if (!stale(mine)) {
        stopped(variants, e);
      }
    }
  };
  await Promise.all([drawParams(), drawVariants()]);
}

function valuesText(values: { [name: string]: unknown }): string {
  const keys = Object.keys(values).sort();
  return keys.length === 0 ? "None" : keys.map((k) => visible(cut(k, 60)) + " = " + valueText(values[k])).join(", ");
}

// Render a variant now, and pause or resume its schedule: what the dashboard's
// token may do about a variant, for a person who may. Its values and its
// schedule are in the project file.
function variantActions(space: SpaceRow, base: string, name: string, variant: VariantData, message: HTMLElement, redraw: () => void): HTMLElement {
  const query = "?variant=" + encodeURIComponent(variant.name);
  const buttons: Kid[] = [];
  if (can(space, "space.runs.start")) {
    buttons.push(
      on(h("button", { type: "button", "aria-label": "Render now: the variant " + visible(cut(variant.name, 60)) }, "Render now"), {
        click: () => {
          void startRun(name, { variant: variant.name }, message);
        },
      }),
    );
  }
  if (variant.schedule !== null && can(space, "space.schedule.edit")) {
    const paused = variant.schedule.state === "paused";
    buttons.push(
      on(
        h(
          "button",
          { type: "button", "aria-label": (paused ? "Resume" : "Pause") + " the schedule of the variant " + visible(cut(variant.name, 60)) },
          paused ? "Resume" : "Pause",
        ),
        {
          click: () => {
            void (async () => {
              try {
                await send<ScheduleData>(base + "/schedule/" + (paused ? "resume" : "pause") + query, null);
                mount(message, "The schedule of the variant is " + (paused ? "resumed." : "paused."));
                redraw();
              } catch (e) {
                mount(message, ...failureParts(e));
              }
            })();
          },
        },
      ),
    );
  }
  return h("div", { class: "actions" }, ...buttons);
}
