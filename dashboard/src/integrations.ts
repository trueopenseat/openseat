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

// As whom this person may connect an integration to the space, as the Hub
// decides it, or null: the shared account is for who manages the integrations;
// in a job an account at the service is the owner's, for its owner, as a run
// has no viewer; elsewhere it is the viewers', for the owner (in a galaxy's
// space, for who may deploy). Nobody does it without `space.deploy`.
function wayOf(space: SpaceRow, kind: string): string | null {
  if (!can(space, "space.deploy")) {
    return null;
  }
  if (kind === "service") {
    return may("server.integrations.manage") ? "service" : null;
  }
  const own = !space.galaxy && space.owner === signedInName;
  if (space.kind === "job") {
    return own ? "owner" : null;
  }
  return own || space.galaxy ? "viewer" : null;
}

async function integrationsTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  const at = route("spaces", name, "integrations");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const message = h("p", { "aria-live": "polite" });
  mount(body, h("h2", null, "Integrations"), h("p", null, "An integration lets the application of this space use an account at another service."), holder, message);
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
    const rows = listed.filter((i) => own || wayOf(space, i.kind) !== null || attached.some((a) => a.integration === i.name));
    mount(
      holder,
      rows.length === 0
        ? listed.length === 0
          ? emptyState("This Hub has no integration.", ...(may("server.integrations.manage") ? ["Add one in ", link(route("admin", "integrations"), "Administration, Integrations"), "."] : ["An administrator of the Hub adds them."]))
          : emptyState("No integration is connected to the space.")
        : table(
            ["Integration", "Whose account it uses", "State", "Action"],
            rows.map((i) => integrationCells(space, name, i, attached.find((a) => a.integration === i.name), own, at, message)),
            true,
          ),
      own || wayOf(space, "service") !== null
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
function integrationCells(space: SpaceRow, name: string, i: IntegrationRow, now: AttachmentData | undefined, own: boolean, at: string, message: HTMLElement): Kid[] {
  const way = wayOf(space, i.kind);
  const review = (): void => {
    const state = space.owner_approval?.current_state;
    if (now) {
      void reviewChange(name, { kind: "integration_detach", integration: i.name }, at, message);
    } else if (way === "owner" && typeof state !== "string") {
      mount(message, "The Hub did not say what state of the space you saw.");
    } else {
      void reviewChange(name, { kind: "integration_attach", integration: i.name, as: way, ...(way === "owner" ? { state } : {}) }, at, message);
    }
  };
  // What a job can do with an account at the service, before the click.
  const job = space.kind === "job" && i.kind !== "service";
  const more = !job
    ? null
    : now
      ? now.as === "viewer" ? "A job has no viewer: its runs get no token this way." : null
      : way === null ? "A job has no viewer, so it can only use a shared account." : "Connecting it approves the state of the space that you see now.";
  // The owner may take away what somebody else connected.
  const acts = way !== null || (now && own);
  const verb = now ? "Disconnect" : "Connect";
  return [
    h("span", null, h("span", { class: "nm" }, bdi(i.display_name)), h("span", { class: "mt" }, serviceName(i), " (", bdi(i.name), ")")),
    h("div", null, !now && job && way === null ? "None" : accountWords(now ? now.as : (way ?? (i.kind === "service" ? "service" : "viewer"))), more === null ? null : h("div", { class: "help" }, more)),
    h(
      "span",
      null,
      h("span", { class: "state", "data-state": !!now && "active" }, now ? "Connected" : "Not connected"),
      now ? h("span", { class: "mt" }, "by ", now.attached_by === "" ? "an account that was removed" : bdi(now.attached_by), ", " + when(now.attached_at).slice(0, 10)) : null,
    ),
    acts
      ? h("div", { class: "actions" }, on(h("button", { type: "button", "aria-label": verb + " " + visible(cut(i.display_name, 60)) }, verb), { click: review }))
      : now || i.kind !== "service" ? "" : h("span", { class: "help" }, "An administrator of the Hub connects it."),
  ];
}
