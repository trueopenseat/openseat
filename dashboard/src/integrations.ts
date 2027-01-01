// The integrations of a space (stage 6, FE-44): which services the space can
// reach, and with whose account. Shown by `space.settings.read`. Each one that
// is connected, and each one the person may connect, is a row with its state and
// one button. Every change is a strong review (design §5, DB-30): the
// Hub's page names the integration by name, kind and id and as whom it acts,
// and asks for the password and the name of the space typed. An integration
// connected as the owner's is bound to the state the owner saw, which the
// dashboard takes from the space's own answer. The API and the command line say
// "attach" and "detach" for what the page calls "connect" and "disconnect".

interface AttachmentData {
  integration: string;
  as: string;
  attached_by: string;
  attached_at: string;
}

// Whose account the application uses, by the Hub's word for it.
function accountWords(as: string): string {
  switch (as) {
    case "viewer":
      return "Each viewer's own, for the viewers who agree";
    case "service":
      return "One shared account, the same for everyone";
    case "owner":
      return "The owner's, in the runs of this job";
    default:
      return words(as);
  }
}

// The ways in which this person may connect an integration to the space, as the
// Hub decides it: the shared account is for who manages the integrations, the
// viewers' for the owner (in a galaxy's space, for who may deploy), the owner's
// for the owner of a job. Nobody does it without `space.deploy`.
function waysOf(space: SpaceRow, kind: string): string[] {
  if (!can(space, "space.deploy")) {
    return [];
  }
  if (kind === "service") {
    return may("server.integrations.manage") ? ["service"] : [];
  }
  const own = !space.galaxy && space.owner === signedInName;
  return [...(own && space.kind === "job" ? ["owner"] : []), ...(own || space.galaxy ? ["viewer"] : [])];
}

async function integrationsTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  const at = route("spaces", name, "integrations");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const place: Place = { at, panel: h("div", null), message: h("p", { "aria-live": "polite" }) };
  mount(body, h("h2", null, "Integrations"), h("p", null, "An integration lets the application of this space use an account at another service."), place.panel, holder, place.message);
  try {
    const [attached, answer] = await Promise.all([
      call<AttachmentData[]>("/api/v1/spaces/" + encodeURIComponent(name) + "/integrations"),
      call<Page<IntegrationRow> | IntegrationRow[]>("/api/v1/integrations"),
    ]);
    if (stale(mine)) {
      return;
    }
    const listed = itemsOf(answer);
    const own = can(space, "space.deploy") && (!!space.galaxy || space.owner === signedInName);
    const rows = listed.filter((i) => own || waysOf(space, i.kind).length > 0 || attached.some((a) => a.integration === i.name));
    mount(
      holder,
      rows.length === 0
        ? listed.length === 0
          ? emptyState("This Hub has no integration.", ...(may("server.integrations.manage") ? ["Add one in ", link(route("admin", "integrations"), "Administration, Integrations"), "."] : ["An administrator of the Hub adds them."]))
          : emptyState("No integration is connected to the space.")
        : table(
            ["Integration", "Whose account it uses", "State", "Action"],
            rows.map((i) => integrationCells(space, name, i, attached.find((a) => a.integration === i.name), own, place)),
            true,
          ),
      own || waysOf(space, "service").length > 0
        ? rows.length === 0 ? null : h("p", { class: "help" }, "You agree to each change on a page of the Hub, with your password and the name of the space typed.")
        : h("p", null, space.galaxy || space.owner === signedInName ? notLet("connect or disconnect an integration") : "Only the owner of the space connects or disconnects an integration."),
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

// One integration: what it is, whose account the space uses or would use, and
// the one thing that can be done about it.
function integrationCells(space: SpaceRow, name: string, i: IntegrationRow, now: AttachmentData | undefined, own: boolean, place: Place): Kid[] {
  const label = visible(cut(i.display_name, 60));
  const ways = waysOf(space, i.kind);
  const connect = (as: string, message: HTMLElement): void => {
    const state = space.owner_approval?.current_state;
    if (as === "owner" && typeof state !== "string") {
      mount(message, "The Hub did not say what state of the space you saw.");
      return;
    }
    void reviewChange(name, { kind: "integration_attach", integration: i.name, as, ...(as === "owner" ? { state } : {}) }, place.at, message);
  };
  const button: HTMLElement = on(h("button", { type: "button", "aria-label": (now ? "Disconnect " : "Connect ") + label }, now ? "Disconnect" : "Connect"), {
    click: () => {
      if (now) {
        void reviewChange(name, { kind: "integration_detach", integration: i.name }, place.at, place.message);
      } else if (ways.length > 1) {
        openPanel(place.panel, connectQuestion(label, ways, connect, () => closePanel(place.panel, button)));
      } else {
        connect(ways[0] ?? "", place.message);
      }
    },
  });
  // The owner may take away what somebody else connected.
  const acts = now ? own || ways.length > 0 : ways.length > 0;
  return [
    h("span", null, h("span", { class: "nm" }, bdi(i.display_name)), h("span", { class: "mt" }, serviceName(i), " (", bdi(i.name), ")")),
    now ? accountWords(now.as) : ways.length > 1 ? "You choose when you connect it" : accountWords(ways[0] ?? (i.kind === "service" ? "service" : "viewer")),
    h(
      "span",
      null,
      h("span", { class: "state", "data-state": !!now && "active" }, now ? "Connected" : "Not connected"),
      now ? h("span", { class: "mt" }, "by ", now.attached_by === "" ? "an account that was removed" : bdi(now.attached_by), ", " + when(now.attached_at).slice(0, 10)) : null,
    ),
    acts ? h("div", { class: "actions" }, button) : now ? "" : h("span", { class: "help" }, "An administrator of the Hub connects it."),
  ];
}

// The question that is asked where the Hub would take more than one answer.
function connectQuestion(label: string, ways: string[], connect: (as: string, message: HTMLElement) => void, close: () => void): HTMLElement {
  const said = note("connect-note");
  let as = ways[0] ?? "";
  return h(
    "section",
    { class: "card panel", "aria-label": "Connect " + label },
    h("h3", null, "Connect " + label),
    choices(
      "Whose account does the application use?",
      "connect-as",
      ways.map((way) => [way, accountWords(way), way === "owner" ? "You approve the state of the space that you see now." : "A run that a schedule starts has no viewer."]),
      as,
      (value) => {
        as = value;
      },
    ),
    h("p", { class: "actions" }, on(h("button", { type: "button", class: "p" }, "Connect"), { click: () => connect(as, said) }), on(h("button", { type: "button" }, "Cancel"), { click: close })),
    said,
  );
}
