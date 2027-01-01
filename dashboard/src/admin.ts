// Administration (stages D4a and D4b, design §4 C7, §5): the Hub's users and
// groups here, its integrations, backends and server reads in `server.ts`,
// each shown to a person with the permission it needs. The reads need a sign-in
// within the last 15 minutes: when the Hub says so
// (`auth.fresh_signin_required`) the browser goes to the Hub's page that asks
// again, and comes back to this screen. Every change is a review of the Hub's
// own (design §5, "Strong"): the dashboard prepares it, with no space, and the
// Hub's page asks for the password and the name. A button is drawn for a person
// with the permission its change needs, and a server role is chosen from the
// roles of the Hub, custom ones included. An account's one-time password
// is shown on that page, once.

interface UserRow {
  name: string;
  email: string | null;
  // The role of the account itself.
  role: string;
  // Every server role the account holds: `via` is `direct`, or `group:<name>`.
  roles?: { name: string; via: string }[];
  disabled: boolean;
  groups: string[];
  must_change_password: boolean;
}

interface GroupRow {
  name: string;
  members: string[];
  // The server role the group gives its members, if it has one.
  role?: string | null;
}

// The first choice for a group. No role of the Hub can have this name.
const NO_ROLE: RoleData = {
  kind: "server",
  name: "No server role",
  description: "The group gives its members no server role.",
  permissions: [],
  locked: false,
  seeded: false,
  revision: 0,
};

let signedInName = "";

// A button that sends the browser through the Hub's page that asks the person
// to sign in again, and back to this screen.
function freshSignInButton(): HTMLElement {
  return on(h("button", { type: "button" }, "Sign in again"), {
    click: () => {
      void goThroughTheHub("/auth/dashboard/fresh").then((going) => {
        if (!going) {
          problem("The Hub did not give the dashboard a sign-in. Try again.", true);
        }
      });
    },
  });
}

// Prepares a review of one change to an account or a group, which names no
// space, or to the owner of `space`, and sends the browser to the Hub's page for it.
async function adminReview(change: object, at: string, message: HTMLElement, space?: string): Promise<void> {
  try {
    const review = await send<{ id?: unknown; page?: unknown }>("/api/v1/reviews", {
      ...(space === undefined ? {} : { space }),
      changes: [change],
      return_to: "/",
    });
    if (typeof review.id !== "string" || typeof review.page !== "string" || !goToReview(review.id, review.page, at)) {
      mount(message, "The Hub's answer was not a review the dashboard can send you to.");
    }
  } catch (e) {
    mount(message, failed(e));
  }
}

// The server roles of the Hub, those beyond the person disabled. Their reach
// and their every-space role are not compared here: the Hub refuses them when
// the review is prepared.
async function serverRoles(id: string, now: string, ...first: RoleData[]): Promise<Picker> {
  const [roles, all] = await Promise.all([rolesOf("server"), catalogue()]);
  return rolePicker(id, "Server role", [...first, ...roles], now, (role) => lacking(role, mine, all));
}

// A button that opens the picker for one account or group in the panel of `place`. `now` is
// the role it has, and `change` makes the change of the review.
function roleButton(label: string, name: string, now: string, pick: () => Promise<Picker>, change: (role: string) => object, place: Place): HTMLElement {
  const title = label + " of " + visible(cut(name, 60));
  const open = async (): Promise<void> => {
    try {
      const picker = await pick();
      // With a dot, which no role's name has: the button of a role `note` is
      // `role-note`.
      const said = note("role.note");
      const review = on(h("button", { type: "button", class: "p" }, "Review the role"), {
        click: () => {
          const role = picker.chosen();
          if (role === null || role === now) {
            mount(said, "Choose a different role.");
            return;
          }
          void adminReview(change(role), place.at, said);
        },
      });
      const close = on(h("button", { type: "button" }, "Close"), { click: () => closePanel(place.panel, button) });
      openPanel(place.panel, h("section", { class: "card panel", "aria-label": title }, h("h3", null, label, " of ", bdi(name)), picker.element, h("p", { class: "actions" }, review, close), said));
    } catch (e) {
      mount(place.message, failed(e));
    }
  };
  const button = on(h("button", { type: "button", "aria-label": title }, label), {
    click: () => {
      void open();
    },
  });
  return button;
}

// The parts of the administration in the order of the sidebar: its address, its
// icon, its name and the permission that shows it.
const ADMIN_PARTS: [string, IconName, string, ServerPermission][] = [
  ["users", "user", "Users", "server.users.read"],
  ["groups", "group", "Groups", "server.groups.read"],
  ["roles", "key", "Roles", "server.roles.manage"],
  ["integrations", "plug", "Integrations", "server.integrations.manage"],
  ["backends", "server", "Backends", "server.status.read"],
  ["nodes", "layers", "Nodes", "server.status.read"],
  ["images", "gear", "Images", "server.status.read"],
  ["types", "file", "Content types", "server.status.read"],
  ["events", "list", "Event log", "server.events.read"],
  ["status", "pulse", "Server status", "server.status.read"],
];

// The part an address names, if there is one and the person may read it. An
// address without a part names the first one they may.
function adminPart(name: string | undefined): (typeof ADMIN_PARTS)[number] | undefined {
  return ADMIN_PARTS.find(([key, , , perm]) => may(perm) && (!name || key === name));
}

// `rest` is the address after `#/admin`: the part, and what the part shows.
async function adminScreen(mine: number, rest: string[]): Promise<void> {
  const view = root();
  const part = adminPart(rest[0])?.[0];
  if (part === undefined) {
    notFound();
    return;
  }
  const body = h("div", null);
  mount(view, h("h1", null, "Administration"), body);
  switch (part) {
    case "groups":
      await groupsScreen(mine, body);
      break;
    case "roles":
      await rolesScreen(mine, body, rest.slice(1));
      break;
    case "integrations":
      await integrationsScreen(mine, body);
      break;
    case "backends":
      await backendsScreen(mine, body);
      break;
    case "nodes":
      await nodesScreen(mine, body);
      break;
    case "images":
      await imagesScreen(mine, body);
      break;
    case "types":
      await typesScreen(mine, body);
      break;
    case "events":
      await eventsScreen(mine, body);
      break;
    case "status":
      await statusScreen(mine, body);
      break;
    default:
      await usersScreen(mine, body);
  }
}

// Where a list's buttons work: the address of its screen, the panel above the
// table, and the message below it.
interface Place {
  at: string;
  panel: HTMLElement;
  message: HTMLElement;
}

// A list the Hub gives in pages (`part` is its address here and in the API),
// with the form that adds to it for a person who may.
async function pagedScreen<T>(
  mine: number,
  body: HTMLElement,
  title: string,
  part: string,
  form: ((place: Place) => HTMLElement) | null,
  drawn: (rows: T[], place: Place) => HTMLElement,
  at: string = route("admin", part),
): Promise<void> {
  const place: Place = { at, panel: h("div", null), message: h("p", { "aria-live": "polite" }) };
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const more = h("button", { type: "button", hidden: true }, "Load more");
  mount(body, h("h2", null, title), place.panel, holder, more, place.message, form && form(place));
  const rows: T[] = [];
  let next: string | null = null;
  const page = async (): Promise<void> => {
    try {
      const after = next === null ? "" : "&after=" + encodeURIComponent(next);
      const answer = await call<Page<T>>("/api/v1/" + part + "?limit=50" + after);
      if (stale(mine)) {
        return;
      }
      rows.push(...answer.items);
      next = answer.next;
      mount(holder, drawn(rows, place));
      more.hidden = next === null;
    } catch (e) {
      if (!stale(mine)) {
        stopped(holder, e);
      }
    }
  };
  on(more, {
    click: () => {
      void page();
    },
  });
  await page();
}

// ---- users -----------------------------------------------------------------

async function usersScreen(mine: number, body: HTMLElement): Promise<void> {
  await pagedScreen<UserRow>(mine, body, "Users", "users", may("server.users.manage") ? createUserForm : null, (rows, place) =>
    rows.length === 0 ? emptyState("There are no users.", "Create one here, or with ", command("openseat admin users create"), ".") : usersTable(rows, place),
  );
}

function usersTable(rows: UserRow[], place: Place): HTMLElement {
  const manage = may("server.users.manage");
  return table(
    ["Name", "Email", "Role", "State", "Groups", ...(manage ? ["Actions"] : [])],
    rows.map((u, i) => [
      bdi(u.name),
      u.email === null ? "" : bdi(u.email),
      heldRoles(u),
      h("div", null, manage && u.name !== signedInName ? userState(u, String(i), place) : u.disabled ? "Disabled" : "Enabled", u.must_change_password && !u.disabled ? h("span", { class: "help" }, "Still has its one-time password") : null),
      u.groups.length === 0 ? "" : h("span", null, ...u.groups.map((g, i) => (i === 0 ? bdi(g) : h("span", null, ", ", bdi(g))))),
      ...(manage ? [userActions(u, place)] : []),
    ]),
  );
}

// The account's own role, and under it each role it has from a group.
function heldRoles(user: UserRow): HTMLElement {
  const through = (user.roles ?? []).filter((r) => r.via.startsWith("group:"));
  return h("div", null, bdi(user.role), ...through.map((r) => h("div", { class: "help" }, bdi(r.name), " through ", bdi(r.via.slice(6)))));
}

// Whether an account may be used. `row` tells the controls of the table apart.
function userState(user: UserRow, row: string, place: Place): HTMLElement {
  return stateControl(
    "State of " + visible(cut(user.name, 60)),
    "user-state-" + row,
    [
      ["enabled", "Enabled", ""],
      ["disabled", "Disabled", ""],
    ],
    user.disabled ? "disabled" : "enabled",
    (state) => adminReview({ kind: state === "disabled" ? "user_disable" : "user_enable", name: user.name }, place.at, place.message),
    true,
  );
}

// The buttons of an account: each one prepares a review. Not for the person's
// own account (DB-37: an administrator cannot disable, demote or delete
// themself, here or anywhere; the Hub refuses it with `user.self_lockout`):
// the row says so instead.
function userActions(user: UserRow, place: Place): HTMLElement {
  if (user.name === signedInName) {
    return h("span", null, "Your account. Another administrator disables, demotes or deletes it.");
  }
  return h(
    "div",
    { class: "actions" },
    roleButton("Change the role", user.name, user.role, () => serverRoles("role", user.role), (role) => ({ kind: "user_role", name: user.name, role }), place),
    on(h("button", { type: "button", "aria-label": "Reset password " + visible(cut(user.name, 60)) }, "Reset password"), {
      click: () => void adminReview({ kind: "user_reset_password", name: user.name }, place.at, place.message),
    }),
  );
}

function createUserForm(place: Place): HTMLElement {
  const name = h("input", { type: "text", id: "new-user-name", "aria-label": "Name of the new user" });
  const email = h("input", { type: "text", id: "new-user-email", "aria-label": "Email address of the new user, if any" });
  const roles = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  let picker: Picker | null = null;
  serverRoles("new-user-role", "viewer").then(
    (made) => {
      picker = made;
      mount(roles, made.element);
    },
    (e: unknown) => mount(roles, failed(e)),
  );
  const create = on(h("button", { type: "button" }, "Review the new user"), {
    click: () => {
      const role = picker?.chosen();
      if (!role) {
        mount(place.message, "Choose a role for the new user.");
        return;
      }
      const given = (email as HTMLInputElement).value.trim();
      const change: { kind: string; name: string; role: string; email?: string } = {
        kind: "user_create",
        name: (name as HTMLInputElement).value.trim(),
        role,
      };
      if (given !== "") {
        change.email = given;
      }
      void adminReview(change, place.at, place.message);
    },
  });
  return h(
    "details",
    null,
    h("summary", null, "Create a user"),
    h("p", null, "The Hub shows the new account's one-time password once, on the page where you agree to the change."),
    h("div", { class: "field" }, h("label", null, "Name ", name)),
    h("div", { class: "field" }, h("label", null, "Email address (optional) ", email)),
    roles,
    h("p", { class: "actions" }, create),
  );
}

// ---- groups ----------------------------------------------------------------

async function groupsScreen(mine: number, body: HTMLElement): Promise<void> {
  const manage = may("server.groups.manage");
  await pagedScreen<GroupRow>(mine, body, "Groups", "groups", manage ? createGroupForm : null, (rows, place) =>
    rows.length === 0
      ? emptyState("There are no groups.", ...(manage ? ["Create one here, or with ", command("openseat admin groups create"), "."] : []))
      : groupsTable(rows, place),
  );
}

function groupsTable(rows: GroupRow[], place: Place): HTMLElement {
  const manage = may("server.groups.manage");
  return table(
    ["Name", "Server role", "Members", ...(manage ? ["Actions"] : [])],
    rows.map((g) => [
      bdi(g.name),
      g.role ? bdi(g.role) : "None",
      memberList(g, manage, place),
      ...(manage ? [groupActions(g, place)] : []),
    ]),
  );
}

// Each member, with the button that takes it off for a person who may.
function memberList(group: GroupRow, manage: boolean, place: Place): HTMLElement {
  if (group.members.length === 0) {
    return h("span", null, "No members");
  }
  return h(
    "ul",
    null,
    ...group.members.map((m) =>
      h(
        "li",
        null,
        bdi(m),
        manage ? " " : null,
        manage
          ? on(h("button", { type: "button", "aria-label": "Remove " + visible(cut(m, 60)) + " from " + visible(cut(group.name, 60)) }, "Remove"), {
              click: () => {
                void adminReview({ kind: "group_members", name: group.name, remove: [m] }, place.at, place.message);
              },
            })
          : null,
      ),
    ),
  );
}

function groupActions(group: GroupRow, place: Place): HTMLElement {
  const change = (role: string): object => ({ kind: "group_role", name: group.name, role: role === NO_ROLE.name ? null : role });
  const add = h("input", { type: "text", "aria-label": "Users to add to " + visible(cut(group.name, 60)) });
  return h(
    "span",
    null,
    roleButton("Change the server role", group.name, group.role ?? NO_ROLE.name, () => serverRoles("role", group.role ?? NO_ROLE.name, NO_ROLE), change, place),
    " ",
    h("label", null, "Add ", add),
    " ",
    on(h("button", { type: "button" }, "Add members"), {
      click: () => {
        const names = namesOf(add);
        if (names.length === 0) {
          mount(place.message, "Give the names of the users to add, separated by commas.");
          return;
        }
        void adminReview({ kind: "group_members", name: group.name, add: names }, place.at, place.message);
      },
    }),
    " ",
    on(h("button", { type: "button", "aria-label": "Delete " + visible(cut(group.name, 60)) }, "Delete"), {
      click: () => {
        void adminReview({ kind: "group_delete", name: group.name }, place.at, place.message);
      },
    }),
  );
}

function namesOf(input: HTMLElement): string[] {
  return (input as HTMLInputElement).value
    .split(",")
    .map((part) => part.trim())
    .filter((part) => part !== "");
}

function createGroupForm(place: Place): HTMLElement {
  const name = h("input", { type: "text", id: "new-group-name", "aria-label": "Name of the new group" });
  const members = h("input", { type: "text", id: "new-group-members", "aria-label": "Members of the new group" });
  return h(
    "details",
    null,
    h("summary", null, "Create a group"),
    h("p", null, "Members are existing users, separated by commas. You agree to the change on a page of the Hub."),
    h("div", { class: "field" }, h("label", null, "Name ", name)),
    h("div", { class: "field" }, h("label", null, "Members ", members)),
    h("p", null, on(h("button", { type: "button" }, "Review the change"), {
      click: () => {
        void adminReview(
          { kind: "group_create", name: (name as HTMLInputElement).value.trim(), members: namesOf(members) },
          place.at,
          place.message,
        );
      },
    })),
  );
}
