// The integrations attached to a space (stage 6): which services the space
// reaches, and as whom. Shown to collaborators and owners. The owner attaches
// and detaches them, each a strong review (design §5, DB-30): the Hub's page
// names the integration by name, kind and id and as whom it acts, and asks
// for the password and the name of the space typed. An integration attached
// as the owner's is bound to the state the owner saw, which the dashboard
// takes from the space's own answer.

interface AttachmentData {
  integration: string;
  as: string;
  attached_by: string;
  attached_at: string;
}

function attachedWords(as: string): string {
  switch (as) {
    case "viewer":
      return "Viewers: the application gets the token of each viewer who agrees.";
    case "service":
      return "The service: the space gets the integration's own token.";
    case "owner":
      return "The owner: a job gets its owner's token, for the state the owner approved.";
    default:
      return words(as);
  }
}

async function integrationsTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  const at = route("spaces", name, "integrations");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const message = h("p", { "aria-live": "polite" });
  mount(body, h("h2", null, "Integrations"), holder, message);
  try {
    const rows = await call<AttachmentData[]>("/api/v1/spaces/" + encodeURIComponent(name) + "/integrations");
    if (stale(mine)) {
      return;
    }
    const owner = isOwner(space);
    mount(
      holder,
      rows.length === 0
        ? emptyState(
            "No integration is attached to the space.",
            ...(owner ? ["Attach one here, or with ", command("openseat integrations attach"), "."] : []),
          )
        : table(
            ["Integration", "Acts as", "Attached by", "Attached", "Action"],
            rows.map((a) => [
              bdi(a.integration),
              attachedWords(a.as),
              a.attached_by === "" ? "An account that was removed" : bdi(a.attached_by),
              when(a.attached_at),
              owner
                ? on(h("button", { type: "button", "aria-label": "Review detaching " + visible(cut(a.integration, 60)) }, "Detach"), {
                    click: () => {
                      void reviewChange(name, { kind: "integration_detach", integration: a.integration }, at, message);
                    },
                  })
                : "",
            ]),
          ),
      owner ? attachForm(space, name, at, message) : h("p", null, "Only the owner of the space attaches or detaches an integration."),
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

// The form that attaches an integration, by its name, for viewers, as the
// service or as the owner's. For the owner's, the state the owner saw is the
// one the space's answer gives (`owner_approval.current_state`).
function attachForm(space: SpaceRow, name: string, at: string, message: HTMLElement): HTMLElement {
  const which = h("input", { type: "text", id: "attach-integration", placeholder: "github", "aria-label": "Integration" });
  const attach = (as: string): void => {
    const integration = (which as HTMLInputElement).value.trim();
    if (integration === "") {
      mount(message, "Give the name of the integration.");
      return;
    }
    const change: { kind: string; integration: string; as: string; state?: string } = { kind: "integration_attach", integration, as };
    if (as === "owner") {
      const state = space.owner_approval?.current_state;
      if (typeof state !== "string") {
        mount(message, "The Hub did not say what state of the space you saw.");
        return;
      }
      change.state = state;
    }
    void reviewChange(name, change, at, message);
  };
  return h(
    "details",
    null,
    h("summary", null, "Attach an integration"),
    h(
      "p",
      null,
      "Every change here is agreed to on a page of the Hub, with your password and the name of the space typed. An integration attached as the owner's approves the state of the space you see now.",
    ),
    h("div", { class: "field" }, h("label", null, "Integration ", which)),
    h(
      "p",
      null,
      on(h("button", { type: "button" }, "Review attaching it for viewers"), { click: () => attach("viewer") }),
      " ",
      on(h("button", { type: "button" }, "Review attaching it as the service"), { click: () => attach("service") }),
      " ",
      on(h("button", { type: "button" }, "Review attaching it as the owner's"), { click: () => attach("owner") }),
    ),
  );
}
