// The Roles screens (Administration, design `roles.md` §9): the roles of the
// three kinds, one role with whom it reaches, and the forms that make, copy,
// change and delete one. Every change is a review of the Hub's own, as the changes of an
// account are. Whoever holds a role is shown only after a sign-in within the
// last 15 minutes: the Hub leaves it out before that, and the screen offers to
// sign in again.

const ROLES_AT = route("admin", "roles");

// What a role's form holds. The reach and the every-space role belong to a
// server role, and the last one to a galaxy role.
interface RoleFormValues {
  name: string;
  description: string;
  // Sorted, as the Hub answers those of a role.
  permissions: string[];
  reach?: string;
  every_space?: string | null;
  space_role?: string | null;
}

// `rest` is what follows `#/admin/roles` in the address: nothing for the list,
// or a role's kind and name.
async function rolesScreen(mine: number, body: HTMLElement, rest: string[]): Promise<void> {
  const kind = rest[0];
  const name = rest[1] ?? "";
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  mount(body, kind ? h("a", { href: ROLES_AT, class: "crumb" }, icon("back"), "All roles") : null, h("h2", null, kind ? bdi(name) : "Roles"), holder);
  try {
    // The role first: where there is none, its refusal is the only one. The
    // path of a role is written as a screen's address is, without the `#`.
    const role = kind ? await call<RoleData>("/api/v1/roles" + route(kind, name).slice(1)) : null;
    const [server, space, galaxy, all] = await Promise.all([rolesOf("server"), rolesOf("space"), rolesOf("galaxy"), catalogue()]);
    if (!stale(mine)) {
      mount(
        holder,
        server[0]?.holders ? null : h("p", { class: "note" }, "Sign in again to see who holds each role. ", freshSignInButton()),
        ...(role
          ? rolePage(role, { server, space, galaxy }, all)
          : [rolesTable("Server roles", server), rolesTable("Space roles", space), hasGalaxies ? rolesTable("Galaxy roles", galaxy) : null, roleForm("space", null, space, all), roleForm("server", null, space, all), hasGalaxies ? roleForm("galaxy", null, space, all) : null]),
      );
    }
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

// Who holds a role, in words: only what there is.
function heldBy(held: RoleHolders): string {
  return ([[held.users, "account"], [held.rules, "rule"], [held.groups, "group"], [held.members ?? 0, "member"], [held.tokens, "token"]] as [number, string][]).filter(([n]) => n > 0).map(([n, one]) => count(n, one, one + "s") + (one === "rule" ? " in " + count(held.spaces, "space", "spaces") : one === "member" ? " in " + count(held.galaxies ?? 0, "galaxy", "galaxies") : "")).join(", ") || "Nobody";
}

// ---- the list --------------------------------------------------------------

function rolesTable(title: string, rows: RoleData[]): HTMLElement {
  const cells = rows.map((r) => [
    link(route("admin", "roles", r.kind, r.name), bdi(r.name)),
    bdi(r.description),
    r.seeded ? "Seeded" : "Yours",
    ...(r.holders ? [heldBy(r.holders)] : []),
  ]);
  return h("div", null, h("h3", null, title), table(["Name", "Description", "Origin", ...(rows[0]?.holders ? ["Held by"] : [])], cells));
}

// ---- one role --------------------------------------------------------------

type RolesByKind = { [kind in RoleKind]: RoleData[] };

function rolePage(role: RoleData, roles: RolesByKind, all: PermissionData[]): Kid[] {
  const fact = (name: string, value: string | false | null | undefined): Kid[] => (value ? [h("dt", null, name), h("dd", null, bdi(value))] : []);
  const held = role.holders;
  const followers = role.followers ?? [];
  return [
    h("p", null, bdi(role.description)),
    h(
      "dl",
      null,
      ...fact("Kind", role.kind),
      ...fact("Reach", role.reach === "*" ? "Everything" : role.reach),
      ...fact("Every-space role", role.reach && (role.every_space ?? "None")),
      ...fact("Role in every space of the galaxy", role.kind === "galaxy" && (role.space_role ?? "None")),
      ...fact("Held by", held && heldBy(held)),
    ),
    followers[0]
      ? h("div", null, h("h3", null, "Tokens that follow it"), h("ul", null, ...followers.map((t) => h("li", null, bdi(t.label), " of ", bdi(t.user))), held && held.tokens > followers.length ? h("li", null, `and ${held.tokens - followers.length} more`) : null))
      : null,
    ...(role.locked ? [h("p", null, "Everything; cannot be changed.")] : [permissionGroups(role.permissions, all), roleForm(role.kind, role, roles.space, all), roleForm(role.kind, null, roles.space, all, role)]),
    role.seeded ? null : deleteForm(role, roles),
  ];
}

// Permissions under "Read" and "Change", in the order of the catalogue, each
// with its description. `box` makes the checkbox of a form; its second argument
// is the id of the words that belong to it. `own` begins every id of the form.
function byClass(some: PermissionData[], own = "", box?: (name: string, help: string) => HTMLElement): HTMLElement[] {
  return ["Read", "Change"].flatMap((title) => {
    const rows = some.filter((p) => p.class === title.toLowerCase()).map((p) => {
      const help = own + "help-" + p.name;
      return h("div", null, h(box ? "label" : "span", null, box?.(p.name, help), h("code", null, p.name)), h("p", { class: "help why", id: box ? help : false }, p.description, box && FIXED.get(p.name)));
    });
    return rows[0] ? [h("fieldset", null, h("legend", null, title), ...rows)] : [];
  });
}

function permissionGroups(names: string[], all: PermissionData[]): HTMLElement {
  const groups = byClass(all.filter((p) => names.includes(p.name)));
  return groups[0] ? h("div", null, ...groups) : emptyState("The role has no permissions.");
}

// ---- the forms -------------------------------------------------------------

// Why a form does not let a person choose a permission.
const FIXED = new Map([["space.open", " Every space role holds it."], ["galaxy.open", " Every galaxy role holds it."], ["server.roles.manage", " Only the role admin holds it."]]);

// A part that opens: the command that does the same, the fields, and the button
// that prepares the review, with the words of a refusal right under it.
// `change` answers the change, the screen to come back to and the space it is
// for, if it is one; or, in words, what is still missing.
function rolePart(title: string, same: HTMLElement, fields: Kid[], change: () => [object, string, string?] | string): HTMLElement {
  const message = h("p", { "aria-live": "polite" });
  const ask = (): void => {
    const asked = change();
    if (typeof asked === "string") {
      mount(message, asked);
    } else {
      void adminReview(asked[0], asked[1], message, asked[2]);
    }
  };
  const review = on(h("button", { type: "button", "aria-label": "Review the change: " + title }, "Review the change"), { click: ask });
  return h("details", null, h("summary", null, title), h("p", null, "Or with ", same), ...fields, review, message);
}

// Makes a role (`now` is null) or changes one. A new one may start as a copy of
// the role `from`. The browser comes back to the
// role's page after a change, and to the list after a new role and a new name.
// The Hub checks what is asked, and its refusal stands under the button.
function roleForm(kind: RoleKind, now: RoleData | null, spaceRoles: RoleData[], all: PermissionData[], from = now): HTMLElement {
  // The page of a role has two of these forms.
  const own = from === now ? "" : "copy-";
  const name = control("Name", own + kind + "-role-name", "text", "Letters a to z, digits and -, at most 32.", now?.name);
  const description = control("Description", own + kind + "-role-description", "text", null, from?.description);
  const boxes: HTMLInputElement[] = [];
  const box = (value: string, help: string): HTMLElement => {
    const input = h("input", { type: "checkbox", id: own + "role-" + value, value, checked: (from?.permissions ?? ["space.open", "galaxy.open"]).includes(value), disabled: FIXED.has(value), "aria-describedby": help }) as HTMLInputElement;
    boxes.push(input);
    return input;
  };
  const asChoices = (roles: RoleData[]): [string, string, string][] => roles.map((r) => [r.name, r.name, visible(r.description)]);
  // What a server role or a galaxy role has besides.
  const wide: { reach?: string; every_space?: string | null; space_role?: string | null } = {};
  const change = (): [object, string] => {
    const form: RoleFormValues = {
      name: valueOf(name.input),
      description: valueOf(description.input),
      permissions: boxes.filter((b) => b.checked).map((b) => b.value).sort(),
      ...wide,
    };
    return [
      now ? { kind: "role_update", role_kind: kind, name: now.name, revision: now.revision, update: roleUpdate(now, form) } : { kind: "role_create", role: { kind, ...form } },
      now?.name === form.name ? route("admin", "roles", kind, form.name) : ROLES_AT,
    ];
  };
  const fields = [
    now?.seeded ? h("p", null, "A seeded role keeps its name.") : name.box,
    description.box,
    // Without galaxies nobody is given what is for them; a role that has it
    // keeps it.
    ...byClass(all.filter((p) => p.kind === kind && (hasGalaxies || !p.name.startsWith("server.galaxies.") || from?.permissions.includes(p.name))), own, box),
  ];
  if (kind === "server") {
    wide.reach = from?.reach ?? "viewer";
    wide.every_space = from?.every_space ?? null;
    const reads = new Set(all.filter((p) => p.class === "read").map((p) => p.name));
    // An every-space role holds read permissions only (AC-12); the one the role
    // has stays on the list whatever it holds.
    const everywhere = spaceRoles.filter((r) => r.name === wide.every_space || !lacking(r, reads, all)[0]);
    fields.push(
      choices("Reach: the most an account may hold in a space", own + "role-reach", [["*", "Everything", ""], ...asChoices(spaceRoles)], wide.reach, (value) => (wide.reach = value)),
      choices("Every-space role", own + "role-every", [["", "None", ""], ...asChoices(everywhere)], wide.every_space ?? "", (value) => (wide.every_space = value || null)),
    );
  }
  if (kind === "galaxy") {
    wide.space_role = from?.space_role ?? null;
    fields.push(
      choices("Role in every space of the galaxy", own + "role-gives", [["", "None", "Its holders have in a space only what the space itself gives them."], ...asChoices(spaceRoles)], wide.space_role ?? "", (value) => (wide.space_role = value || null)),
    );
  }
  return rolePart(now ? "Edit" : from ? "Copy" : `Create a ${kind} role`, now ? command("openseat admin roles edit") : command("openseat admin roles create"), fields, change);
}

// Only what differs from the role; `null` clears a role that it names. The Hub
// refuses a change of nothing.
function roleUpdate(now: RoleData, form: RoleFormValues): object {
  return Object.fromEntries(Object.entries(form).filter(([key, value]) => String(value ?? "") !== String((now as unknown as { [key: string]: unknown })[key] ?? "")));
}

// Without a role for its holders the Hub refuses to delete a role that is held.
// Where the holders are not known the choice is offered all the same. A space
// role that another role names stays, whatever takes its place, so there is
// no form for it.
function deleteForm(role: RoleData, roles: RolesByKind): HTMLElement {
  if (role.kind === "space") {
    const naming: [string, RoleData[]][] = [
      ["server roles that name it", roles.server.filter((r) => r.reach === role.name || r.every_space === role.name)],
      ["galaxy roles that give it", roles.galaxy.filter((r) => r.space_role === role.name)],
    ];
    const said = naming.filter(([, some]) => some[0]).map(([which, some]) => h("p", null, `To delete this role, first change or delete the ${which}: `, bdi(some.map((r) => r.name).join(", ")), "."));
    if (said[0]) {
      return h("div", null, ...said);
    }
  }
  const held = role.holders;
  const move = rolePicker("role-move", "Move its holders to", roles[role.kind].filter((r) => r.name !== role.name), null, () => []);
  // Not offered where the Hub says that nobody holds it.
  const free = held && held.users + held.groups + held.rules + (held.members ?? 0) === 0;
  return rolePart("Delete", command("openseat admin roles delete"), [role.kind === "galaxy" ? null : h("p", null, "The tokens that follow it are revoked."), free ? null : move.element], () => [
    { kind: "role_delete", role_kind: role.kind, name: role.name, replace_with: move.chosen() },
    ROLES_AT,
  ]);
}
