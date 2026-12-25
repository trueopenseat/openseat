// A space's notification (webhooks, W5a): the one address the Hub tells when a
// run or a deployment of the space ends. The page shows the host the Hub posts
// to, never the address or the signing secret (the API sends neither). Setting
// it, making a new secret and asking for a test delivery show a secret once, so
// they are done with the command line, which this page shows; clearing it is a
// review of the first strength, as for the mail settings, and needs
// `space.notifications.manage`.

interface NotifyData {
  host: string;
  on: string;
  set_by?: string | null;
  revision: number;
  suspended?: string | null;
  last_outcome?: string | null;
  last_outcome_at?: string | null;
  given_up: number;
  dropped: number;
}

// Why a notification is suspended, in words.
function suspendedWords(reason: string): string {
  switch (reason) {
    case "owner_changed":
      return "the owner of the space changed. The new owner sets it again, which makes a new signing secret";
    default:
      return words(reason);
  }
}

// What the last delivery came to: a status code, or the name of the cause.
function outcomeWords(outcome: string): string {
  switch (outcome) {
    case "connect":
      return "no connection";
    case "timeout":
      return "no answer in time";
    case "tls":
      return "the secure connection was refused";
    case "address_refused":
      return "the address is refused by the Hub's rule for addresses";
    case "redirect":
      return "the receiver answered with a redirect, which is not followed";
    case "expired":
      return "given up after 24 hours";
    default:
      return visible(cut(outcome, 40));
  }
}

function count(n: number, one: string, many: string): string {
  return String(n) + " " + (n === 1 ? one : many);
}

// Whether the Hub says notifications are on. Unknown when the Hub does not
// say, which shows nothing about it.
async function notificationsAreOff(): Promise<boolean> {
  try {
    const meta = await call<{ features?: string[] }>("/api/v1/meta");
    return !(meta.features ?? []).includes("notifications");
  } catch {
    return false;
  }
}

function commandBlock(lines: string[]): HTMLElement {
  return h("pre", { class: "log" }, h("code", null, lines.join("\n")));
}

// The commands that make what the page does not: given the space's name.
function notifyCommands(name: string, set: boolean): HTMLElement {
  const space = visible(cut(name, 100));
  return h(
    "div",
    null,
    h(
      "p",
      null,
      set
        ? "Setting a new address, a new signing secret and a test delivery are done with the command line, because each shows a secret once, and the dashboard never sees one:"
        : "A notification is set with the command line, because it shows a signing secret once, and the dashboard never sees one:",
    ),
    commandBlock(
      set
        ? [
            "openseat notify -s " + space + " --url <https address> --on failure",
            "openseat notify -s " + space + " --rotate-secret",
            "openseat notify -s " + space + " --test",
          ]
        : ["openseat notify -s " + space + " --url <https address> --on failure"],
    ),
  );
}

async function notifyTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  const path = "/api/v1/spaces/" + encodeURIComponent(name) + "/notify";
  const manages = can(space, "space.notifications.manage");
  const at = route("spaces", name, "notify");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const message = h("p", { "aria-live": "polite" });
  mount(body, h("h2", null, "Notifications"), holder, message);
  const [off, shown] = await Promise.all([
    notificationsAreOff(),
    call<NotifyData>(path).then(
      (data) => ({ data }),
      (e: unknown) => ({ error: e }),
    ),
  ]);
  if (stale(mine)) {
    return;
  }
  const offNote = off
    ? h(
        "p",
        { class: "note" },
        "Notifications are off on this Hub: the operator turns them on with ",
        h("code", null, "notifications.enabled"),
        ". Nothing is sent, and a notification cannot be set until then.",
      )
    : null;
  if ("error" in shown) {
    if ((shown.error as Partial<ApiFailure>).code === "notify.not_set") {
      mount(
        holder,
        offNote,
        emptyState(
          "The space has no notification. When a run or a deployment of it ends, nobody is told.",
          ...(manages ? ["Set one with ", command("openseat notify"), "."] : []),
        ),
        notifyCommands(name, false),
      );
    } else {
      stopped(holder, shown.error);
    }
    return;
  }
  const data = shown.data;
  mount(
    holder,
    offNote,
    h(
      "dl",
      null,
      h("dt", null, "Posts to"),
      h("dd", null, bdi(data.host), " (the address itself is never shown)"),
      h("dt", null, "Told when"),
      h("dd", null, data.on === "always" ? "A run or a deployment ends, whatever the outcome" : "A run or a deployment ends in failure"),
      h("dt", null, "State"),
      h(
        "dd",
        null,
        data.suspended
          ? "Suspended: " + suspendedWords(data.suspended) + ". Nothing is sent meanwhile."
          : "Active",
      ),
      h("dt", null, "Set by"),
      h("dd", null, data.set_by ? bdi(data.set_by) : "An account that is gone"),
      h("dt", null, "Last delivery"),
      h(
        "dd",
        null,
        data.last_outcome
          ? outcomeWords(data.last_outcome) + (data.last_outcome_at ? ", " : "")
          : "Nothing yet",
        data.last_outcome && data.last_outcome_at ? when(data.last_outcome_at) : null,
      ),
      h("dt", null, "Given up"),
      h("dd", null, count(data.given_up, "notification", "notifications") + " (the receiver did not take them)"),
      h("dt", null, "Dropped"),
      h("dd", null, count(data.dropped, "notification", "notifications") + " (to make room for newer ones)"),
    ),
    manages
      ? h(
          "div",
          { class: "actions" },
          on(h("button", { type: "button" }, "Clear the notification"), {
            click: () => {
              void reviewChange(name, { kind: "notify_clear" }, at, message);
            },
          }),
        )
      : h("p", null, notLet("clear its notification")),
    notifyCommands(name, true),
  );
}
