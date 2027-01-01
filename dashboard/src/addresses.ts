// A space's addresses (stage 2a and 2b): shown, and added, taken off and made
// the one that names the space through a review. The API shows them by
// `space.access.read`, and every change (`space.addresses.manage`) is strong
// (design §5, DB-30): the person gives the password and types the space's name
// on the Hub's own page.

interface AddressData {
  value: string;
  kind: string;
  primary: boolean;
  url: string;
  certificate?: boolean | null;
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
  try {
    const rows = await call<AddressData[]>("/api/v1/spaces/" + encodeURIComponent(name) + "/addresses");
    if (stale(mine)) {
      return;
    }
    const change = can(space, "space.addresses.manage");
    mount(
      holder,
      rows.length === 0
        ? emptyState(
            "The space has no address.",
            ...(change ? ["Add one here, or with ", command("openseat addresses add"), "."] : []),
          )
        : table(
            ["Address", "Kind", "Names the space", "Certificate", "Link", "Action"],
            rows.map((a) => [
              bdi(a.value),
              kindWords(a.kind),
              a.primary ? "Yes" : "",
              a.kind === "domain" ? (a.certificate === true ? "Served" : "Not served: no certificate covers it") : "",
              addressLink(a.url),
              change ? addressActions(name, at, a, message) : "",
            ]),
          ),
      change && rows.length > 1
        ? stateControl(
            "The address that names the space",
            "address-primary",
            rows.map((a) => [a.value, visible(cut(a.value, 60)), ""]),
            rows.find((a) => a.primary)?.value ?? "",
            (value) => reviewChange(name, { kind: "address_primary", value }, at, message),
          )
        : null,
      change ? addressForm(name, at, message) : h("p", null, notLet("change its addresses")),
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

function addressActions(name: string, at: string, address: AddressData, message: HTMLElement): HTMLElement {
  const label = visible(cut(address.value, 60));
  const buttons: Kid[] = [];
  if (address.kind === "alias" || address.kind === "domain") {
    buttons.push(
      on(h("button", { type: "button", "aria-label": "Take off the space: " + label }, "Take off"), {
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
