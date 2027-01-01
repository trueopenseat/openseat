// What the signed-in person may do, and the roles of the Hub. A screen asks
// one of two questions, `may` (a server permission, from `GET /users/me`) and
// `can` (a permission in one space, from the space's `my_permissions`), and
// never the name of a role: a custom role has a name the dashboard does not
// know. The Hub checks every call all the same.

// The two lists are the Hub's catalogue; tests/dashboard_build_rule.rs
// compares them with it.
type SpacePermission =
  | "space.open"
  | "space.runs.read"
  | "space.logs.read"
  | "space.deployments.read"
  | "space.settings.read"
  | "space.outputs.read"
  | "space.deploy"
  | "space.deploy_binary"
  | "space.settings.edit"
  | "space.schedule.edit"
  | "space.secrets.edit"
  | "space.runs.start"
  | "space.access.read"
  | "space.access.manage"
  | "space.addresses.manage"
  | "space.notifications.manage"
  | "space.delete";
type ServerPermission =
  | "server.spaces.create"
  | "server.users.read"
  | "server.users.manage"
  | "server.groups.read"
  | "server.groups.manage"
  | "server.status.read"
  | "server.events.read"
  | "server.backends.manage"
  | "server.nodes.manage"
  | "server.rebuilds.manage"
  | "server.integrations.manage"
  | "server.content_types.manage"
  | "server.mail.test"
  | "server.domains.attach"
  | "server.tokens.manage"
  | "server.roles.manage"
  | "server.galaxies.create"
  | "server.galaxies.manage";
type GalaxyPermission =
  | "galaxy.open"
  | "galaxy.events.read"
  | "galaxy.spaces.create"
  | "galaxy.members.manage"
  | "galaxy.volumes.manage"
  | "galaxy.spaces.transfer"
  | "galaxy.settings.edit"
  | "galaxy.delete";

interface PermissionData {
  name: string;
  kind: "space" | "server" | "account" | "galaxy";
  class: "read" | "change";
  description: string;
}

interface RoleHolders {
  users: number;
  groups: number;
  rules: number;
  spaces: number;
  tokens: number;
  // Of a galaxy role, and absent where there is none.
  members?: number;
  galaxies?: number;
}

type RoleKind = "space" | "server" | "galaxy";

interface RoleData {
  kind: RoleKind;
  name: string;
  description: string;
  permissions: string[];
  locked: boolean;
  seeded: boolean;
  revision: number;
  reach?: string | null;
  every_space?: string | null;
  // What a galaxy role gives in every space of the galaxy.
  space_role?: string | null;
  // Both only after a fresh sign-in, for a person who may read them.
  holders?: RoleHolders;
  followers?: { id: string; user: string; label: string }[];
}

// The server permissions of the signed-in person, set once in `start()`. Many
// functions have a parameter of this name (the count of a screen), which hides
// it there: they ask `may`.
let mine: ReadonlySet<string> = new Set();

// Whether the Hub has galaxies (`galaxies.enabled`, GX-78), set there too. A
// Hub of an older release does not say, and has them.
let hasGalaxies = true;

function may(perm: ServerPermission): boolean {
  return mine.has(perm);
}

// A space without the field gives nothing: no button is drawn.
function can(space: { my_permissions?: string[] }, perm: SpacePermission): boolean {
  return space.my_permissions?.includes(perm) ?? false;
}

// The Hub answers all of them at once: neither list has a second page.
async function rolesOf(kind: RoleKind): Promise<RoleData[]> {
  return (await call<Page<RoleData>>("/api/v1/roles?kind=" + kind)).items;
}

// Asked once for each load of the page: the catalogue is a part of the release.
let known: PermissionData[] | null = null;
async function catalogue(): Promise<PermissionData[]> {
  known ??= (await call<Page<PermissionData>>("/api/v1/permissions")).items;
  return known;
}

// The permissions of the role that `held` lacks, in the order of `all`. "*"
// stands for every permission of the role's kind; a name that `all` does not
// have is ignored.
function lacking(role: RoleData, held: ReadonlySet<string>, all: PermissionData[]): string[] {
  const whole = role.permissions.includes("*");
  return all
    .filter((p) => (whole ? p.kind === role.kind : role.permissions.includes(p.name)) && !held.has(p.name))
    .map((p) => p.name);
}

interface Picker {
  element: HTMLElement;
  // The name of the role that is chosen, or null: none is, or the one that is
  // marked is beyond the person.
  chosen(): string | null;
}

// A group of radio buttons, one for each role, with its name and description.
// A role that lacks something is disabled and says what, in text that belongs
// to its button. `now` is marked from the start. The Hub decides in the end:
// this is a help and no check. `id` is one name on the page; the button of a
// role has the id `<id>-<role>`, and its reason `<id>-<role>.why`: a role's name
// has no dot, so no role `x-why` can have the id of the reason of `x`.
function rolePicker(id: string, legend: string, roles: RoleData[], now: string | null, lacks: (role: RoleData) => string[]): Picker {
  const radios: HTMLInputElement[] = [];
  const rows = roles.map((role) => {
    const missing = lacks(role);
    const own = id + "-" + role.name;
    const why = own + ".why";
    const no = missing.length > 0;
    const radio = h("input", { type: "radio", name: id, id: own, checked: role.name === now, disabled: no, "aria-describedby": no && why });
    radios.push(radio as HTMLInputElement);
    const more = missing.length > 3 ? ` and ${missing.length - 3} more` : "";
    return h(
      "div",
      null,
      h(
        "label",
        { class: "choice" },
        radio,
        h("span", null, h("span", { class: "nm" }, bdi(role.name)), h("span", { class: "help" }, bdi(role.description))),
      ),
      no ? h("p", { class: "help why", id: why }, "This role can do more than you can: " + missing.slice(0, 3).join(", ") + more + ".") : null,
    );
  });
  return {
    element: h("fieldset", null, h("legend", null, legend), ...rows),
    chosen: () => roles.find((_, i) => radios[i]?.checked && !radios[i].disabled)?.name ?? null,
  };
}
