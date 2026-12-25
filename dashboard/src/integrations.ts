// The integrations attached to a space (stage 6): which services the space
// reaches, and as whom. Shown by `space.settings.read`. The owner in person,
// with `space.deploy`, attaches and detaches them, each a strong review (design §5, DB-30): the
// Hub's page names the integration by name, kind and id and as whom it acts,
// and asks for the password and the name of the space typed. An integration attached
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
    // The Hub asks for the owner in person, and for `space.deploy` to prepare
    // the review: a server role may reach less than its holder's own space.
    const own = space.owner === signedInName;
    const owner = own && can(space, "space.deploy");
    let listed: IntegrationRow[] | null = null;
    if (owner) {
      try {
        listed = itemsOf(await call<Page<IntegrationRow> | IntegrationRow[]>("/api/v1/integrations"));
      } catch {
        listed = null;
      }
      if (stale(mine)) {
        return;
      }
    }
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
      owner ? attachForm(space, name, at, message, listed) : h("p", null, own ? notLet("attach or detach an integration") : "Only the owner of the space attaches or detaches an integration."),
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

// The form that attaches an integration, for viewers, as the service or as
// the owner's. The integrations are those the Hub lists (a radio group, as the
// page has no menu); if the Hub does not list them the name is typed. What the
// Hub enforces is followed: the service's own token only for an integration
// of kind `service`, the viewers' and the owner's only for kind `user`. For the
// owner's, the state the owner saw is the one the space's answer gives
// (`owner_approval.current_state`).
function attachForm(space: SpaceRow, name: string, at: string, message: HTMLElement, listed: IntegrationRow[] | null): HTMLElement {
  const typed = h("input", { type: "text", id: "attach-integration", placeholder: "github", "aria-label": "Integration" }) as HTMLInputElement;
  let integration = "";
  let as = "viewer";
  // The owner's token is for a job; a space of another kind is refused (the
  // space's own answer says its kind).
  const notJob = space.kind !== undefined && space.kind !== "job";
  const ASES: [string, string, string][] = [
    ["viewer", "Viewers", attachedWords("viewer")],
    ["service", "The service", attachedWords("service")],
    ["owner", "The owner", notJob ? "Not offered: only a job can use its owner's token, and this space is a " + visible(space.kind ?? "") + "." : attachedWords("owner")],
  ];
  const pick = (id: string, on: boolean): void => {
    const radio = document.getElementById(id);
    if (radio instanceof HTMLInputElement) {
      radio.checked = on;
    }
  };
  const allow = (found: IntegrationRow | undefined): void => {
    for (const [key] of ASES) {
      const radio = document.getElementById("attach-as-" + key);
      if (radio instanceof HTMLInputElement) {
        radio.disabled = (key === "owner" && notJob) || (found !== undefined && (key === "service") !== (found.kind === "service"));
      }
    }
    if (found !== undefined) {
      as = found.kind === "service" ? "service" : "viewer";
      for (const [key] of ASES) {
        pick("attach-as-" + key, key === as);
      }
    }
  };
  const which =
    listed === null || listed.length === 0
      ? h("div", { class: "field" }, h("label", null, "Integration ", typed))
      : choices(
          "Integration",
          "attach-integration",
          listed.map((i): [string, string, string] => [i.name, i.display_name, i.name + ", " + (i.kind === "service" ? "one shared identity" : "each user their own")]),
          "",
          (v) => {
            integration = v;
            allow(listed.find((i) => i.name === v));
          },
        );
  const asGroup = choices("Acts as", "attach-as", ASES, as, (v) => {
    as = v;
  });
  const ownerRadio = asGroup.querySelector("#attach-as-owner");
  if (notJob && ownerRadio instanceof HTMLInputElement) {
    ownerRadio.disabled = true;
  }
  return h(
    "details",
    null,
    h("summary", null, "Attach an integration"),
    h("p", null, "Every change here is agreed to on a page of the Hub, with your password and the name of the space typed. An integration attached as the owner's approves the state of the space you see now."),
    which,
    asGroup,
    h(
      "p",
      { class: "actions" },
      on(h("button", { type: "button", class: "p" }, "Review attaching it"), {
        click: () => {
          const chosen = listed === null || listed.length === 0 ? typed.value.trim() : integration;
          if (chosen === "") {
            mount(message, "Choose the integration to attach.");
            return;
          }
          const change: { kind: string; integration: string; as: string; state?: string } = { kind: "integration_attach", integration: chosen, as };
          if (as === "owner") {
            const state = space.owner_approval?.current_state;
            if (typeof state !== "string") {
              mount(message, "The Hub did not say what state of the space you saw.");
              return;
            }
            change.state = state;
          }
          void reviewChange(name, change, at, message);
        },
      }),
    ),
  );
}
