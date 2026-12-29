// The Galaxies screens (design `galaxies.md` §10): the galaxies a person may
// open with the spaces that are offered to them, and one galaxy with its
// spaces, its members, its volumes and its events. A button is drawn for a permission in
// `my_galaxy_permissions`, and every change is a review of the Hub's own. What
// has no review is named as a command, to a person who may do it.

interface GalaxyData {
  name: string;
  title: string;
  description: string;
  bounds: { max_spaces: number; max_volumes: number; volume_quota: number };
  counts: { spaces: number; volumes: number; quota_used: number };
  my_galaxy_permissions?: string[];
}

interface GalaxyMemberData {
  kind: string;
  name: string;
  role: string;
}

interface VolumeData {
  name: string;
  kind: string;
  backend: string | null;
  // Sizes are in bytes.
  quota: number;
  method: string;
  used: number | null;
  measured_at: string | null;
  state: string;
  shared_writers: boolean;
  unshared_files: number | null;
  mounts: { space: string; path: string; read_only: boolean }[];
  delete_after?: string;
}

interface OfferData {
  space: string;
  galaxy: string;
  to_user: string;
  by_user: string;
  expires_at: string;
  secret_count?: number;
  attachment_count?: number;
  rule_count?: number;
  has_source?: boolean;
}

const GALAXIES_AT = route("galaxies");
const GALAXY_IS = "A galaxy is a group of spaces that belongs to a team instead of one person. Members share its spaces, and the spaces stay when somebody leaves.";
const GIB = 2 ** 30;

function within(galaxy: GalaxyData, perm: GalaxyPermission): boolean {
  return galaxy.my_galaxy_permissions?.includes(perm) ?? false;
}

// ---- the list --------------------------------------------------------------

async function galaxiesScreen(mine: number): Promise<void> {
  const offers = h("div", { class: "gx", "aria-busy": "true" });
  const old = h("div", { "aria-busy": "true" });
  const body = h("div", { class: "gx" });
  mount(root(), h("h1", null, "Galaxies"), h("p", { class: "sub" }, GALAXY_IS), old, offers, body);
  await Promise.all([
    offersPart(mine, offers),
    oldSignIn(mine, old).finally(() => old.removeAttribute("aria-busy")),
    pagedScreen<GalaxyData>(mine, body, "Galaxies you may open", "galaxies", null, (rows) =>
      rows.length === 0
        ? emptyState(
            "You are in no galaxy.",
            ...(may("server.galaxies.create")
              ? ["Create one with ", command("openseat galaxy create"), "."]
              : ["Ask an owner of a galaxy to add you, or an administrator of the Hub to create one."]),
          )
        : h("ul", { class: "card" }, ...rows.map(galaxyRow)),
    ),
  ]);
}

function galaxyRow(galaxy: GalaxyData): HTMLElement {
  return h(
    "li",
    { class: "row" },
    tile(galaxy.title, galaxy.name),
    h(
      "div",
      null,
      h("a", { href: route("galaxies", galaxy.name), class: "nm-link" }, h("span", { class: "nm" }, bdi(galaxy.title || galaxy.name))),
      h("span", { class: "mt" }, bdi(galaxy.name), " · " + count(galaxy.counts.spaces, "space", "spaces")),
    ),
    h("div", { class: "h about" }, bdi(galaxy.description)),
  );
}

// The Hub lists the galaxies that only the power of an administrator opens for
// 15 minutes after a sign-in, and leaves them out later without a word. The
// holders of the roles come and go with the same sign-in.
async function oldSignIn(mine: number, place: HTMLElement): Promise<void> {
  if (!may("server.galaxies.manage")) {
    return;
  }
  const roles = await rolesOf("server").catch((): RoleData[] => []);
  if (!stale(mine) && !roles[0]?.holders) {
    mount(place, h("p", { class: "note" }, "Galaxies you are not a member of are listed only for 15 minutes after you sign in. ", freshSignInButton()));
  }
}

async function offersPart(mine: number, place: HTMLElement): Promise<void> {
  try {
    const offers = await call<OfferData[]>("/api/v1/offers");
    if (stale(mine) || offers.length === 0) {
      return;
    }
    const message = h("p", { "aria-live": "polite" });
    mount(
      place,
      h("h2", null, "Spaces offered to you"),
      h("p", null, "If you accept one, you own it, and the members of its galaxy lose what the galaxy gave them there."),
      h("ul", { class: "card" }, ...offers.map((offer) => offerRow(offer, message))),
      message,
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(place, e);
    }
  } finally {
    place.removeAttribute("aria-busy");
  }
}

function offerRow(offer: OfferData, message: HTMLElement): HTMLElement {
  const along = [
    count(offer.secret_count ?? 0, "secret", "secrets"),
    count(offer.attachment_count ?? 0, "integration", "integrations"),
    count(offer.rule_count ?? 0, "access rule", "access rules"),
    ...(offer.has_source ? ["a Git source"] : []),
  ];
  return h(
    "li",
    { class: "li offer" },
    h(
      "div",
      { class: "x" },
      h("span", { class: "nm" }, bdi(offer.space)),
      h("span", { class: "mt" }, "From the galaxy ", bdi(offer.galaxy), ", offered by ", bdi(offer.by_user), " until " + whenShort(offer.expires_at)),
      h("span", { class: "mt" }, "Comes with " + along.join(", ")),
      may("server.spaces.create")
        ? h("span", { class: "mt" }, "Or decline it with ", command("openseat spaces decline"))
        : h("span", { class: "mt" }, "Your role on this Hub does not let you own a space, so you cannot accept it."),
    ),
    may("server.spaces.create")
      ? on(h("button", { type: "button", "aria-label": "Review accepting it: " + visible(cut(offer.space, 60)) }, "Review accepting it"), {
          click: () => void adminReview({ kind: "space_move", to: "me" }, GALAXIES_AT, message, offer.space),
        })
      : null,
  );
}

// ---- one galaxy ------------------------------------------------------------

// The parts of a galaxy, with the permission the Hub asks for each.
const GALAXY_PARTS: [string, string, GalaxyPermission][] = [
  ["spaces", "Spaces", "galaxy.open"],
  ["members", "Members", "galaxy.open"],
  ["volumes", "Volumes", "galaxy.open"],
  ["events", "Events", "galaxy.events.read"],
];

async function galaxyScreen(mine: number, name: string, tab: string | undefined): Promise<void> {
  const view = root();
  const back = h("a", { href: GALAXIES_AT, class: "crumb" }, icon("back"), "All galaxies");
  const path = "galaxies/" + encodeURIComponent(name);
  mount(view, h("p", { "aria-busy": "true" }, "Loading."));
  let galaxy: GalaxyData;
  try {
    galaxy = await call<GalaxyData>("/api/v1/" + path);
  } catch (e) {
    if (!stale(mine)) {
      stopped(view, e, back, h("h1", null, "Galaxy"));
    }
    return;
  }
  if (stale(mine)) {
    return;
  }
  const parts = GALAXY_PARTS.filter(([, , perm]) => within(galaxy, perm));
  // An address of no part, or of one the person may not read, is the first.
  const [key, label] = parts.find(([part]) => part === tab) ?? ["spaces", "Spaces"];
  setTitle(label, name);
  const body = h("div", { id: "tab", class: "gx" });
  mount(
    view,
    back,
    h(
      "div",
      { class: "top" },
      h(
        "div",
        { class: "head" },
        tile(galaxy.title, name),
        h("div", null, h("h1", null, bdi(galaxy.title || name)), h("p", { class: "sub" }, galaxy.title ? h("span", { class: "m" }, bdi(name)) : null, galaxy.title && galaxy.description ? " · " : null, h("bdi", null, visible(galaxy.description)))),
      ),
    ),
    h(
      "nav",
      { "aria-label": "Parts of the galaxy" },
      h("div", { class: "tabs" }, ...parts.map(([part, text]) => h("a", { href: part === "spaces" ? route("galaxies", name) : route("galaxies", name, part), "aria-current": part === key && "page" }, text))),
    ),
    body,
  );
  if (key === "members") {
    await galaxyMembers(mine, body, galaxy, path);
  } else if (key === "volumes") {
    await galaxyVolumes(mine, body, galaxy, path);
  } else if (key === "events") {
    await eventsScreen(mine, body, path + "/events", "Events", "What the Hub recorded of this galaxy, its members and its spaces.");
  } else {
    await galaxySpaces(mine, body, galaxy, path);
  }
}

// ---- its spaces ------------------------------------------------------------

async function galaxySpaces(mine: number, body: HTMLElement, galaxy: GalaxyData, path: string): Promise<void> {
  const at = route("galaxies", galaxy.name);
  const creates = within(galaxy, "galaxy.spaces.create");
  const gives = within(galaxy, "galaxy.spaces.transfer");
  const { spaces } = galaxy.counts;
  const made = h("div", { "aria-busy": gives && "true" });
  if (gives) {
    void offersMade(mine, made, path);
  }
  const forms = h(
    "div",
    null,
    creates ? h("p", null, command("openseat deploy --galaxy"), " makes a new space in it.") : null,
    made,
    creates ? moveForm(galaxy.name, at) : null,
    may("server.galaxies.manage") ? limitsForm(galaxy, at) : null,
  );
  await pagedScreen<SpaceRow>(
    mine,
    body,
    "Spaces",
    path + "/spaces",
    () => forms,
    (rows, place) =>
      h("div", null, h("p", null, `The galaxy has ${spaces} of at most ${count(galaxy.bounds.max_spaces, "space", "spaces")}. You see those you may open.`), rows.length === 0
        ? emptyState(
            spaces === 0 ? "The galaxy has no spaces." : "You may open none of the galaxy's spaces.",
            spaces > 0 ? "Ask an owner of the galaxy for access." : creates ? "Make one with the command below, or move one of yours in." : "A member who may create spaces makes the first one.",
          )
        : // The Hub lets only a person who holds everything in the space offer it.
          spacesList(rows, gives ? (space) => (can(space, "space.delete") ? offerButton(space.name, place) : null) : undefined)),
    at,
  );
}

// The offers of the galaxy's spaces that nobody has answered yet.
async function offersMade(mine: number, place: HTMLElement, path: string): Promise<void> {
  try {
    const offers = await call<OfferData[]>("/api/v1/" + path + "/offers");
    if (!stale(mine) && offers.length > 0) {
      mount(
        place,
        h("h3", null, "Spaces offered to a person"),
        h(
          "ul",
          { class: "card" },
          ...offers.map((offer) =>
            h("li", { class: "li offer" }, h("div", { class: "x" }, h("span", { class: "nm" }, bdi(offer.space)), h("span", { class: "mt" }, "Offered to ", bdi(offer.to_user), " by ", bdi(offer.by_user), " until " + whenShort(offer.expires_at)))),
          ),
        ),
        h("p", null, command("openseat spaces withdraw"), " takes back an offer."),
      );
    }
  } catch (e) {
    if (!stale(mine)) {
      stopped(place, e);
    }
  } finally {
    place.removeAttribute("aria-busy");
  }
}

// The button that opens the panel in which a space is offered to a person.
function offerButton(space: string, place: Place): HTMLElement {
  const title = "Offer " + visible(cut(space, 60)) + " to a person";
  const button = on(h("button", { type: "button", class: "btn s", "aria-label": title }, "Offer"), {
    click: () => {
      const to = control("User name", "offer-to", "text", "They have seven days to accept. Until then nothing changes. If they accept, they own the space, and the galaxy's members lose what the galaxy gave them there.");
      const said = note("offer-note");
      const review = on(h("button", { type: "button", class: "p" }, "Review the offer"), {
        click: () => {
          const account = valueOf(to.input);
          if (account === "") {
            mount(said, "Give the name of the user.");
            return;
          }
          void adminReview({ kind: "space_move", to: { account } }, place.at, said, space);
        },
      });
      const close = on(h("button", { type: "button" }, "Close"), { click: () => closePanel(place.panel, button) });
      openPanel(place.panel, h("section", { class: "card panel", "aria-label": title }, h("h3", null, title), to.box, h("p", { class: "actions" }, review, close), said));
    },
  });
  return button;
}

function moveForm(galaxy: string, at: string): HTMLElement {
  const space = control("Name of the space", "move-space", "text", "A space that you own.");
  return rolePart(
    "Move a space of yours into this galaxy",
    command("openseat spaces move"),
    [h("p", null, "The galaxy owns it from then on: its owners and admins may change it, give it away and delete it. You can still deploy to it while you are a member."), space.box],
    () => {
      const name = valueOf(space.input);
      return name === "" ? "Give the name of the space." : [{ kind: "space_move", to: { galaxy } }, at, name];
    },
  );
}

// The limits are the server's to set, not the galaxy's. Only what was changed
// is sent: the Hub keeps the rest.
function limitsForm(galaxy: GalaxyData, at: string): HTMLElement {
  const { max_spaces, max_volumes, volume_quota } = galaxy.bounds;
  const fields: [string, number, Ctl][] = [
    ["max_spaces", 1, control("Spaces", "limit-spaces", "text", null, String(max_spaces))],
    ["max_volumes", 1, control("Volumes", "limit-volumes", "text", "Volumes are storage that spaces of the galaxy share.", String(max_volumes))],
    ["volume_quota", GIB, control("Total storage for all volumes, in GiB", "limit-quota", "text", null, String(volume_quota / GIB))],
  ];
  return rolePart(
    "Change the limits",
    command("openseat admin galaxies bounds"),
    [h("p", null, "The most the galaxy may have. If you set a limit below what the galaxy already has, nothing is removed; it just cannot get more."), ...fields.map(([, , field]) => field.box)],
    () => {
      const changed = fields.filter(([, , { input }]) => input.value.trim() !== input.defaultValue);
      const bounds = Object.fromEntries(changed.map(([key, unit, { input }]) => [key, input.value.trim() === "" ? NaN : Math.round(Number(input.value) * unit)]));
      return changed.length === 0
        ? "Change one of the limits."
        : Object.values(bounds).some((n) => !Number.isSafeInteger(n) || n < 0)
          ? "A limit is a number, 0 or more."
          : [{ kind: "galaxy_bounds", galaxy: galaxy.name, bounds }, at];
    },
  );
}

// ---- its members -----------------------------------------------------------

async function galaxyMembers(mine: number, body: HTMLElement, galaxy: GalaxyData, path: string): Promise<void> {
  const place: Place = { at: route("galaxies", galaxy.name, "members"), panel: h("div", null), message: h("p", { "aria-live": "polite" }) };
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  mount(
    body,
    h("h2", null, "Members"),
    h("p", null, "The role of a member counts in every space of the galaxy, also in one that is made later. The role of a group is held by everyone in the group."),
    place.panel,
    holder,
    place.message,
  );
  try {
    const [members, roles, all] = await Promise.all([call<GalaxyMemberData[]>("/api/v1/" + path + "/members"), rolesOf("galaxy"), catalogue()]);
    if (stale(mine)) {
      return;
    }
    // A help and no check, as in the pickers of the other roles: what the
    // space role of a galaxy role holds is not compared here.
    const held = new Set(galaxy.my_galaxy_permissions);
    const lacks = (role: RoleData): string[] => lacking(role, held, all);
    // From most to least: the roles that come with the Hub by how much they
    // give, then the Hub's own by name.
    const gives = (role: RoleData): number => (role.locked ? Infinity : role.seeded ? role.permissions.length : 0);
    const worded = [...roles].sort((a, b) => gives(b) - gives(a) || (a.name < b.name ? -1 : 1)).map((role) => ({ ...role, description: `${role.description} ${role.space_role ? "In every space: the role " + role.space_role + "." : "No role in its spaces."}` }));
    const manages = within(galaxy, "galaxy.members.manage");
    const change = (member: GalaxyMemberData, role: string | null): object => ({ kind: "galaxy_member", galaxy: galaxy.name, principal_kind: member.kind, principal: member.name, role });
    const actions = (member: GalaxyMemberData): HTMLElement =>
      roles.some((role) => role.name === member.role && lacks(role).length > 0)
        ? h("span", { class: "help" }, "This role can do more than you can.")
        : h(
            "div",
            { class: "actions" },
            roleButton("Change the role", member.name, member.role, () => Promise.resolve(rolePicker("role", "Galaxy role", worded, member.role, lacks)), (role) => change(member, role), place),
            on(h("button", { type: "button", "aria-label": "Remove " + visible(cut(member.name, 60)) }, "Remove"), {
              click: () => void adminReview(change(member, null), place.at, place.message),
            }),
          );
    mount(
      holder,
      members.length === 0
        ? emptyState("The galaxy has no members.", manages ? "Add one below." : "An administrator of the Hub names an owner.")
        : table(["Name", "Kind", "Role", ...(manages ? ["Actions"] : [])], members.map((m) => [h("span", { class: "nm" }, bdi(m.name)), words(m.kind), bdi(m.role), ...(manages ? [actions(m)] : [])]), true),
      ...(manages
        ? [memberForm(worded, lacks, change, place.at)]
        : [h("h3", null, "What each role gives"), h("dl", null, ...worded.flatMap((role) => fact(visible(role.name), bdi(role.description))))]),
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

function memberForm(roles: RoleData[], lacks: Lacks, change: (member: GalaxyMemberData, role: string) => object, at: string): HTMLElement {
  const name = control("User or group name", "new-member-name", "text", null);
  const group = h("input", { type: "checkbox", id: "new-member-group" }) as HTMLInputElement;
  const picker = rolePicker("new-member", "Role", roles, null, lacks);
  return rolePart("Add a member", command("openseat galaxy members add"), [name.box, h("div", { class: "field" }, h("label", null, group, "It is a group")), picker.element], () => {
    const role = picker.chosen();
    const who = valueOf(name.input);
    // A review without a role would take the member out.
    return who === "" ? "Give the name of the user or the group." : role === null ? "Choose a role." : [change({ kind: group.checked ? "group" : "user", name: who, role }, role), at];
  });
}

// ---- its volumes -----------------------------------------------------------

async function galaxyVolumes(mine: number, body: HTMLElement, galaxy: GalaxyData, path: string): Promise<void> {
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  mount(
    body,
    h("h2", null, "Volumes"),
    h("p", null, "A volume is storage that the spaces of the galaxy share. What is in it stays when a space is deployed again or deleted. Its quota is the most it may hold."),
    holder,
  );
  try {
    const volumes = await call<VolumeData[]>("/api/v1/" + path + "/volumes");
    if (stale(mine)) {
      return;
    }
    const manages = within(galaxy, "galaxy.volumes.manage");
    const { max_volumes, volume_quota } = galaxy.bounds;
    mount(
      holder,
      h("p", null, `The galaxy has ${galaxy.counts.volumes} of at most ${count(max_volumes, "volume", "volumes")}. Their quotas together take ${size(galaxy.counts.quota_used)} of ${size(volume_quota)}.`),
      ...(volumes.length === 0
        ? [emptyState("The galaxy has no volumes.", volume_quota === 0 ? "An administrator of the Hub first gives the galaxy storage for them." : manages ? "Make one with the command below." : "A member who may manage volumes makes the first one.")]
        : volumes.map(volumeCard)),
      ...(manages
        ? [h("p", null, command("openseat galaxy volume create"), " makes a volume."), h("p", null, command("openseat galaxy volume mount"), " gives one to a space.")]
        : []),
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

function volumeCard(volume: VolumeData): HTMLElement {
  const { state, used, unshared_files: unshared } = volume;
  const measured = volume.measured_at ? ", measured " + whenShort(volume.measured_at) : "";
  const over = state === "over_quota" || (used ?? 0) > volume.quota;
  const said = [
    state === "creating" ? "Its storage is being made." : null,
    state === "deleting" ? `It is deleted. Until ${whenShort(volume.delete_after)} an administrator of the Hub can bring it back; then its files are removed for good.` : null,
    state === "removing" ? "Its files are being removed." : null,
  ].filter((words) => words !== null);
  const warned: [string, string | null][] = [
    ["problem", over ? (used === null ? "What it holds could not be measured, so it counts as over its quota." : "It holds more than its quota.") + " No other space can start to write to it." : null],
    ["warn", unshared ? count(unshared, "file", "files") + " in it cannot be used by the other spaces: the program that wrote them keeps them private." : null],
  ];
  return h(
    "section",
    { class: "card panel volume", "aria-label": "Volume " + visible(volume.name) },
    h("div", { class: "actions" }, h("h3", null, bdi(volume.name)), stateMark(state)),
    ...said.map((words) => h("p", null, words)),
    ...warned.map(([kind, words]) => (words === null ? null : h("p", { class: kind }, words))),
    h(
      "dl",
      null,
      ...fact("In use", used === null ? (measured ? "Unknown" + measured : `Not measured yet; the quota is ${size(volume.quota)}`) : `${size(used)} of ${size(volume.quota)}${measured}`),
      ...fact("Quota", volume.method === "hard" ? "Enforced: a write above it fails." : volume.method === "measured" ? "Not enforced: the Hub only measures now and then, and a space can write more." : "Kept in a way this page does not know."),
      ...fact("Writers", volume.shared_writers ? "Several spaces at once" : "One space at a time"),
      ...fact("Backend", bdi(volume.kind + (volume.backend ? ", " + volume.backend : ""))),
      ...fact(
        "Used by",
        volume.mounts.length === 0
          ? "No space uses it."
          : h("ul", null, ...volume.mounts.map((m) => h("li", null, bdi(m.space), " ", mountWords(m)))),
      ),
    ),
  );
}

function size(bytes: number): string {
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let unit = 0;
  let n = bytes;
  for (; n >= 1024 && unit < 4; unit += 1) {
    n /= 1024;
  }
  return Math.round(n * 10) / 10 + " " + units.slice(unit)[0];
}
