// A space's mail settings (stage 3a): whom the runs of a script or a document
// are mailed to. Shown by `space.settings.read`; changed by
// `space.notifications.manage`, through a review of the first strength (design
// §5, "mail lists"). A variant's own settings are shown on the command line and
// changed there.

interface MailData {
  on_success: string[];
  on_failure: string[];
  set_by: string | null;
  revision: number;
}

function listText(list: string[]): string {
  return list.length === 0 ? "Nobody" : list.map((r) => visible(cut(r, 100))).join(", ");
}

async function mailTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  const at = route("spaces", name, "mail");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const message = h("p", { "aria-live": "polite" });
  mount(body, h("h2", null, "Mail"), holder, message);
  try {
    const data = await call<MailData>("/api/v1/spaces/" + encodeURIComponent(name) + "/mail");
    if (stale(mine)) {
      return;
    }
    mount(
      holder,
      h(
        "dl",
        null,
        h("dt", null, "A run that succeeds is mailed to"),
        h("dd", null, listText(data.on_success)),
        h("dt", null, "A run that fails, times out or is lost is mailed to"),
        h("dd", null, listText(data.on_failure)),
        h("dt", null, "Set by"),
        h("dd", null, data.set_by === null ? "Nobody has set them" : bdi(data.set_by)),
      ),
      h(
        "p",
        null,
        "A list holds owner, collaborators, viewers and addresses the Hub allows. A variant has settings of its own, which the command line shows and changes (",
        h("code", null, "openseat mail"),
        ").",
      ),
      can(space, "space.notifications.manage") ? mailForm(name, at, data, message) : h("p", null, notLet("change its mail settings")),
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

function mailForm(name: string, at: string, data: MailData, message: HTMLElement): HTMLElement {
  const success = h("input", { type: "text", id: "mail-success", value: data.on_success.join(", "), "aria-label": "Mailed when a run succeeds" });
  const failure = h("input", { type: "text", id: "mail-failure", value: data.on_failure.join(", "), "aria-label": "Mailed when a run fails" });
  const split = (el: HTMLElement): string[] =>
    (el as HTMLInputElement).value
      .split(",")
      .map((part) => part.trim())
      .filter((part) => part !== "");
  const review = on(h("button", { type: "button" }, "Review the change"), {
    click: () => {
      void reviewChange(name, { kind: "mail_set", on_success: split(success), on_failure: split(failure) }, at, message);
    },
  });
  return h(
    "details",
    null,
    h("summary", null, "Change the mail settings"),
    h("p", null, "Separate the entries with commas. Empty lists mail nobody. You agree to the change on a page of the Hub."),
    h("div", { class: "field" }, h("label", null, "Mailed when a run succeeds ", success)),
    h("div", { class: "field" }, h("label", null, "Mailed when a run fails ", failure)),
    h("p", null, review),
  );
}
