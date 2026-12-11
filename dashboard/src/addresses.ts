// A space's addresses (stage 2a and 2b): shown, and added, taken off and made
// the one that names the space through a review. The API shows them to the
// owner alone, and every change is strong (design §5, DB-30): the person gives
// the password and types the space's name on the Hub's own page.

interface AddressData {
  value: string;
  kind: string;
  primary: boolean;
  url: string;
  certificate?: boolean | null;
}

// Whether the caller is the space's owner, who alone changes its addresses and
// its mail. `my_role` is absent for a space seen through its visibility and for
// an administrator without a role: no button then (the Hub would refuse).
function isOwner(space: SpaceRow): boolean {
  return space.my_role === "owner";
}

// Whether the caller is a collaborator or the owner, who may change what a
// collaborator may (the Git source).
function mayChange(space: SpaceRow): boolean {
  return space.my_role === "collaborator" || space.my_role === "owner";
}

function kindWords(kind: string): string {
  switch (kind) {
    case "generated":
      return "Made from the name";
    case "alias":
      return "Alias";
    case "domain":
      return "Custom domain";
    default:
      return words(kind);
  }
}

async function addressesTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  const at = route("spaces", name, "addresses");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const message = h("p", { "aria-live": "polite" });
  mount(body, h("h2", null, "Addresses"), holder, message);
  // The API shows addresses to the owner alone; a collaborator or a viewer is
  // told so without asking it.
  if (space.my_role === "collaborator" || space.my_role === "viewer") {
    mount(holder, h("p", null, "Only the owner of the space sees and changes its addresses."));
    return;
  }
  try {
    const rows = await call<AddressData[]>("/api/v1/spaces/" + encodeURIComponent(name) + "/addresses");
    if (stale(mine)) {
      return;
    }
    const owner = isOwner(space);
    mount(
      holder,
      rows.length === 0
        ? h("p", null, "The space has no address.")
        : table(
            ["Address", "Kind", "Names the space", "Certificate", "Link", "Action"],
            rows.map((a) => [
              bdi(a.value),
              kindWords(a.kind),
              a.primary ? "Yes" : "",
              a.kind === "domain" ? (a.certificate === true ? "Served" : "Not served: no certificate covers it") : "",
              addressLink(a.url),
              owner ? addressActions(name, at, a, message) : "",
            ]),
          ),
      owner ? addressForm(name, at, message) : h("p", null, "Only the owner of the space changes its addresses."),
    );
  } catch (e) {
    if (!stale(mine)) {
      mount(holder, failed(e));
    }
  }
}

function addressActions(name: string, at: string, address: AddressData, message: HTMLElement): HTMLElement {
  const label = visible(cut(address.value, 60));
  const buttons: Kid[] = [];
  if (!address.primary) {
    buttons.push(
      on(h("button", { type: "button", "aria-label": "Make " + label + " the address that names the space" }, "Make primary"), {
        click: () => {
          void reviewChange(name, { kind: "address_primary", value: address.value }, at, message);
        },
      }),
    );
  }
  if (address.kind === "alias" || address.kind === "domain") {
    buttons.push(
      on(h("button", { type: "button", "aria-label": "Take " + label + " off the space" }, "Take off"), {
        click: () => {
          void reviewChange(name, { kind: "address_remove", value: address.value }, at, message);
        },
      }),
    );
  }
  return h("div", { class: "actions" }, ...buttons);
}

// Two forms: an alias, and a custom domain. Nothing changes until the person
// has read the change on the Hub's page and proved who they are.
function addressForm(name: string, at: string, message: HTMLElement): HTMLElement {
  const alias = h("input", { type: "text", id: "address-alias", placeholder: "sales-report", "aria-label": "Alias" });
  const domain = h("input", { type: "text", id: "address-domain", placeholder: "reports.example.com", "aria-label": "Custom domain" });
  const ask = (input: HTMLElement, domainKind: boolean): void => {
    const value = (input as HTMLInputElement).value.trim();
    if (value === "") {
      mount(message, domainKind ? "Give the domain." : "Give the alias.");
      return;
    }
    const change: { kind: string; value: string; domain?: boolean } = { kind: "address_add", value };
    if (domainKind) {
      change.domain = true;
    }
    void reviewChange(name, change, at, message);
  };
  return h(
    "details",
    null,
    h("summary", null, "Add an address"),
    h("p", null, "Every change of an address is agreed to on a page of the Hub, with your password and the name of the space typed."),
    h("div", { class: "field" }, h("label", null, "An alias: a name of letters, digits and dashes ", alias)),
    h("p", null, on(h("button", { type: "button" }, "Review adding the alias"), { click: () => ask(alias, false) })),
    h("div", { class: "field" }, h("label", null, "A custom domain ", domain)),
    h("p", null, on(h("button", { type: "button" }, "Review adding the domain"), { click: () => ask(domain, true) })),
  );
}
