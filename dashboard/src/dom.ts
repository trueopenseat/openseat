// The one place that makes elements, and the dashboard's text-only
// constructor (decision DB-20). Foreign text (names, titles, log lines,
// error messages, settings, labels) reaches the page only as a text node,
// or as the value of an attribute of the fixed list below. Nothing here
// turns text into markup, an address (except by `checkedHref`), a style
// or a handler. The build rule (tests/dashboard_build_rule.rs) refuses the
// calls that would, in every other file.

const TAGS = [
  "a", "bdi", "button", "code", "dd", "details", "div", "dl", "dt", "h1", "h2", "h3",
  "header", "input", "label", "li", "main", "nav", "ol", "p", "pre", "section", "span",
  "summary", "table", "tbody", "td", "th", "thead", "tr", "ul",
] as const;
type Tag = (typeof TAGS)[number];

const ATTRIBUTES = [
  "aria-busy", "aria-current", "aria-label", "aria-live", "aria-selected", "class", "disabled",
  "hidden", "href", "id", "open", "placeholder", "rel", "role", "scope", "tabindex", "title",
  "type", "value", "data-state", "autocomplete", "data-1p-ignore", "data-lpignore",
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
// region that holds an outcome.
function focusNode(el: HTMLElement): void {
  el.setAttribute("tabindex", "-1");
  el.focus();
}

function whenTheRouteChanges(run: () => void): void {
  window.addEventListener("hashchange", run);
}
