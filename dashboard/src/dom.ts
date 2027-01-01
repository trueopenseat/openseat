// The one place that makes elements, and the dashboard's text-only
// constructor (decision DB-20). Foreign text (names, titles, log lines,
// error messages, settings, labels) reaches the page only as a text node,
// or as the value of an attribute of the fixed list below. Nothing here
// turns text into markup, an address (except by `checkedHref`), a style
// or a handler. The build rule (tests/dashboard_build_rule.rs) refuses the
// calls that would, in every other file.

const TAGS = [
  "a", "bdi", "button", "code", "dd", "details", "div", "dl", "dt", "fieldset", "h1", "h2", "h3", "h4",
  "header", "input", "label", "legend", "li", "main", "nav", "ol", "p", "pre", "section", "span",
  "summary", "table", "tbody", "td", "th", "thead", "tr", "ul",
] as const;
type Tag = (typeof TAGS)[number];

const ATTRIBUTES = [
  "aria-busy", "aria-current", "aria-describedby", "aria-hidden", "aria-invalid", "aria-label", "aria-live",
  "aria-selected", "checked", "class", "disabled", "hidden", "href", "id", "name", "open", "placeholder",
  "readonly", "rel", "role", "scope", "tabindex", "title", "type", "value", "data-state", "data-name", "autocomplete", "data-1p-ignore", "data-lpignore",
] as const;
type AttributeName = (typeof ATTRIBUTES)[number];

type Attrs = { [name in AttributeName]?: string | boolean };
type Kid = string | Node | null | undefined;
type Handlers = { [event in "click" | "input"]?: (e: Event) => void };

const ADDRESSES = new Set(["http:", "https:"]);

// An address the dashboard may link to (design §6): one of its own screens
// (`#/...`), the one fixed place in its own page (`#main`, the skip link), or
// an `https` address with no credentials in it.
function checkedHref(href: string): string | null {
  if (href.startsWith("#/") || href === "#main") {
    return href;
  }
  let url: URL;
  try {
    url = new URL(href);
  } catch {
    return null;
  }
  if (url.protocol !== "https:" && !(url.protocol === "http:" && localTestPage() && isLocalTest(url.hostname))) {
    return null;
  }
  if (url.username !== "" || url.password !== "") {
    return null;
  }
  return url.href;
}

// Whether the page itself is served from a host of one machine: only then
// does a link to `http` there make sense.
function localTestPage(): boolean {
  return isLocalTest(new URL(document.baseURI).hostname);
}

// Hosts of a Hub on one machine (development): `http` is allowed there.
function isLocalTest(host: string): boolean {
  return host === "localhost" || host.endsWith(".test") || host.endsWith(".localhost");
}

function h(tag: Tag, attrs: Attrs | null, ...kids: Kid[]): HTMLElement {
  if (!TAGS.includes(tag)) {
    throw new Error("a tag that is not on the list");
  }
  const el = document.createElement(tag);
  if (attrs !== null) {
    for (const name of ATTRIBUTES) {
      const value = attrs[name];
      if (value === undefined || value === false) {
        continue;
      }
      if (value === true) {
        el.setAttribute(name, "");
      } else if (name === "href") {
        const checked = checkedHref(value);
        if (checked !== null) {
          el.setAttribute("href", checked);
          if (!checked.startsWith("#")) {
            el.setAttribute("rel", "noreferrer noopener");
          }
        }
      } else if (name !== "rel") {
        el.setAttribute(name, value);
      }
    }
  }
  append(el, kids);
  return el;
}

// Sets or clears the one state of a control that a screen changes as the
// person types: whether it is invalid, and which texts describe it.
function setAria(el: HTMLElement, name: "aria-invalid" | "aria-describedby" | "aria-expanded", value: string | null): void {
  if (value === null) {
    el.removeAttribute(name);
  } else {
    el.setAttribute(name, value);
  }
}

function append(parent: Node, kids: Kid[]): void {
  for (const kid of kids) {
    if (kid === null || kid === undefined) {
      continue;
    }
    parent.appendChild(typeof kid === "string" ? document.createTextNode(kid) : kid);
  }
}

// Replaces what a node holds. The one way a screen is drawn.
function mount(parent: Element, ...kids: Kid[]): void {
  const nodes: Node[] = [];
  for (const kid of kids) {
    if (kid !== null && kid !== undefined) {
      nodes.push(typeof kid === "string" ? document.createTextNode(kid) : kid);
    }
  }
  parent.replaceChildren(...nodes);
}

function on(el: HTMLElement, handlers: Handlers): HTMLElement {
  if (handlers.click) {
    el.addEventListener("click", handlers.click);
  }
  if (handlers.input) {
    el.addEventListener("input", handlers.input);
  }
  return el;
}

// A link to one of the dashboard's own screens, by its parts.
function route(...parts: string[]): string {
  return "#/" + parts.map((part) => encodeURIComponent(part)).join("/");
}

function link(href: string, ...kids: Kid[]): HTMLElement {
  return h("a", { href }, ...kids);
}

// A space's address as the API gives it: `https`, shown with its host.
function addressLink(address: string): HTMLElement | null {
  const checked = checkedHref(address);
  if (checked === null || checked.startsWith("#") || !ADDRESSES.has(new URL(checked).protocol)) {
    return null;
  }
  return link(checked, "Open ", bdi(new URL(checked).host));
}

// A command of the command line, as the page names it. The text is always a
// literal of the code (a test checks each one against the command reference).
function command(text: string): HTMLElement {
  return h("code", null, text);
}

// What a list says when it has nothing: why it is empty, and below it what to
// do about that. The one way a list says so.
function emptyState(why: string, ...todo: Kid[]): HTMLElement {
  return h("div", { class: "empty" }, h("p", null, why), todo.length === 0 ? null : h("p", null, ...todo));
}

// Foreign text with its direction contained.
function bdi(text: string): HTMLElement {
  return h("bdi", null, visible(cut(text, 200)));
}

// One choice: its value, its title, a line of help, and why this person cannot
// choose it, if that is so.
type Choice = [value: string, title: string, help: string, why?: string | null];

// A group of radio buttons that choose one of `choice`. `now` is chosen from the
// start; with `marked` it is also named as the current one, whatever is chosen.
function choices(legend: string, group: string, choice: Choice[], now: string, chosen: (value: string) => void, marked = false): HTMLElement {
  const rows = choice.map(([value, title, help, why]) => {
    const id = group + "-" + value;
    const line = why || help;
    const radio = h("input", { type: "radio", name: group, id, checked: value === now, disabled: !!why });
    on(radio, { input: () => chosen(value) });
    return h(
      "label",
      { class: "choice" },
      radio,
      h("span", null, h("span", { class: "nm" }, title, ...(marked && value === now ? [" ", h("span", { class: "now" }, "current")] : [])), line === "" ? null : h("span", { class: "help" }, line)),
    );
  });
  return h("fieldset", null, h("legend", null, legend), ...rows);
}

// The one control of a state that lasts (FE-43): every state, with the one the
// Hub has chosen and marked, and a button that works only when another is
// chosen. `save` prepares the review or makes the change; when it ends, the
// control shows the Hub's state again. `small` is the form for a table, where the
// legend, which names the thing, is for screen readers.
function stateControl(legend: string, group: string, states: Choice[], now: string, save: (value: string) => Promise<void>, small = false): HTMLElement {
  let wanted = now;
  const set = choices(legend, group, states, now, (value) => choose(value), true) as HTMLElement & { disabled: boolean };
  const button = on(h("button", { type: "button", disabled: true, "aria-label": "Save: " + legend }, "Save"), {
    click: () => {
      set.disabled = button.disabled = true;
      void save(wanted).then(() => {
        set.disabled = false;
        choose(now);
        for (const radio of set.querySelectorAll("input")) {
          radio.checked = radio.id === group + "-" + now;
        }
        // The button that had the keyboard cannot be used now. The screen may
        // have been drawn again, with the new state.
        if (document.activeElement === document.body || document.activeElement === button) {
          for (const radio of document.querySelectorAll("input")) {
            if (radio.name === group && radio.checked) {
              radio.focus();
            }
          }
        }
      });
    },
  }) as HTMLButtonElement;
  const choose = (value: string): void => {
    wanted = value;
    button.disabled = value === now;
  };
  return h("div", { class: small ? "states small" : "states" }, set, button);
}

// Adds one node to the end of another.
function add(parent: Node, kid: Kid): void {
  append(parent, [kid]);
}

// Puts the keyboard where a new screen begins: at its heading.
function focusHeading(): void {
  const heading = document.querySelector("h1");
  if (heading instanceof HTMLElement) {
    focusNode(heading);
  }
}

// Puts the keyboard on a node that is not a control, such as a heading or a
// region that holds an outcome. `stay`: the page is not scrolled to it, for a
// change that the person did not make.
function focusNode(el: HTMLElement, stay = false): void {
  el.setAttribute("tabindex", "-1");
  el.focus({ preventScroll: stay });
}

// ---- icons -----------------------------------------------------------------
// The one place that makes SVG: a small set of icons drawn from fixed shapes.
// A name picks a drawing from the table below; nothing of an icon comes from
// text. An icon is hidden from screen readers, so it always stands beside a
// word or inside a control that has a name.

const SVG_NAMESPACE = "http://www.w3.org/2000/svg";
const SVG_SHAPES = ["circle", "path", "rect"] as const;
const SVG_ATTRIBUTES = ["cx", "cy", "d", "height", "r", "rx", "width", "x", "y"] as const;
type SvgShape = (typeof SVG_SHAPES)[number];
type SvgAttrs = { [name in (typeof SVG_ATTRIBUTES)[number]]?: string | number };

const ICONS = {
  grid: [
    ["rect", { x: 3, y: 3, width: 7, height: 7, rx: 1.5 }],
    ["rect", { x: 14, y: 3, width: 7, height: 7, rx: 1.5 }],
    ["rect", { x: 3, y: 14, width: 7, height: 7, rx: 1.5 }],
    ["rect", { x: 14, y: 14, width: 7, height: 7, rx: 1.5 }],
  ],
  galaxy: [
    ["circle", { cx: 12, cy: 12, r: 5 }],
    ["path", { d: "M16.5 9.5c3.5-1.2 5.7-1.3 6-.3.5 1.4-3.7 4-9.5 5.9S2 17.4 1.500 16c-.3-1 1.8-2.6 5-4.2" }],
  ],
  users: [
    ["circle", { cx: 9, cy: 8, r: 3.5 }],
    ["path", { d: "M2.5 20c.6-3.6 3-5.5 6.5-5.5s5.9 1.9 6.5 5.5M16 5a3.2 3.2 0 0 1 0 6M18.5 14.8c1.8.8 2.8 2.5 3 5" }],
  ],
  user: [
    ["circle", { cx: 12, cy: 8, r: 4 }],
    ["path", { d: "M4 21c.8-4 3.8-6 8-6s7.2 2 8 6" }],
  ],
  plug: [["path", { d: "M9 3v5M15 3v5M6 8h12v3a6 6 0 0 1-12 0zM12 17v4" }]],
  server: [
    ["rect", { x: 3, y: 4, width: 18, height: 7, rx: 2 }],
    ["rect", { x: 3, y: 13, width: 18, height: 7, rx: 2 }],
    ["path", { d: "M7 7.5h.01M7 16.5h.01" }],
  ],
  list: [["path", { d: "M8 6h13M8 12h13M8 18h13M3.5 6h.01M3.5 12h.01M3.5 18h.01" }]],
  find: [
    ["circle", { cx: 11, cy: 11, r: 7 }],
    ["path", { d: "m20 20-4-4" }],
  ],
  out: [["path", { d: "M14 4h6v6M20 4l-9 9M18 14v5a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h5" }]],
  back: [["path", { d: "m15 5-7 7 7 7" }]],
  git: [
    ["circle", { cx: 6, cy: 5, r: 2.5 }],
    ["circle", { cx: 6, cy: 19, r: 2.5 }],
    ["circle", { cx: 18, cy: 9, r: 2.5 }],
    ["path", { d: "M6 7.5v9M18 11.5c0 3-6 2-11 5.5" }],
  ],
  up: [["path", { d: "M12 16V4M7 9l5-5 5 5M4 20h16" }]],
  key: [
    ["circle", { cx: 8, cy: 15, r: 4 }],
    ["path", { d: "m11 12 9-9M16 7l3 3" }],
  ],
  gear: [
    ["path", { d: "M4 7h10M18 7h2M4 17h2M10 17h10" }],
    ["circle", { cx: 16, cy: 7, r: 2 }],
    ["circle", { cx: 8, cy: 17, r: 2 }],
  ],
  bell: [["path", { d: "M6 16V11a6 6 0 0 1 12 0v5l2 2H4zM10 21h4" }]],
  mail: [
    ["rect", { x: 3, y: 5, width: 18, height: 14, rx: 2 }],
    ["path", { d: "m4 7 8 6 8-6" }],
  ],
  link: [["path", { d: "M10 14a4 4 0 0 0 6 0l3-3a4 4 0 0 0-6-6l-1 1M14 10a4 4 0 0 0-6 0l-3 3a4 4 0 0 0 6 6l1-1" }]],
  layers: [["path", { d: "m12 3 9 5-9 5-9-5zM3 13l9 5 9-5" }]],
  file: [["path", { d: "M6 3h8l4 4v14H6zM14 3v4h4M9 13h6M9 17h6" }]],
  pulse: [["path", { d: "M3 12h4l3-7 4 14 3-7h4" }]],
  play: [["path", { d: "M7 4v16l13-8z" }]],
  clock: [
    ["circle", { cx: 12, cy: 12, r: 9 }],
    ["path", { d: "M12 7v5l3 2" }],
  ],
  group: [
    ["circle", { cx: 8, cy: 9, r: 3 }],
    ["circle", { cx: 17, cy: 10, r: 2.5 }],
    ["path", { d: "M2.5 19c.5-3 2.7-4.5 5.5-4.5s5 1.5 5.5 4.5M15 15c2.8-.5 5.5.5 6.5 4" }],
  ],
} satisfies { [name: string]: [SvgShape, SvgAttrs][] };
type IconName = keyof typeof ICONS;

function icon(name: IconName): SVGElement {
  const drawing: [SvgShape, SvgAttrs][] = ICONS[name];
  const svg = document.createElementNS(SVG_NAMESPACE, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("aria-hidden", "true");
  for (const [shape, attrs] of drawing) {
    if (!SVG_SHAPES.includes(shape)) {
      throw new Error("a shape that is not on the list");
    }
    const part = document.createElementNS(SVG_NAMESPACE, shape);
    for (const attribute of SVG_ATTRIBUTES) {
      const value = attrs[attribute];
      if (value !== undefined) {
        part.setAttribute(attribute, String(value));
      }
    }
    svg.appendChild(part);
  }
  return svg;
}

// A tile for a space or a person: the initials of its name, on one of eight
// fixed colours chosen from the name. The text is a text node; the colour is a
// class from the style sheet.
const TILE_CLASSES = 8;

function initials(text: string): string {
  const words = Array.from(text.matchAll(/[\p{L}\p{N}]+/gu), (m) => m[0]);
  const letters = words.slice(0, 2).map((w) => Array.from(w)[0] ?? "");
  return letters.join("").toUpperCase();
}

function tile(title: string | null, name: string): HTMLElement {
  let sum = 0;
  for (const ch of name) {
    sum = (sum * 31 + (ch.codePointAt(0) ?? 0)) % 997;
  }
  const label = initials(title === null || title === "" ? name : title);
  return h("span", { class: "tile t" + String(sum % TILE_CLASSES), "aria-hidden": "true" }, label === "" ? "?" : label);
}

// Marks a link as the screen that is shown, or not.
function markCurrent(el: HTMLElement, current: boolean): void {
  if (current) {
    el.setAttribute("aria-current", "true");
  } else {
    el.removeAttribute("aria-current");
  }
}

function whenTheRouteChanges(run: () => void): void {
  window.addEventListener("hashchange", run);
}
