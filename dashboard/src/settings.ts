// A space's settings and secrets (stage 6). Both are changes that need a
// review (design §5): the dashboard prepares the change, the Hub's own page
// says it in words, and it is made when the person agrees there. The
// settings are shown as they are stored (what was set; a key left out has
// its default). A secret's value is typed into a form, sent once to prepare
// the review, and cleared at once: it is never shown, kept in the page or in
// any storage of the browser, and the API never gives one back.

// A setting the screen changes, by its key: the kind of value it takes, which
// is how the dashboard words it for the Hub, and what to type for it. For a
// `flag` and a `pick` the hint is the list of its states.
type SettingKind = "count" | "text" | "number" | "flag" | "pick";

interface SettingKey {
  key: string;
  kind: SettingKind;
  hint: string;
  strong: boolean;
}

// The settings the Hub has words for (reviews.md): those of the first
// strength first, then those that need the password. Others, and the launch
// command, are changed with the command line.
const SETTING_KEYS: SettingKey[] = [
  { key: "capacity.min_instances", kind: "count", hint: "a number", strong: false },
  { key: "capacity.max_instances", kind: "count", hint: "a number", strong: false },
  { key: "capacity.slots_per_instance", kind: "count", hint: "a number", strong: false },
  { key: "capacity.spare_slots", kind: "count", hint: "a number", strong: false },
  { key: "capacity.startup_timeout", kind: "text", hint: "a time, such as 60s", strong: false },
  { key: "capacity.idle_timeout", kind: "text", hint: "a time, such as 15m", strong: false },
  { key: "capacity.drain_timeout", kind: "text", hint: "a time, such as 30s", strong: false },
  { key: "capacity.wait_limit", kind: "count", hint: "a number", strong: false },
  { key: "capacity.wait_timeout", kind: "text", hint: "a time, such as 10s", strong: false },
  { key: "capacity.request_timeout", kind: "text", hint: "a time, such as 5m", strong: false },
  { key: "capacity.health_failures", kind: "count", hint: "a number", strong: false },
  { key: "capacity.stop_grace", kind: "text", hint: "a time, such as 10s", strong: false },
  { key: "capacity.max_lifetime", kind: "text", hint: "a time, such as 24h", strong: false },
  { key: "session.session_idle_timeout", kind: "text", hint: "a time, such as 30m", strong: false },
  { key: "session.session_confirm_timeout", kind: "text", hint: "a time, such as 30s", strong: false },
  { key: "session.max_sessions_per_user", kind: "count", hint: "a number", strong: false },
  { key: "resources.cpu", kind: "number", hint: "cores, such as 0.5", strong: false },
  { key: "resources.memory", kind: "text", hint: "a size, such as 512MiB", strong: false },
  { key: "resources.pids", kind: "count", hint: "a number", strong: false },
  { key: "retention.versions_kept", kind: "count", hint: "a number", strong: false },
  { key: "retention.runs_kept", kind: "count", hint: "a number", strong: false },
  { key: "retention.outputs_kept", kind: "count", hint: "a number", strong: false },
  { key: "job.run_timeout", kind: "text", hint: "a time, such as 1h", strong: false },
  { key: "job.concurrency", kind: "pick", hint: "skip queue allow", strong: false },
  { key: "job.retries", kind: "count", hint: "a number", strong: false },
  { key: "resources.network", kind: "pick", hint: "allow deny", strong: true },
  { key: "session.identity", kind: "pick", hint: "header start", strong: true },
  { key: "session.pass_authorization", kind: "flag", hint: "On Off", strong: true },
  { key: "compat.connect_identity", kind: "flag", hint: "On Off", strong: true },
];

const ENV_PREFIX = "launch.env.";
const SETTING_NAME = /^[A-Za-z_][A-Za-z0-9_]{0,127}$/;

// What the space has set, one entry for each key, as the API stores it:
// `capacity.max_instances` and the like. The variants of a document are
// written in the project file and are not part of this list.
function flattenSettings(prefix: string, value: unknown, out: { [key: string]: unknown }): void {
  if (value !== null && typeof value === "object" && !Array.isArray(value)) {
    for (const [name, inner] of Object.entries(value as { [name: string]: unknown })) {
      if (prefix === "" && name === "variants") {
        continue;
      }
      flattenSettings(prefix === "" ? name : prefix + "." + name, inner, out);
    }
  } else {
    out[prefix] = value;
  }
}

// The change of a review for one key: the key's value in the nested form the
// Hub's update takes (`{ capacity: { max_instances: 2 } }`).
function nestedSetting(key: string, value: unknown): { [section: string]: unknown } {
  const parts = key.split(".");
  const section = parts[0] ?? "";
  const rest = parts.slice(1);
  let inner: unknown = value;
  for (let i = rest.length - 1; i >= 0; i--) {
    inner = Object.fromEntries([[rest[i] ?? "", inner]]);
  }
  return Object.fromEntries([[section, inner]]);
}

// The value typed for a key, in the form the Hub reads, or the text that says
// what is wrong with it.
function settingValue(kind: SettingKind, typed: string): { value: unknown } | { problem: string } {
  const text = typed.trim();
  if (text === "") {
    return { problem: "Give a value." };
  }
  if (kind === "count") {
    return /^\d{1,9}$/.test(text) ? { value: Number(text) } : { problem: "Give a whole number." };
  }
  if (kind === "number") {
    const n = Number(text);
    return Number.isFinite(n) && n > 0 ? { value: n } : { problem: "Give a number above zero." };
  }
  return { value: text };
}

async function settingsTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  const at = route("spaces", name, "settings");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const message = h("p", { "aria-live": "polite" });
  mount(body, h("h2", null, "Settings"), holder, message);
  try {
    const answer = await call<{ settings?: unknown; self_access?: boolean }>("/api/v1/spaces/" + encodeURIComponent(name));
    if (stale(mine)) {
      return;
    }
    const set: { [key: string]: unknown } = {};
    flattenSettings("", answer.settings ?? {}, set);
    const known = SETTING_KEYS.map((k) => k.key);
    const env = Object.keys(set)
      .filter((k) => k.startsWith(ENV_PREFIX))
      .sort();
    const others = Object.keys(set)
      .filter((k) => !known.includes(k) && !k.startsWith(ENV_PREFIX))
      .sort();
    const change = can(space, "space.settings.edit");
    mount(
      holder,
      h(
        "p",
        null,
        "What the space has set; a key that is not listed has its default. A change is agreed to on a page of the Hub; a setting marked with a star needs your password and the name of the space typed there.",
      ),
      table(
        ["Setting", "Value now", "New value", "Action"],
        SETTING_KEYS.map((k) => settingRow(k, set[k.key], change, name, at, message)),
      ),
      h("h3", null, "Environment of the launch command"),
      env.length === 0
        ? emptyState("No variable is set for the launch command.", ...(change ? ["Set one with ", command("openseat settings set"), "."] : []))
        : table(
            ["Variable", "Value", "Action"],
            env.map((key) => [
              h("code", null, visible(cut(key.slice(ENV_PREFIX.length), 100))),
              h("code", null, valueText(set[key])),
              change
                ? h(
                    "div",
                    { class: "actions" },
                    on(
                      h("button", { type: "button", "aria-label": "Remove the variable " + visible(cut(key.slice(ENV_PREFIX.length), 100)) }, "Remove"),
                      {
                        click: () => {
                          void reviewChange(name, { kind: "settings", unset: [key] }, at, message);
                        },
                      },
                    ),
                  )
                : "",
            ]),
          ),
      change ? envForm(name, at, message) : null,
      others.length === 0
        ? null
        : h(
            "p",
            null,
            "Also set, and changed with the command line: ",
            others.map((k) => visible(cut(k, 60)) + " = " + valueText(set[k])).join(", "),
            ".",
          ),
      h(
        "p",
        null,
        "The launch command, the schedule of a job and the settings of its variants are changed with ",
        h("code", null, "openseat settings"),
        ", ",
        h("code", null, "openseat deploy"),
        " and the project file. ",
        answer.self_access === true ? "The space may read its own state over its Hub socket." : "",
      ),
      change ? null : h("p", null, notLet("change the settings")),
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

function settingRow(k: SettingKey, now: unknown, change: boolean, name: string, at: string, message: HTMLElement): Kid[] {
  const label = visible(k.key);
  const shown = h("code", null, k.key + (k.strong ? " *" : ""));
  const state = now === undefined ? "" : k.kind === "flag" ? (now === true ? "On" : "Off") : valueText(now);
  const current = now === undefined ? "Default" : h("code", null, state);
  if (!change) {
    return [shown, current, "", ""];
  }
  const buttons: Kid[] = [];
  let input: HTMLElement | null = null;
  if (k.kind === "flag" || k.kind === "pick") {
    // What the default comes to is not in the Hub's answer: an unset key shows
    // "Default" as its state, and no guess.
    const states = k.hint.split(" ").map((v): Choice => [v, v, ""]);
    input = stateControl(
      "Value of " + label,
      "set-" + k.key,
      now === undefined ? [["", "Default", ""], ...states] : states,
      state,
      (v) => reviewChange(name, { kind: "settings", settings: nestedSetting(k.key, k.kind === "flag" ? v === "On" : v) }, at, message),
      true,
    );
  } else {
    const field = h("input", { type: "text", placeholder: k.hint, "aria-label": "New value of " + label });
    input = field;
    buttons.push(
      on(h("button", { type: "button", "aria-label": "Review the change to " + label }, "Review the change"), {
        click: () => {
          const made = settingValue(k.kind, (field as HTMLInputElement).value);
          if ("problem" in made) {
            mount(message, label + ": " + made.problem);
            return;
          }
          void reviewChange(name, { kind: "settings", settings: nestedSetting(k.key, made.value) }, at, message);
        },
      }),
    );
  }
  if (now !== undefined) {
    buttons.push(
      on(h("button", { type: "button", "aria-label": "Return to default: " + label }, "Return to default"), {
        click: () => {
          void reviewChange(name, { kind: "settings", unset: [k.key] }, at, message);
        },
      }),
    );
  }
  return [shown, current, input, h("div", { class: "actions" }, ...buttons)];
}

// A variable of the launch command's environment: its name and value.
// Strong, as `launch.env` is: the instance's process receives it.
function envForm(name: string, at: string, message: HTMLElement): HTMLElement {
  const variable = h("input", { type: "text", id: "env-name", placeholder: "REPORT_DIR", "aria-label": "Variable name" });
  const value = h("input", { type: "text", id: "env-value", "aria-label": "Variable value" });
  const review = on(h("button", { type: "button" }, "Review the change"), {
    click: () => {
      const key = (variable as HTMLInputElement).value.trim();
      if (!SETTING_NAME.test(key)) {
        mount(message, "Give a name of letters, digits and underscores.");
        return;
      }
      void reviewChange(name, { kind: "settings", settings: nestedSetting(ENV_PREFIX + key, (value as HTMLInputElement).value) }, at, message);
    },
  });
  return h(
    "details",
    null,
    h("summary", null, "Set a variable"),
    h(
      "p",
      null,
      "The process receives it as part of its environment. Do not put a secret here: a secret has its own part, and is never shown again. A change of the launch environment is agreed to with your password and the name of the space typed.",
    ),
    h("div", { class: "field" }, h("label", null, "Name ", variable)),
    h("div", { class: "field" }, h("label", null, "Value ", value)),
    h("p", null, review),
  );
}

// ---- secrets ---------------------------------------------------------------

interface SecretRow {
  name: string;
  updated_at: string;
}

const SECRET_NAME = /^[A-Za-z_][A-Za-z0-9_]{0,127}$/;

async function secretsTab(mine: number, body: HTMLElement, space: SpaceRow, name: string): Promise<void> {
  const at = route("spaces", name, "secrets");
  const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
  const message = h("p", { "aria-live": "polite" });
  mount(body, h("h2", null, "Secrets"), holder, message);
  try {
    const answer = await call<(Page<SecretRow> & { provided_by_hub?: string[] }) | SecretRow[]>("/api/v1/spaces/" + encodeURIComponent(name) + "/secrets");
    if (stale(mine)) {
      return;
    }
    const rows = itemsOf(answer);
    const provided = Array.isArray(answer) ? [] : (answer.provided_by_hub ?? []);
    const change = can(space, "space.secrets.edit");
    mount(
      holder,
      h(
        "p",
        null,
        "A secret reaches the space's instances as an environment variable. Its value is never shown, here or anywhere: the names are all the Hub gives back.",
      ),
      rows.length === 0
        ? emptyState("The space has no secret.", ...(change ? ["Set one here, or with ", command("openseat secrets set"), "."] : []))
        : table(
            ["Name", "Changed", "Action"],
            rows.map((s) => [
              h("code", null, visible(cut(s.name, 100))),
              when(s.updated_at),
              change
                ? on(h("button", { type: "button", "aria-label": "Delete the secret " + visible(cut(s.name, 100)) }, "Delete"), {
                    click: () => {
                      void reviewChange(name, { kind: "secret_delete", name: s.name }, at, message);
                    },
                  })
                : "",
            ]),
          ),
      // No row of the table: it is no secret that can be set anew or deleted.
      ...provided.map((given) => h("p", { class: "provided" }, h("code", null, visible(cut(given, 100))), " is provided by the Hub")),
      change ? secretForm(name, at, message) : h("p", null, notLet("change the secrets")),
    );
  } catch (e) {
    if (!stale(mine)) {
      stopped(holder, e);
    }
  }
}

// The form that sets or replaces a secret. The value is read from the field
// once, which is emptied at the same moment; it goes to the Hub in the one
// call that prepares the review, where it is sealed, and is not kept here.
function secretForm(name: string, at: string, message: HTMLElement): HTMLElement {
  const secret = h("input", { type: "text", id: "secret-name", autocomplete: "off", "data-1p-ignore": "true", "data-lpignore": "true", placeholder: "DATABASE_URL", "aria-label": "Name of the secret" });
  const value = h("input", { type: "password", id: "secret-value", autocomplete: "off", "data-1p-ignore": "true", "data-lpignore": "true", "aria-label": "Value of the secret" });
  const review = on(h("button", { type: "button" }, "Review the change"), {
    click: () => {
      const key = (secret as HTMLInputElement).value.trim();
      const typed = (value as HTMLInputElement).value;
      if (!SECRET_NAME.test(key)) {
        mount(message, "Give a name of letters, digits and underscores.");
        return;
      }
      if (typed === "") {
        mount(message, "Give the value of the secret.");
        return;
      }
      (value as HTMLInputElement).value = "";
      void reviewChange(name, { kind: "secret_set", name: key, value: typed }, at, message);
    },
  });
  return h(
    "details",
    null,
    h("summary", null, "Set a secret"),
    h(
      "p",
      null,
      "A secret that has this name is replaced. The change is agreed to on a page of the Hub, with your password and the name of the space typed; the value is sealed there and is never shown again.",
    ),
    h("div", { class: "field" }, h("label", null, "Name ", secret)),
    h("div", { class: "field" }, h("label", null, "Value ", value)),
    h("p", null, review),
  );
}
