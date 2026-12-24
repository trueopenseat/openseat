// Administration (stages D4a and D4b, design §4 C7, §5): the Hub's users and
// groups here, its integrations, backends and server reads in `server.ts`,
// each shown to a person with the permission it needs. The reads need a sign-in
// within the last 15 minutes: when the Hub says so
// (`auth.fresh_signin_required`) the browser goes to the Hub's page that asks
// again, and comes back to this screen. Every change is a review of the Hub's
// own (design §5, "Strong"): the dashboard prepares it, with no space, and the
// Hub's page asks for the password and the name. An account's one-time password
// is shown on that page, once.

interface UserRow {
  name: string;
  email: string | null;
  role: string;
  disabled: boolean;
  groups: string[];
  must_change_password: boolean;
}

interface GroupRow {
  name: string;
  members: string[];
}

const ROLES = ["admin", "publisher", "viewer"];

function roleWords(role: string): string {
  return role === "admin" ? "administrator" : role;
}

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
// space, and sends the browser to the Hub's page for it.
async function adminReview(change: object, at: string, message: HTMLElement): Promise<void> {
  try {
    const review = await send<{ id?: unknown; page?: unknown }>("/api/v1/reviews", {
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

// ---- users -----------------------------------------------------------------

async function usersScreen(mine: number, body: HTMLElement): Promise<void> {
  const at = route("admin", "users");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const more = h("button", { type: "button", hidden: true }, "Load more");
  const message = h("p", { "aria-live": "polite" });
  mount(body, h("h2", null, "Users"), holder, more, message, createUserForm(at, message));
  const rows: UserRow[] = [];
  let next: string | null = null;
  const draw = (): void => {
    mount(holder, rows.length === 0 ? emptyState("There are no users.", "Create one here, or with ", command("openseat admin users create"), ".") : usersTable(rows, at, message));
    more.hidden = next === null;
  };
  const page = async (): Promise<void> => {
    try {
      const after = next === null ? "" : "&after=" + encodeURIComponent(next);
      const answer = await call<Page<UserRow>>("/api/v1/users?limit=50" + after);
      if (stale(mine)) {
        return;
      }
      rows.push(...answer.items);
      next = answer.next;
      draw();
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

function usersTable(rows: UserRow[], at: string, message: HTMLElement): HTMLElement {
  return table(
    ["Name", "Email", "Role", "State", "Groups", "Actions"],
    rows.map((u) => [
      bdi(u.name),
      u.email === null ? "" : bdi(u.email),
      roleWords(u.role),
      u.disabled ? "Disabled" : u.must_change_password ? "Enabled, one-time password" : "Enabled",
      u.groups.length === 0 ? "" : h("span", null, ...u.groups.map((g, i) => (i === 0 ? bdi(g) : h("span", null, ", ", bdi(g))))),
      userActions(u, at, message),
    ]),
  );
}

// The buttons of an account: each one prepares a review. Not for the person's
// own account (DB-37: an administrator cannot disable, demote or delete
// themself, here or anywhere; the Hub refuses it with `user.self_lockout`):
// the row says so instead.
function userActions(user: UserRow, at: string, message: HTMLElement): HTMLElement {
  if (user.name === signedInName) {
    return h("span", null, "Your account. Another administrator disables, demotes or deletes it.");
  }
  const button = (label: string, change: object): HTMLElement =>
    on(h("button", { type: "button", "aria-label": label + " " + visible(cut(user.name, 60)) }, label), {
      click: () => {
        void adminReview(change, at, message);
      },
    });
  const roles = ROLES.filter((r) => r !== user.role).map((r) =>
    button("Make " + roleWords(r), { kind: "user_role", name: user.name, role: r }),
  );
  return h(
    "div",
    { class: "actions" },
    ...roles,
    user.disabled
      ? button("Enable", { kind: "user_enable", name: user.name })
      : button("Disable", { kind: "user_disable", name: user.name }),
    button("Reset password", { kind: "user_reset_password", name: user.name }),
  );
}

function createUserForm(at: string, message: HTMLElement): HTMLElement {
  const name = h("input", { type: "text", id: "new-user-name", "aria-label": "Name of the new user" });
  const email = h("input", { type: "text", id: "new-user-email", "aria-label": "Email address of the new user, if any" });
  const create = (role: string): HTMLElement =>
    on(h("button", { type: "button" }, "Create as " + roleWords(role)), {
      click: () => {
        const given = (email as HTMLInputElement).value.trim();
        const change: { kind: string; name: string; role: string; email?: string } = {
          kind: "user_create",
          name: (name as HTMLInputElement).value.trim(),
          role,
        };
        if (given !== "") {
          change.email = given;
        }
        void adminReview(change, at, message);
      },
    });
  return h(
    "details",
    null,
    h("summary", null, "Create a user"),
    h("p", null, "The Hub shows the new account's one-time password once, on the page where you agree to the change."),
    h("div", { class: "field" }, h("label", null, "Name ", name)),
    h("div", { class: "field" }, h("label", null, "Email address (optional) ", email)),
    h("p", null, ...ROLES.map((r) => create(r))),
  );
}

// ---- groups ----------------------------------------------------------------

async function groupsScreen(mine: number, body: HTMLElement): Promise<void> {
  const at = route("admin", "groups");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const more = h("button", { type: "button", hidden: true }, "Load more");
  const message = h("p", { "aria-live": "polite" });
  mount(body, h("h2", null, "Groups"), holder, more, message, createGroupForm(at, message));
  const rows: GroupRow[] = [];
  let next: string | null = null;
  const draw = (): void => {
    mount(holder, rows.length === 0 ? emptyState("There are no groups.", "Create one here, or with ", command("openseat admin groups create"), ".") : groupsTable(rows, at, message));
    more.hidden = next === null;
  };
  const page = async (): Promise<void> => {
    try {
      const after = next === null ? "" : "&after=" + encodeURIComponent(next);
      const answer = await call<Page<GroupRow>>("/api/v1/groups?limit=50" + after);
      if (stale(mine)) {
        return;
      }
      rows.push(...answer.items);
      next = answer.next;
      draw();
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

function groupsTable(rows: GroupRow[], at: string, message: HTMLElement): HTMLElement {
  return table(
    ["Name", "Members", "Actions"],
    rows.map((g) => [bdi(g.name), memberList(g, at, message), groupActions(g, at, message)]),
  );
}

// Each member with the button that takes it off.
function memberList(group: GroupRow, at: string, message: HTMLElement): HTMLElement {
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
        " ",
        on(h("button", { type: "button", "aria-label": "Remove " + visible(cut(m, 60)) + " from " + visible(cut(group.name, 60)) }, "Remove"), {
          click: () => {
            void adminReview({ kind: "group_members", name: group.name, remove: [m] }, at, message);
          },
        }),
      ),
    ),
  );
}

function groupActions(group: GroupRow, at: string, message: HTMLElement): HTMLElement {
  const add = h("input", { type: "text", "aria-label": "Users to add to " + visible(cut(group.name, 60)) });
  return h(
    "span",
    null,
    h("label", null, "Add ", add),
    " ",
    on(h("button", { type: "button" }, "Add members"), {
      click: () => {
        const names = namesOf(add);
        if (names.length === 0) {
          mount(message, "Give the names of the users to add, separated by commas.");
          return;
        }
        void adminReview({ kind: "group_members", name: group.name, add: names }, at, message);
      },
    }),
    " ",
    on(h("button", { type: "button", "aria-label": "Delete " + visible(cut(group.name, 60)) }, "Delete"), {
      click: () => {
        void adminReview({ kind: "group_delete", name: group.name }, at, message);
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

function createGroupForm(at: string, message: HTMLElement): HTMLElement {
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
          at,
          message,
        );
      },
    })),
  );
}
