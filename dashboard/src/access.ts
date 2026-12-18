// A space's access (stage 6): who may open it, and the rules that give users
// and groups a role. Shown to the owner, who alone changes it, by a strong
// review (design §5): the Hub's page lists each rule given, replaced or lost,
// each person by name and kind, and asks for the password and the name of the
// space typed. The review replaces the whole list, so each button here sends
// the list as it would be.

interface AccessRuleData {
  principal_kind: string;
  principal: string;
  role: string;
}

interface AccessData {
  visibility: string;
  rules: AccessRuleData[];
  revision: number;
}

const VISIBILITIES: [string, string, string][] = [
  ["private", "Private", "Only the owner and the people and groups below open it."],
  ["all_users", "All users", "Everyone with an account on this Hub opens it."],
  ["public", "Public", "Anyone opens it, with no sign-in."],
];

function visibilityWords(visibility: string): string {
  const found = VISIBILITIES.find(([key]) => key === visibility);
  return found === undefined ? words(visibility) : found[1] + ". " + found[2];
}

async function accessTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  const at = route("spaces", name, "access");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const message = h("p", { "aria-live": "polite" });
  mount(body, h("h2", null, "Access"), holder, message);
  if (!isOwner(space)) {
    mount(holder, h("p", null, "Only the owner of the space sees and changes who may open it."));
    return;
  }
  try {
    const data = await call<AccessData>("/api/v1/spaces/" + encodeURIComponent(name) + "/access");
    if (stale(mine)) {
      return;
    }
    const ask = (visibility: string, rules: AccessRuleData[]): void => {
      void reviewChange(name, { kind: "access", visibility, rules }, at, message);
    };
    mount(
      holder,
      h(
        "dl",
        null,
        h("dt", null, "Who may open it"),
        h("dd", null, visibilityWords(data.visibility)),
        h("dt", null, "The owner"),
        h("dd", null, bdi(space.owner), " has every role, with no rule."),
      ),
      h(
        "div",
        { class: "actions" },
        ...VISIBILITIES.filter(([key]) => key !== data.visibility).map(([key, label]) =>
          on(h("button", { type: "button", "aria-label": "Review making the space " + label }, "Make it " + label.toLowerCase()), {
            click: () => ask(key, data.rules),
          }),
        ),
      ),
      h("h3", null, "Rules"),
      data.rules.length === 0
        ? h("p", null, "No rule gives a user or a group a role.")
        : table(
            ["Who", "Kind", "Role", "Action"],
            data.rules.map((rule) => [
              bdi(rule.principal),
              words(rule.principal_kind),
              words(rule.role),
              ruleActions(rule, data, ask),
            ]),
          ),
      ruleForm(data, ask, message),
    );
  } catch (e) {
    if (!stale(mine)) {
      mount(holder, failed(e));
    }
  }
}

function sameRule(a: AccessRuleData, b: AccessRuleData): boolean {
  return a.principal_kind === b.principal_kind && a.principal === b.principal;
}

// The buttons of one rule: another role for the same person or group, or the
// rule taken away.
function ruleActions(rule: AccessRuleData, data: AccessData, ask: (visibility: string, rules: AccessRuleData[]) => void): HTMLElement {
  const label = visible(cut(rule.principal, 60));
  const buttons: Kid[] = ["viewer", "collaborator"]
    .filter((role) => role !== rule.role)
    .map((role) =>
      on(h("button", { type: "button", "aria-label": "Review making " + label + " a " + role }, "Make " + role), {
        click: () => {
          ask(
            data.visibility,
            data.rules.map((r) => (sameRule(r, rule) ? { principal_kind: r.principal_kind, principal: r.principal, role } : r)),
          );
        },
      }),
    );
  buttons.push(
    on(h("button", { type: "button", "aria-label": "Review taking away the rule of " + label }, "Take away"), {
      click: () => {
        ask(
          data.visibility,
          data.rules.filter((r) => !sameRule(r, rule)),
        );
      },
    }),
  );
  return h("div", { class: "actions" }, ...buttons);
}

// The form that gives a user or a group a role. A person or group that has a
// rule already gets the new role in its place.
function ruleForm(data: AccessData, ask: (visibility: string, rules: AccessRuleData[]) => void, message: HTMLElement): HTMLElement {
  const who = h("input", { type: "text", id: "access-who", placeholder: "bob", "aria-label": "User or group name" });
  const group = h("input", { type: "checkbox", id: "access-group" });
  const give = (role: string): void => {
    const principal = (who as HTMLInputElement).value.trim();
    if (principal === "") {
      mount(message, "Give the name of the user or the group.");
      return;
    }
    const rule: AccessRuleData = {
      principal_kind: (group as HTMLInputElement).checked ? "group" : "user",
      principal,
      role,
    };
    ask(data.visibility, [...data.rules.filter((r) => !sameRule(r, rule)), rule]);
  };
  return h(
    "details",
    null,
    h("summary", null, "Give a user or a group a role"),
    h(
      "p",
      null,
      "A viewer opens the space. A collaborator also deploys, rolls back, and changes its settings and secrets. The change is agreed to on a page of the Hub, with your password and the name of the space typed.",
    ),
    h("div", { class: "field" }, h("label", null, "Name ", who)),
    h("div", { class: "field" }, h("label", null, group, " It is a group")),
    h(
      "p",
      null,
      on(h("button", { type: "button" }, "Review making a viewer"), { click: () => give("viewer") }),
      " ",
      on(h("button", { type: "button" }, "Review making a collaborator"), { click: () => give("collaborator") }),
    ),
  );
}
