// A space's access (stage 6): who may open it, and the rules that give users
// and groups a role. Shown to a person with `space.access.read`; one with
// `space.access.manage` changes it, by a strong review (design §5), and gives
// only a role that holds nothing they do not hold here. The Hub's page lists each rule given, replaced or lost,
// each person by name and kind, and asks for the password and the name of the
// space typed. The review replaces the whole list, so each button applies the
// one action that was clicked to the list that the page shows, and sends the
// list as it would be with the revision it was read at. If somebody changed the
// space since, the Hub prepares nothing, and the page shows the access anew.

interface AccessRuleData {
  principal_kind: string;
  principal: string;
  role: string;
}

// One reason why somebody may use the space. `bound_rule` is a rule that
// counts only while its user is a member of the galaxy that owns the space.
interface AccessSourceData {
  source: string;
  principal_kind?: string;
  principal?: string;
  space_role?: string;
  asleep?: boolean;
  disabled?: boolean;
  galaxy_role?: string;
  holders?: number;
  group?: string;
  visibility?: string;
}

interface AccessData {
  visibility: string;
  rules: AccessRuleData[];
  galaxy_bound?: AccessRuleData[];
  every_space_roles?: string[];
  sources?: AccessSourceData[];
  revision: number;
}

interface NextAccess {
  visibility: string;
  rules: AccessRuleData[];
  end_bound?: { principal_kind: string; principal: string }[];
}

// What one click does to the access as the page shows it, or why it
// cannot. The Hub keeps a rule bound to the galaxy that is not in `end_bound`,
// unless a rule for the same user takes its place.
type AccessEdit = (data: AccessData) => NextAccess | string;
type Ask = (edit: AccessEdit) => void;
// The permissions of a role that the person does not hold in the space.
type Lacks = (role: RoleData) => string[];

const VISIBILITIES: [string, string, string][] = [
  ["private", "Private", "Only the owner and the people and groups below open it."],
  ["all_users", "All users", "Everyone with an account on this Hub opens it."],
  ["public", "Public", "Anyone opens it, with no sign-in."],
];

function visibilityWords(visibility: string): string {
  const found = VISIBILITIES.find(([key]) => key === visibility);
  return found === undefined ? words(visibility) : found[1] + ". " + found[2];
}

// What the tables are made from. An older Hub does not say why somebody may use
// the space: then the rules and the visibility do.
function sourcesOf(data: AccessData): AccessSourceData[] {
  const from = (source: string, rules: AccessRuleData[]): AccessSourceData[] => rules.map((r) => ({ source, principal_kind: r.principal_kind, principal: r.principal, space_role: r.role }));
  return (
    data.sources ?? [
      ...from("rule", data.rules),
      ...from("bound_rule", data.galaxy_bound ?? []),
      ...(data.visibility === "private" ? [] : [{ source: "visibility", visibility: data.visibility, space_role: "viewer" }]),
    ]
  );
}

// `said` is what the part says once it is drawn.
async function accessTab(mine: number, body: HTMLElement, space: SpaceRow, name: string, said = ""): Promise<void> {
  const at = route("spaces", name, "access");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const message = h("p", { "aria-live": "polite" });
  mount(body, h("h2", null, "Access"), holder, message);
  if (!can(space, "space.access.read")) {
    mount(holder, h("p", null, notLet("see who may open it")));
    return;
  }
  const manages = can(space, "space.access.manage");
  try {
    const data = await call<AccessData>("/api/v1/spaces/" + encodeURIComponent(name) + "/access");
    let roles: RoleData[] = [];
    let all: PermissionData[] = [];
    let unread: unknown = null;
    if (manages) {
      try {
        [roles, all] = await Promise.all([rolesOf("space"), catalogue()]);
      } catch (e) {
        unread = e;
      }
    }
    if (stale(mine)) {
      return;
    }
    const held = new Set(space.my_permissions);
    const lacks: Lacks = (role) => lacking(role, held, all);
    // Everyone holds the role `viewer` in a space that is not private, so the
    // Hub lets only a person who may give that role open or close the space.
    // Where the roles could not be read the buttons stay, and the Hub decides.
    // Here and in `sourcesOf` alone a role is known by its name: the Hub gives visitors the
    // seeded role of this name, which nobody can rename or delete. It decides
    // what the role holds, never what the person is.
    const closed = data.visibility === "private";
    const sources = sourcesOf(data).filter((s) => sourceWords(s).length > 0);
    const fixed = roles.some((role) => role.name === "viewer" && lacks(role).length > 0);
    const ask: Ask = (edit) => {
      const next = edit(data);
      if (typeof next === "string") {
        mount(message, next);
        return;
      }
      void reviewChange(name, { kind: "access", ...next, revision: data.revision }, at, message, () => {
        if (!stale(mine)) {
          void accessTab(mine, body, space, name, "Somebody changed this space since the page was shown, so no review was prepared. The access is shown as it is now: look at it and choose again.");
        }
      });
    };
    mount(
      holder,
      h(
        "dl",
        null,
        h("dt", null, "Who may open it"),
        h("dd", null, visibilityWords(data.visibility)),
        h("dt", null, "The owner"),
        h("dd", null, ownerOf(space), space.galaxy ? ". Its members have what their role in the galaxy gives in its spaces." : " has every role, with no rule."),
      ),
      !manages
        ? h("p", null, notLet("change this"))
        : h(
            "div",
            { class: "actions" },
            ...VISIBILITIES.filter(([key]) => key !== data.visibility && !(fixed && (key === "private") !== closed)).map(([key, label]) =>
              on(h("button", { type: "button", "aria-label": "Make it " + label.toLowerCase() + ": review making the space " + label }, "Make it " + label.toLowerCase()), {
                click: () => ask((now) => ({ visibility: key, rules: now.rules })),
              }),
            ),
          ),
      manages && fixed ? h("p", null, notLet(closed ? "open it to all users or the public" : "make it private")) : null,
      h("h3", null, "Who can use this space, and why"),
      space.galaxy && !space.my_galaxy_permissions?.[0] ? h("p", null, "Members of the galaxy can use it too. Who they are is shown to its members.") : null,
      sources.length === 0
        ? emptyState("No rule gives a user or a group a role.", ...(manages ? ["Give one here, or with ", command("openseat access grant"), "."] : []))
        : table(
            ["Who", "Why", "Role", ...(manages ? ["Action"] : [])],
            sources.map((s, i) => [
              ...sourceWords(s),
              s.visibility === "public" ? "can only open it" : bdi(s.space_role ?? ""),
              ...(manages ? [s.principal === undefined ? "" : ruleActions("access-rule-" + String(i), s, roles, lacks, ask, message)] : []),
            ]),
            true,
          ),
      sources.length === 0 ? null : h("p", null, "What a user may do is also limited by their server role."),
      data.every_space_roles?.[0] ? h("p", null, "On this Hub, these server roles reach every space: ", bdi(data.every_space_roles.join(", ")), ".") : null,
      !manages
        ? null
        : unread === null
          ? ruleForm(roles, lacks, ask, message)
          : h("div", null, h("p", null, "No role can be given here now: the Hub's roles could not be read."), failed(unread)),
    );
    if (said !== "") {
      mount(message, said);
      focusNode(message);
    }
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

// Who one source lets in, and why; nothing for one that this page does not know.
function sourceWords(s: AccessSourceData): Kid[] {
  const off = s.disabled ? ". The account is disabled, so it gives nothing." : "";
  switch (s.source) {
    case "rule":
      return [bdi(s.principal ?? ""), `A rule for this ${words(s.principal_kind ?? "")}` + off];
    case "bound_rule":
      return [bdi(s.principal ?? ""), "A rule for this user, which counts only while they are a member of the galaxy" + (off || (s.asleep ? ". They are not a member now, so it gives nothing." : ""))];
    case "galaxy_role":
      return [count(s.holders ?? 0, "user", "users"), h("span", null, "Their role in the galaxy is ", bdi(s.galaxy_role ?? ""))];
    case "group":
      return [bdi(s.group ?? ""), h("span", null, "This group has the role ", bdi(s.galaxy_role ?? ""), " in the galaxy")];
    case "visibility":
      return s.visibility === "public" ? ["Anyone, without signing in", h("span", null, "The space is public. Everyone with an account has the role ", bdi(s.space_role ?? ""))] : ["Everyone with an account", "The space is open to all users"];
    default:
      return [];
  }
}

function sameRule(a: AccessRuleData, b: AccessRuleData): boolean {
  return a.principal_kind === b.principal_kind && a.principal === b.principal;
}

// The buttons of one rule: another role for the same person or group, or the
// rule taken away. The Hub lets nobody change or remove a rule whose role is
// beyond their own, so such a rule has none. `id` is for the picker. With no
// roles (they could not be read) the rule can only be taken away.
function ruleActions(id: string, source: AccessSourceData, roles: RoleData[], lacks: Lacks, ask: Ask, message: HTMLElement): HTMLElement {
  const rule: AccessRuleData = { principal_kind: source.principal_kind ?? "", principal: source.principal ?? "", role: source.space_role ?? "" };
  const bound = source.source === "bound_rule";
  const label = visible(cut(rule.principal, 60));
  if (roles.some((role) => role.name === rule.role && lacks(role).length > 0)) {
    return h("span", { class: "help" }, "This role holds more than you do, so you cannot change the rule.");
  }
  const place = h("div", null);
  const open = (): void => {
    const shut = place.hasChildNodes();
    setAria(change, "aria-expanded", String(!shut));
    if (shut) {
      mount(place);
      return;
    }
    const picker = rolePicker(id, "The role of " + label, roles, rule.role, lacks);
    mount(
      place,
      picker.element,
      reviewButton("Review the role", "Review the role of " + label, picker, message, (role) =>
        ask((now) => ({
          visibility: now.visibility,
          rules: now.rules.map((r) => (sameRule(r, rule) ? { principal_kind: r.principal_kind, principal: r.principal, role } : r)),
        })),
      ),
    );
  };
  const change = on(h("button", { type: "button", "aria-label": "Change the role of " + label }, "Change the role"), { click: open });
  setAria(change, "aria-expanded", "false");
  return h(
    "div",
    null,
    h(
      "div",
      { class: "actions" },
      roles.length === 0 || bound ? null : change,
      on(h("button", { type: "button", "aria-label": "Take away the rule of " + label }, "Take away"), {
        click: () =>
          ask((now) =>
            bound
              ? { visibility: now.visibility, rules: now.rules, end_bound: [{ principal_kind: rule.principal_kind, principal: rule.principal }] }
              : { visibility: now.visibility, rules: now.rules.filter((r) => !sameRule(r, rule)) },
          ),
      }),
    ),
    place,
  );
}

// The button below a picker: it gives the role that is chosen to `give`.
function reviewButton(text: string, label: string, picker: Picker, message: HTMLElement, give: (role: string) => void): HTMLElement {
  return on(h("button", { type: "button", "aria-label": label }, text), {
    click: () => {
      const role = picker.chosen();
      if (role === null) {
        mount(message, "Choose a role.");
      } else {
        give(role);
      }
    },
  });
}

// The form that gives a user or a group a role. A person or group that has a
// rule already gets the new role in its place.
function ruleForm(roles: RoleData[], lacks: Lacks, ask: Ask, message: HTMLElement): HTMLElement {
  const who = h("input", { type: "text", id: "access-who", placeholder: "bob", "aria-label": "User or group name" });
  const group = h("input", { type: "checkbox", id: "access-group" });
  const picker = rolePicker("access-role", "Role", roles, null, lacks);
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
    ask((now) =>
      now.galaxy_bound?.some((r) => sameRule(r, rule))
        ? "This user has a rule that counts while they are a member of the galaxy. Take that rule away first."
        : { visibility: now.visibility, rules: [...now.rules.filter((r) => !sameRule(r, rule)), rule] },
    );
  };
  return h(
    "details",
    null,
    h("summary", null, "Give a user or a group a role"),
    h("p", null, "The change is agreed to on a page of the Hub, with your password and the name of the space typed."),
    h("div", { class: "field" }, h("label", null, "Name ", who)),
    h("div", { class: "field" }, h("label", null, group, " It is a group")),
    picker.element,
    h("p", null, reviewButton("Review the rule", "Review the rule", picker, message, give)),
  );
}
