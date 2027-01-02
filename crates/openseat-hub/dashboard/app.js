"use strict";
const TAGS = [
    "a", "bdi", "button", "code", "dd", "details", "div", "dl", "dt", "fieldset", "h1", "h2", "h3", "h4",
    "header", "input", "label", "legend", "li", "main", "nav", "ol", "p", "pre", "section", "span",
    "summary", "table", "tbody", "td", "th", "thead", "tr", "ul",
];
const ATTRIBUTES = [
    "aria-busy", "aria-current", "aria-describedby", "aria-hidden", "aria-invalid", "aria-label", "aria-live",
    "aria-selected", "checked", "class", "disabled", "hidden", "href", "id", "name", "open", "placeholder",
    "readonly", "rel", "role", "scope", "tabindex", "title", "type", "value", "data-state", "data-name", "autocomplete", "data-1p-ignore", "data-lpignore",
];
const ADDRESSES = new Set(["http:", "https:"]);
function checkedHref(href) {
    if (href.startsWith("#/") || href === "#main") {
        return href;
    }
    let url;
    try {
        url = new URL(href);
    }
    catch {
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
function localTestPage() {
    return isLocalTest(new URL(document.baseURI).hostname);
}
function isLocalTest(host) {
    return host === "localhost" || host.endsWith(".test") || host.endsWith(".localhost");
}
function h(tag, attrs, ...kids) {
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
            }
            else if (name === "href") {
                const checked = checkedHref(value);
                if (checked !== null) {
                    el.setAttribute("href", checked);
                    if (!checked.startsWith("#")) {
                        el.setAttribute("rel", "noreferrer noopener");
                    }
                }
            }
            else if (name !== "rel") {
                el.setAttribute(name, value);
            }
        }
    }
    append(el, kids);
    return el;
}
function setAria(el, name, value) {
    if (value === null) {
        el.removeAttribute(name);
    }
    else {
        el.setAttribute(name, value);
    }
}
function append(parent, kids) {
    for (const kid of kids) {
        if (kid === null || kid === undefined) {
            continue;
        }
        parent.appendChild(typeof kid === "string" ? document.createTextNode(kid) : kid);
    }
}
function mount(parent, ...kids) {
    const nodes = [];
    for (const kid of kids) {
        if (kid !== null && kid !== undefined) {
            nodes.push(typeof kid === "string" ? document.createTextNode(kid) : kid);
        }
    }
    parent.replaceChildren(...nodes);
}
function on(el, handlers) {
    if (handlers.click) {
        el.addEventListener("click", handlers.click);
    }
    if (handlers.input) {
        el.addEventListener("input", handlers.input);
    }
    return el;
}
function route(...parts) {
    return "#/" + parts.map((part) => encodeURIComponent(part)).join("/");
}
function link(href, ...kids) {
    return h("a", { href }, ...kids);
}
function addressLink(address) {
    const checked = checkedHref(address);
    if (checked === null || checked.startsWith("#") || !ADDRESSES.has(new URL(checked).protocol)) {
        return null;
    }
    return link(checked, "Open ", bdi(new URL(checked).host));
}
function command(text) {
    return h("code", null, text);
}
function emptyState(why, ...todo) {
    return h("div", { class: "empty" }, h("p", null, why), todo.length === 0 ? null : h("p", null, ...todo));
}
function bdi(text) {
    return h("bdi", null, visible(cut(text, 200)));
}
function choices(legend, group, choice, now, chosen, marked = false) {
    const rows = choice.map(([value, title, help, why]) => {
        const id = group + "-" + value;
        const line = why || help;
        const radio = h("input", { type: "radio", name: group, id, checked: value === now, disabled: !!why });
        on(radio, { input: () => chosen(value) });
        return h("label", { class: "choice" }, radio, h("span", null, h("span", { class: "nm" }, title, ...(marked && value === now ? [" ", h("span", { class: "now" }, "current")] : [])), line === "" ? null : h("span", { class: "help" }, line)));
    });
    return h("fieldset", null, h("legend", null, legend), ...rows);
}
function stateControl(legend, group, states, now, save, small = false) {
    let wanted = now;
    const set = choices(legend, group, states, now, (value) => choose(value), true);
    const button = on(h("button", { type: "button", disabled: true, "aria-label": "Save: " + legend }, "Save"), {
        click: () => {
            set.disabled = button.disabled = true;
            void save(wanted).then(() => {
                set.disabled = false;
                choose(now);
                for (const radio of set.querySelectorAll("input")) {
                    radio.checked = radio.id === group + "-" + now;
                }
                if (document.activeElement === document.body || document.activeElement === button) {
                    for (const radio of document.querySelectorAll("input")) {
                        if (radio.name === group && radio.checked) {
                            radio.focus();
                        }
                    }
                }
            });
        },
    });
    const choose = (value) => {
        wanted = value;
        button.disabled = value === now;
    };
    return h("div", { class: small ? "states small" : "states" }, set, button);
}
function add(parent, kid) {
    append(parent, [kid]);
}
function focusHeading() {
    const heading = document.querySelector("h1");
    if (heading instanceof HTMLElement) {
        focusNode(heading);
    }
}
function focusNode(el, stay = false) {
    el.setAttribute("tabindex", "-1");
    el.focus({ preventScroll: stay });
}
const SVG_NAMESPACE = "http://www.w3.org/2000/svg";
const SVG_SHAPES = ["circle", "path", "rect"];
const SVG_ATTRIBUTES = ["cx", "cy", "d", "height", "r", "rx", "width", "x", "y"];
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
};
function icon(name) {
    const drawing = ICONS[name];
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
const TILE_CLASSES = 8;
function initials(text) {
    const words = Array.from(text.matchAll(/[\p{L}\p{N}]+/gu), (m) => m[0]);
    const letters = words.slice(0, 2).map((w) => Array.from(w)[0] ?? "");
    return letters.join("").toUpperCase();
}
function tile(title, name) {
    let sum = 0;
    for (const ch of name) {
        sum = (sum * 31 + (ch.codePointAt(0) ?? 0)) % 997;
    }
    const label = initials(title === null || title === "" ? name : title);
    return h("span", { class: "tile t" + String(sum % TILE_CLASSES), "aria-hidden": "true" }, label === "" ? "?" : label);
}
function markCurrent(el, current) {
    if (current) {
        el.setAttribute("aria-current", "true");
    }
    else {
        el.removeAttribute("aria-current");
    }
}
function whenTheRouteChanges(run) {
    window.addEventListener("hashchange", run);
}
const MARKS = {
    0x09: "␉",
    0x1b: "␛",
    0x7f: "␡",
};
function mark(code) {
    const named = MARKS[code];
    if (named !== undefined) {
        return named;
    }
    if (code < 0x20) {
        return String.fromCharCode(0x2400 + code);
    }
    return "⟨" + code.toString(16) + "⟩";
}
function isBidiOrControl(code) {
    return (code < 0x20 ||
        (code >= 0x7f && code <= 0x9f) ||
        code === 0x061c ||
        code === 0x200e ||
        code === 0x200f ||
        (code >= 0x202a && code <= 0x202e) ||
        (code >= 0x2066 && code <= 0x2069));
}
function visible(text) {
    let out = "";
    for (const ch of text) {
        const code = ch.codePointAt(0) ?? 0;
        out += isBidiOrControl(code) ? mark(code) : ch;
    }
    return out;
}
function cut(text, max) {
    const chars = Array.from(text);
    return chars.length <= max ? text : chars.slice(0, max).join("") + "…";
}
const TIME = /^(\d{4}-\d{2}-\d{2})T(\d{2}:\d{2}:\d{2})/;
function when(stamp) {
    if (stamp === null || stamp === undefined) {
        return "";
    }
    const m = TIME.exec(stamp);
    return m === null ? visible(cut(stamp, 40)) : (m[1] ?? "") + " " + (m[2] ?? "") + " UTC";
}
function whenShort(stamp) {
    const full = when(stamp);
    return full.replace(/(\d\d:\d\d):\d\d UTC$/, "$1 UTC");
}
function spaceStateWords(state) {
    switch (state) {
        case "not_deployed":
            return "Nothing is deployed yet.";
        case "idle":
            return "Deployed. No instance runs; one starts on the next request.";
        case "starting":
            return "The first instance is starting.";
        case "serving":
            return "";
        case "at_capacity":
            return "Every slot is in use and no further instance may start.";
        case "crash_loop":
            return "Instances keep crashing. The Hub tries again later.";
        case "platform_changed":
            return "Its environment was built for another platform. Deploy it again.";
        default:
            return "";
    }
}
function words(state) {
    return visible(cut(state.replace(/_/g, " "), 40));
}
const CANCELLABLE = ["queued", "converting", "planning", "restoring", "migrating", "starting"];
const ENDED = ["succeeded", "failed", "cancelled"];
const STATE_OF_PHASE = new Map([
    ["convert", "converting"],
    ["plan", "planning"],
    ["restore", "restoring"],
    ["migrate", "migrating"],
    ["start", "starting"],
    ["activate", "activating"],
]);
function stateWords(state) {
    return state === "migrating" ? "migrating the database" : words(state);
}
function tooLateWords(state) {
    return state === "activating"
        ? "It is too late to cancel it: it is activating."
        : "This dashboard does not know the state \"" + stateWords(state) + "\", so it cannot tell whether the deployment can still be cancelled.";
}
function stepWords(name) {
    return name === "migrate" ? "database migration" : words(name);
}
const PART_OF_A_MIGRATION = "A part of the changes may already be in the database, and the Hub does not undo them. The next deployment runs the migration again.";
function cancelQuestion(state, migrated) {
    const question = "Cancel this deployment? Nothing of it is activated: the space goes on with what it serves now.";
    if (state === "migrating") {
        return question + " It is migrating the database. " + PART_OF_A_MIGRATION;
    }
    return migrated ? question + " The migration of this deployment succeeded, and its changes stay in the database." : question;
}
function programWords(program, interpreter) {
    switch (program?.kind) {
        case "built":
            return "Rust " + (program.toolchain ?? "of a version that is not known");
        case "elixir":
            return "Elixir " + (program.elixir ?? "of a version that is not known") + (program.otp ? ", Erlang/OTP " + program.otp : "");
        case "uploaded":
            return "Uploaded program";
        default:
            return interpreter ?? "";
    }
}
function uploadedHash(program) {
    return program?.kind === "uploaded" ? visible(cut(program.sha256 ?? "", 64)) : "";
}
const TROUBLESHOOTING = "https://trueopenseat.github.io/openseat/dev/reference/troubleshooting/#";
const CODE_FORM = /^[a-z0-9_]{1,40}\.[a-z0-9_]{1,40}$/;
function codeAnchor(code) {
    return code.replace(".", "");
}
function hintFor(status, code) {
    switch (code) {
        case "auth.fresh_signin_required":
            return "This needs a sign-in within the last 15 minutes. Sign in again, and you come back to this screen.";
        case "auth.review_required":
            return "This change needs a review, which this screen does not make.";
        case "review.object_changed":
            return "Someone changed it meanwhile. Open the screen again and make the change once more.";
        default:
            return status === 401 ? "Sign in again to go on." : null;
    }
}
const RENEW_BEFORE_MS = 120_000;
const MAX_FRAME_BYTES = 1_000_000;
const ASSUMED_LIFE_MS = 300_000;
let token = null;
let endsAt = 0;
let sentForRenewal = null;
let renewing = null;
let hubOrigin = "";
function setHubOrigin(origin) {
    hubOrigin = origin;
}
function getHubOrigin() {
    return hubOrigin;
}
function haveToken() {
    return token !== null;
}
function lifeOf(response, answer) {
    if (typeof answer.expires_in === "number" && Number.isFinite(answer.expires_in)) {
        return Math.max(0, answer.expires_in * 1000);
    }
    const date = response.headers.get("Date");
    if (date !== null && typeof answer.expires_at === "string") {
        const hubNow = Date.parse(date);
        const hubEnd = Date.parse(answer.expires_at);
        if (!Number.isNaN(hubNow) && !Number.isNaN(hubEnd)) {
            return Math.max(0, hubEnd - hubNow);
        }
    }
    return ASSUMED_LIFE_MS;
}
function setToken(value, life, arrived) {
    token = value;
    endsAt = arrived + life;
}
function forgetToken() {
    token = null;
    endsAt = 0;
    sentForRenewal = null;
}
function failure(status, body) {
    const parsed = (body ?? {});
    return {
        status,
        code: typeof parsed.code === "string" ? parsed.code : "",
        message: typeof parsed.message === "string" ? parsed.message : "The request failed.",
    };
}
async function readBody(response) {
    let text;
    try {
        text = await response.text();
    }
    catch {
        return null;
    }
    if (text === "") {
        return null;
    }
    try {
        return JSON.parse(text);
    }
    catch {
        return null;
    }
}
function renew() {
    if (renewing !== null) {
        return renewing;
    }
    const current = token;
    const run = async () => {
        if (current === null) {
            return;
        }
        if (current === sentForRenewal) {
            forgetToken();
            throw failure(401, null);
        }
        sentForRenewal = current;
        let response;
        try {
            response = await fetch(hubOrigin + "/api/v1/auth/dashboard-token/renew", {
                method: "POST",
                credentials: "omit",
                headers: { Authorization: "Bearer " + current },
            });
        }
        catch {
            forgetToken();
            throw failure(0, null);
        }
        const arrived = performance.now();
        const body = await readBody(response);
        if (!response.ok) {
            forgetToken();
            throw failure(response.status, body);
        }
        const answer = (body ?? {});
        if (typeof answer.token !== "string") {
            forgetToken();
            throw failure(response.status, null);
        }
        setToken(answer.token, lifeOf(response, answer), arrived);
    };
    renewing = run().finally(() => {
        renewing = null;
    });
    return renewing;
}
async function fresh() {
    if (renewing !== null) {
        await renewing;
    }
    else if (token !== null && performance.now() > endsAt - RENEW_BEFORE_MS) {
        await renew();
    }
    if (token === null) {
        throw failure(401, null);
    }
    return token;
}
async function call(path) {
    return request("GET", path, null);
}
async function send(path, body) {
    return request("POST", path, body);
}
async function request(method, path, body) {
    let bearer;
    try {
        bearer = await fresh();
    }
    catch (e) {
        return unauthenticated(e);
    }
    const headers = new Headers({ Authorization: "Bearer " + bearer });
    if (body !== null) {
        headers.set("Content-Type", "application/json");
    }
    const response = await fetch(hubOrigin + path, {
        method,
        credentials: "omit",
        headers,
        body: body === null ? null : JSON.stringify(body),
    }).catch(() => {
        throw failure(0, { message: "The Hub did not answer. Check your connection and try again." });
    });
    const answer = await readBody(response);
    if (response.status === 401) {
        return unauthenticated(failure(401, answer));
    }
    if (!response.ok) {
        throw failure(response.status, answer);
    }
    onCallSucceeded();
    return answer;
}
function unauthenticated(e) {
    forgetToken();
    onUnauthenticated();
    if (e.status === 401) {
        throw e;
    }
    throw failure(401, null);
}
async function follow(path, signal, onFrame) {
    let bearer;
    try {
        bearer = await fresh();
    }
    catch (e) {
        return unauthenticated(e);
    }
    const response = await fetch(hubOrigin + path, {
        method: "GET",
        credentials: "omit",
        headers: { Authorization: "Bearer " + bearer, Accept: "text/event-stream" },
        signal,
    });
    if (!response.ok || response.body === null) {
        const body = await readBody(response);
        if (response.status === 401) {
            unauthenticated(failure(401, body));
        }
        throw failure(response.status, body);
    }
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    for (;;) {
        const { done, value } = await reader.read();
        if (done) {
            return;
        }
        buffer += decoder.decode(value, { stream: true }).replace(/\r\n?/g, "\n");
        if (buffer.length > MAX_FRAME_BYTES) {
            throw failure(0, null);
        }
        let end = buffer.indexOf("\n\n");
        while (end >= 0) {
            const frame = parseFrame(buffer.slice(0, end));
            buffer = buffer.slice(end + 2);
            if (frame !== null) {
                onFrame(frame);
            }
            end = buffer.indexOf("\n\n");
        }
    }
}
function parseFrame(block) {
    let event = "message";
    let id = null;
    const data = [];
    for (const line of block.split("\n")) {
        if (line === "" || line.startsWith(":")) {
            continue;
        }
        const colon = line.indexOf(":");
        const field = colon < 0 ? line : line.slice(0, colon);
        let value = colon < 0 ? "" : line.slice(colon + 1);
        if (value.startsWith(" ")) {
            value = value.slice(1);
        }
        if (field === "event") {
            event = value;
        }
        else if (field === "data") {
            data.push(value);
        }
        else if (field === "id") {
            id = value;
        }
    }
    return data.length === 0 ? null : { event, data: data.join("\n"), id };
}
function itemsOf(answer) {
    return Array.isArray(answer) ? answer : answer.items;
}
async function exchangeCode(code, secret) {
    let response;
    try {
        response = await fetch(hubOrigin + "/api/v1/auth/dashboard-token", {
            method: "POST",
            credentials: "omit",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ code, secret }),
        });
    }
    catch {
        return false;
    }
    const arrived = performance.now();
    if (!response.ok) {
        return false;
    }
    const body = (await readBody(response));
    if (body === null || typeof body !== "object" || typeof body.token !== "string") {
        return false;
    }
    setToken(body.token, lifeOf(response, body), arrived);
    return true;
}
const PENDING = "openseat.dashboard.pending";
const ATTEMPTS = "openseat.dashboard.attempts";
const MAX_ATTEMPTS = 3;
const TRIP_LIMIT_MS = 5 * 60_000;
const SECRET_FORM = /^[A-Za-z0-9_-]{43}$/;
const ROUTE_FORM = /^#\/[A-Za-z0-9._~%\/-]{0,300}$/;
function base64url(bytes) {
    let text = "";
    for (const b of bytes) {
        text += String.fromCharCode(b);
    }
    return btoa(text).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}
function randomText() {
    const bytes = new Uint8Array(32);
    crypto.getRandomValues(bytes);
    return base64url(bytes);
}
async function digestOf(secret) {
    const bytes = new TextEncoder().encode(secret);
    const digest = await crypto.subtle.digest("SHA-256", bytes);
    return base64url(new Uint8Array(digest));
}
function codeFromFragment() {
    const fragment = window.location.hash.replace(/^#\/?/, "");
    if (!fragment.includes("code=")) {
        return null;
    }
    const params = new URLSearchParams(fragment);
    const code = params.get("code");
    const state = params.get("state");
    return code !== null && state !== null ? { code, state } : null;
}
function stored(key) {
    try {
        return window.sessionStorage.getItem(key);
    }
    catch {
        return null;
    }
}
function store(key, value) {
    try {
        window.sessionStorage.setItem(key, value);
        return true;
    }
    catch {
        return false;
    }
}
function unstore(key) {
    try {
        window.sessionStorage.removeItem(key);
    }
    catch {
    }
}
function recent(made) {
    if (typeof made !== "number") {
        return false;
    }
    const age = Date.now() - made;
    return age >= 0 && age <= TRIP_LIMIT_MS;
}
function attemptsMade() {
    const text = stored(ATTEMPTS);
    if (text === null) {
        return 0;
    }
    try {
        const record = JSON.parse(text);
        return typeof record.n === "number" && recent(record.made) ? record.n : 0;
    }
    catch {
        return 0;
    }
}
function dropStaleTrip() {
    const text = stored(PENDING);
    if (text !== null) {
        let made = null;
        try {
            made = JSON.parse(text).made;
        }
        catch {
            made = null;
        }
        if (!recent(made)) {
            unstore(PENDING);
        }
    }
    if (stored(ATTEMPTS) !== null && attemptsMade() === 0) {
        unstore(ATTEMPTS);
    }
}
let trip = null;
function goThroughTheHub(path = "/auth/dashboard") {
    if (trip === null) {
        trip = makeTrip(path).then((going) => {
            if (!going) {
                trip = null;
            }
            return going;
        });
    }
    return trip;
}
async function makeTrip(path) {
    const tried = attemptsMade();
    if (tried >= MAX_ATTEMPTS) {
        return false;
    }
    const secret = randomText();
    const state = randomText().slice(0, 22);
    const at = window.location.hash;
    const kept = store(ATTEMPTS, JSON.stringify({ n: tried + 1, made: Date.now() })) &&
        store(PENDING, JSON.stringify({ secret, state, at: ROUTE_FORM.test(at) ? at : "#/", made: Date.now() }));
    if (!kept) {
        return false;
    }
    const challenge = await digestOf(secret);
    const query = new URLSearchParams({ challenge, state });
    window.location.assign(getHubOrigin() + path + "?" + query.toString());
    return true;
}
async function exchange(code, state) {
    const text = stored(PENDING);
    unstore(PENDING);
    let pending = {};
    if (text !== null) {
        try {
            pending = JSON.parse(text);
        }
        catch {
            pending = {};
        }
    }
    const at = typeof pending.at === "string" && ROUTE_FORM.test(pending.at) ? pending.at : "#/";
    window.history.replaceState(null, "", window.location.pathname + at);
    if (typeof pending.secret !== "string" ||
        !SECRET_FORM.test(pending.secret) ||
        pending.state !== state ||
        !recent(pending.made)) {
        return false;
    }
    return exchangeCode(code, pending.secret);
}
function clearAttempts() {
    unstore(ATTEMPTS);
    unstore(PENDING);
    trip = null;
}
let proven = false;
function onCallSucceeded() {
    if (!proven) {
        proven = true;
        clearAttempts();
    }
}
function routeParts() {
    const path = window.location.hash.replace(/^#\/?/, "");
    if (path === "") {
        return [];
    }
    try {
        return path.split("/").map((p) => decodeURIComponent(p));
    }
    catch {
        return null;
    }
}
const REVIEW = "openseat.dashboard.review";
const REVIEW_LIMIT_MS = 10 * 60_000;
const REVIEW_ID = /^[A-Za-z0-9_-]{1,100}$/;
const REVIEW_PAGE = /^\/auth\/review\/[A-Za-z0-9_-]{1,100}$/;
function goToReview(id, page, at) {
    if (!REVIEW_ID.test(id) || !REVIEW_PAGE.test(page) || page !== "/auth/review/" + id) {
        return false;
    }
    if (!store(REVIEW, JSON.stringify({ id, at: ROUTE_FORM.test(at) ? at : "#/", made: Date.now() }))) {
        return false;
    }
    window.location.assign(getHubOrigin() + page);
    return true;
}
function takeReview() {
    const text = stored(REVIEW);
    unstore(REVIEW);
    if (text === null) {
        return null;
    }
    let record;
    try {
        record = JSON.parse(text);
    }
    catch {
        return null;
    }
    const age = typeof record.made === "number" ? Date.now() - record.made : -1;
    if (typeof record.id !== "string" || !REVIEW_ID.test(record.id) || age < 0 || age > REVIEW_LIMIT_MS) {
        return null;
    }
    if (typeof record.at === "string" && ROUTE_FORM.test(record.at)) {
        window.history.replaceState(null, "", window.location.pathname + record.at);
    }
    return record.id;
}
function goToRoute(address) {
    window.location.hash = address;
}
function forgetSession() {
    forgetToken();
    clearAttempts();
}
function onUnauthenticated() {
    void goThroughTheHub().then((going) => {
        if (!going) {
            problem("The Hub did not give the dashboard a sign-in. Try again.", true);
        }
    });
}
let mine = new Set();
let hasGalaxies = true;
function may(perm) {
    return mine.has(perm);
}
function can(space, perm) {
    return space.my_permissions?.includes(perm) ?? false;
}
async function rolesOf(kind) {
    return (await call("/api/v1/roles?kind=" + kind)).items;
}
let known = null;
async function catalogue() {
    known ??= (await call("/api/v1/permissions")).items;
    return known;
}
function lacking(role, held, all) {
    const whole = role.permissions.includes("*");
    return all
        .filter((p) => (whole ? p.kind === role.kind : role.permissions.includes(p.name)) && !held.has(p.name))
        .map((p) => p.name);
}
function rolePicker(id, legend, roles, now, lacks) {
    const radios = [];
    const rows = roles.map((role) => {
        const missing = lacks(role);
        const own = id + "-" + role.name;
        const why = own + ".why";
        const no = missing.length > 0;
        const radio = h("input", { type: "radio", name: id, id: own, checked: role.name === now, disabled: no, "aria-describedby": no && why });
        radios.push(radio);
        const more = missing.length > 3 ? ` and ${missing.length - 3} more` : "";
        return h("div", null, h("label", { class: "choice" }, radio, h("span", null, h("span", { class: "nm" }, bdi(role.name)), h("span", { class: "help" }, bdi(role.description)))), no ? h("p", { class: "help why", id: why }, "This role can do more than you can: " + missing.slice(0, 3).join(", ") + more + ".") : null);
    });
    return {
        element: h("fieldset", null, h("legend", null, legend), ...rows),
        chosen: () => roles.find((_, i) => radios[i]?.checked && !radios[i].disabled)?.name ?? null,
    };
}
const MAX_LINES = 2000;
const LINE_CUT = 1000;
let stopCurrent = null;
let screenCount = 0;
function stale(mine) {
    return mine !== screenCount;
}
function root() {
    const el = document.getElementById("view");
    if (el === null) {
        throw new Error("the page has no place for a screen");
    }
    return el;
}
const APPLICATION = "OpenSeat dashboard";
function setTitle(...parts) {
    document.title = [...parts.map((part) => visible(cut(part, 80))), APPLICATION].join(" \u00b7 ");
}
function titleOf(parts) {
    const [first, name, tab] = parts;
    if (first === "admin") {
        return [adminPart(name)?.[2] ?? "", "Administration"];
    }
    if (first === "spaces" && name !== undefined) {
        const label = TABS.find(([key]) => key === (tab ?? "status"));
        return [label === undefined ? "Status" : label[1], name];
    }
    if (first === "galaxies") {
        return name === undefined ? ["Galaxies"] : ["Galaxy", name];
    }
    return [first === "tokens" ? "Tokens" : "Spaces"];
}
function codeLink(code) {
    if (CODE_FORM.test(code)) {
        return link(TROUBLESHOOTING + codeAnchor(code), code);
    }
    return visible(cut(code, 60));
}
function deployLine() {
    return ["Deploy one with ", command("openseat deploy"), " from the project's folder."];
}
function deployLineFor(space) {
    return can(space, "space.deploy") ? deployLine() : [];
}
const SHORT_MESSAGE = 400;
const WHOLE_MESSAGE = 20_000;
function messageParts(message) {
    const text = message.replace(/\r\n/g, "\n").trimEnd();
    const first = text.split("\n", 1)[0] ?? "";
    const line = visible(cut(first, SHORT_MESSAGE));
    const short = cut(text, SHORT_MESSAGE) === text;
    if (short && first === text) {
        return { line, whole: null };
    }
    const shown = cut(text, WHOLE_MESSAGE);
    const lines = shown.split("\n").map(visible).join("\n");
    const whole = h("details", { class: "message", open: short }, h("summary", null, "The whole message"), h("pre", { class: "log", role: "region", tabindex: "0", "aria-label": "The whole message" }, lines), shown === text ? null : h("p", null, "The message is longer: only its beginning is shown."));
    return { line, whole };
}
function failureParts(e) {
    const f = e;
    if (typeof f.status === "number" && typeof f.message === "string") {
        const code = typeof f.code === "string" ? f.code : "";
        const hint = hintFor(f.status, code);
        const { line, whole } = messageParts(f.message);
        return [
            line,
            code === "" ? null : " (",
            code === "" ? null : codeLink(code),
            code === "" ? null : ")",
            hint === null ? null : " " + hint,
            whole,
        ];
    }
    return ["Something went wrong."];
}
function failureText(e) {
    const f = e;
    if (typeof f.status === "number" && typeof f.message === "string") {
        const code = typeof f.code === "string" ? f.code : "";
        const hint = hintFor(f.status, code);
        return (messageParts(f.message).line +
            (code === "" ? "" : " (" + visible(cut(code, 60)) + ")") +
            (hint === null ? "" : " " + hint));
    }
    return "Something went wrong.";
}
function stopped(place, e, ...before) {
    mount(place, ...before, failed(e));
    const alert = document.getElementById("alert");
    if (alert !== null) {
        add(alert, h("p", null, failureText(e)));
    }
}
function failed(e) {
    const again = e.code === "auth.fresh_signin_required" ? [" ", freshSignInButton()] : [];
    return h("div", { class: "problem" }, ...failureParts(e), ...again);
}
function table(head, rows, stack = false) {
    return h("div", { class: stack ? "scroll stack" : "scroll", role: "region", "aria-label": "Table", tabindex: "0" }, h("table", null, h("thead", null, h("tr", null, ...head.map((name) => h("th", { scope: "col" }, name)))), h("tbody", null, ...rows.map((cells) => h("tr", null, ...cells.map((cell, i) => h("td", { "data-name": stack && i > 0 && (head[i] ?? "") }, cell)))))));
}
function stateMark(state) {
    return h("span", { class: "state", "data-state": state }, stateWords(state));
}
const LIST_FILTERS = [
    ["all", "All"],
    ["running", "Running"],
    ["attention", "Needs attention"],
    ["mine", "Mine"],
];
const RUNNING_STATES = ["starting", "serving", "at_capacity", "ready", "running"];
const ATTENTION_STATES = ["crash_loop", "platform_changed", "at_capacity"];
function fitsFilter(row, filter) {
    switch (filter) {
        case "running":
            return RUNNING_STATES.includes(row.state);
        case "attention":
            return ATTENTION_STATES.includes(row.state);
        default:
            return true;
    }
}
function listSummary(rows, shown, filter, more) {
    const noun = (n) => String(n) + (n === 1 ? " space" : " spaces");
    const attention = rows.filter((r) => ATTENTION_STATES.includes(r.state)).length;
    let text = noun(rows.length) + (more ? " on this page so far." : ".");
    if (filter === "running" || filter === "attention") {
        text = String(shown) + " of " + noun(rows.length) + " loaded" + (more ? " (on this page so far)." : ".");
    }
    if (attention > 0 && filter !== "attention") {
        text += " " + String(attention) + (attention === 1 ? " needs attention." : " need attention.");
    }
    return text;
}
async function listScreen(mine) {
    const view = root();
    mount(view, h("h1", null, "Spaces"), h("p", { "aria-busy": "true" }, "Loading."));
    let rows = [];
    let next = null;
    let filter = "all";
    let query = "";
    let generation = 0;
    const more = h("button", { type: "button", hidden: true }, "Load more");
    const holder = h("div", null);
    const sub = h("p", { class: "sub", "aria-live": "polite" }, "");
    const search = h("input", { type: "text", id: "find", placeholder: "Search spaces", "aria-label": "Search spaces", autocomplete: "off" });
    const filters = LIST_FILTERS.map(([key, label]) => on(h("button", { type: "button" }, label), {
        click: () => {
            filter = key;
            void load();
        },
    }));
    const markFilters = () => {
        filters.forEach((b, i) => markCurrent(b, LIST_FILTERS[i]?.[0] === filter));
    };
    const draw = () => {
        const shown = rows.filter((r) => fitsFilter(r, filter));
        let body;
        if (rows.length === 0 && query === "" && filter !== "mine") {
            body = may("server.spaces.create")
                ? emptyState("You have no spaces.", ...deployLine())
                : emptyState("You have no spaces.", "Ask the owner of a space to give you access.");
        }
        else if (shown.length === 0) {
            body = emptyState("No space matches.", next === null ? "Change the search or the filter." : "More spaces are on the next page: load more to look further.");
        }
        else {
            body = spacesList(shown);
        }
        mount(holder, body);
        mount(sub, listSummary(rows, shown.length, filter, next !== null));
        markFilters();
        more.hidden = next === null;
    };
    const fetchPage = async (mineGeneration) => {
        try {
            const after = next === null ? "" : "&after=" + encodeURIComponent(next);
            const q = query === "" ? "" : "&q=" + encodeURIComponent(query);
            const owner = filter === "mine" ? "&owner=" + encodeURIComponent(signedInName) : "";
            const answer = await call("/api/v1/spaces?limit=50" + after + q + owner);
            if (stale(mine) || mineGeneration !== generation) {
                return;
            }
            rows.push(...answer.items);
            next = answer.next;
            draw();
        }
        catch (e) {
            if (!stale(mine) && mineGeneration === generation) {
                stopped(holder, e);
            }
        }
    };
    let loadedFor = "";
    const load = async () => {
        const key = (filter === "mine" ? "mine" : "") + "|" + query;
        if (key === loadedFor && rows.length > 0) {
            draw();
            return;
        }
        loadedFor = key;
        generation += 1;
        rows = [];
        next = null;
        await fetchPage(generation);
    };
    on(more, {
        click: () => {
            void fetchPage(generation);
        },
    });
    on(search, {
        input: () => {
            query = search.value.trim();
            void load();
        },
    });
    const publish = may("server.spaces.create")
        ? h("details", { class: "deploy" }, h("summary", { class: "btn p" }, icon("up"), "Deploy an app"), h("div", { class: "card" }, h("p", null, "Deploy from the folder of the project:"), h("p", null, command("openseat deploy")), h("p", { class: "sub" }, "The command line signs in once, and then deploys the folder.")))
        : null;
    mount(view, h("div", { class: "top" }, h("div", null, h("h1", null, "Spaces"), sub), publish), h("div", { class: "bar" }, h("div", { class: "find" }, icon("find"), search), h("div", { class: "seg", role: "group", "aria-label": "Show" }, ...filters)), holder, more);
    markFilters();
    await load();
}
function spacesList(rows, action) {
    return h("ul", { class: "card" }, ...rows.map((s) => {
        const open = addressLink(s.url) === null ? null : openButton(s);
        return h("li", { class: action ? "row wide" : "row" }, tile(s.title, s.name), h("div", null, h("a", { href: route("spaces", s.name), class: "nm-link" }, h("span", { class: "nm" }, bdi(s.title === null || s.title === "" ? s.name : s.title))), h("span", { class: "mt" }, words(s.type), " · ", bdi(s.name))), h("div", null, stateMark(s.state)), h("div", { class: "h" }, h("span", { class: "nm" }, s.active_version === null ? "Nothing deployed" : "Version " + String(s.active_version)), h("span", { class: "mt" }, "Changed " + when(s.updated_at).slice(0, 10))), h("div", null, open, action?.(s)));
    }));
}
function openButton(space) {
    const checked = checkedHref(space.url);
    if (checked === null || checked.startsWith("#") || !ADDRESSES.has(new URL(checked).protocol)) {
        return null;
    }
    const name = space.title === null || space.title === "" ? space.name : space.title;
    return h("a", { href: checked, class: "btn s", "aria-label": "Open " + visible(cut(name, 100)) }, "Open");
}
const TABS = [
    ["status", "Status"],
    ["versions", "Versions"],
    ["settings", "Settings"],
    ["secrets", "Secrets"],
    ["access", "Access"],
    ["integrations", "Integrations"],
    ["deployments", "Deployments"],
    ["logs", "Logs"],
    ["runs", "Runs"],
    ["schedule", "Schedule"],
    ["params", "Parameters"],
    ["addresses", "Addresses"],
    ["source", "Source"],
    ["mail", "Mail"],
    ["notify", "Notifications"],
];
const DOCUMENT_TYPES = ["quarto", "rmarkdown", "static"];
function isDocument(space) {
    return space.kind === "job" && DOCUMENT_TYPES.includes(space.type);
}
const READERS = {
    status: { perm: "space.open" },
    versions: { perm: "space.deployments.read" },
    settings: { perm: "space.settings.read" },
    secrets: { perm: "space.settings.read" },
    access: { perm: "space.access.read" },
    integrations: { perm: "space.settings.read" },
    deployments: { perm: "space.deployments.read" },
    logs: { perm: "space.logs.read" },
    runs: { perm: "space.runs.read", job: true },
    schedule: { perm: "space.settings.read", job: true },
    params: { perm: "space.open", job: true },
    addresses: { perm: "space.access.read" },
    source: { perm: "space.settings.read" },
    mail: { perm: "space.settings.read" },
    notify: { perm: "space.settings.read" },
};
function tabsOf(space) {
    return TABS.filter(([key]) => {
        const reader = READERS[key];
        return reader !== undefined && (!reader.job || space.kind === "job") && can(space, reader.perm);
    });
}
function notLet(what) {
    return "Your role in this space does not let you " + what + ".";
}
async function roleIn(space) {
    if (space.id === undefined) {
        return null;
    }
    try {
        const answer = await call("/api/v1/spaces?limit=1&id=" + encodeURIComponent(space.id));
        const row = answer.items.find((r) => r.name === space.name);
        return row?.my_role ?? null;
    }
    catch {
        return null;
    }
}
const PARTS = [
    ["overview", "Overview", ["status"]],
    ["deploys", "Deploys", ["versions", "deployments", "source", "runs", "schedule"]],
    ["logs", "Logs", ["logs"]],
    ["access", "Access", ["access", "addresses"]],
    ["settings", "Settings", ["settings", "params", "secrets", "integrations", "mail", "notify"]],
];
function partsOf(space, name, tab) {
    const drawn = tabsOf(space).map(([key]) => key);
    if (!drawn.includes(tab)) {
        drawn.push(tab);
    }
    const labelOf = (key) => TABS.find(([k]) => k === key)?.[1] ?? key;
    const links = PARTS.map(([key, label, keys]) => ({ key, label, tabs: keys.filter((k) => drawn.includes(k)) })).filter((part) => part.tabs.length > 0);
    const current = links.find((part) => part.tabs.includes(tab));
    const nav = h("nav", { "aria-label": "Parts of the space" }, h("div", { class: "tabs" }, ...links.map((part) => h("a", { href: route("spaces", name, part.tabs[0] ?? "status"), "aria-current": part === current ? "true" : false }, part.label))));
    const rows = links
        .map((part) => h("nav", { class: "more", "aria-label": "More of " + part.label, hidden: part !== current || part.tabs.length < 2 }, ...part.tabs.map((key) => h("a", { href: route("spaces", name, key), "aria-current": key === tab ? "page" : false }, labelOf(key)))));
    return [nav, ...rows];
}
function addressText(address) {
    const checked = checkedHref(address);
    if (checked === null || checked.startsWith("#") || !ADDRESSES.has(new URL(checked).protocol)) {
        return null;
    }
    return h("span", { class: "m" }, bdi(new URL(checked).host));
}
function openApp(space) {
    const checked = checkedHref(space.url);
    if (checked === null || checked.startsWith("#") || !ADDRESSES.has(new URL(checked).protocol)) {
        return null;
    }
    return h("a", { href: checked, class: "btn p" }, "Open app", icon("out"));
}
async function spaceScreen(mine, name, tab, id) {
    const view = root();
    mount(view, h("p", { "aria-busy": "true" }, "Loading."));
    let space;
    try {
        space = await call("/api/v1/spaces/" + encodeURIComponent(name));
        space.my_role = await roleIn(space);
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(view, e, link(route(), "All spaces"));
        }
        return;
    }
    if (stale(mine)) {
        return;
    }
    const body = h("div", { id: "tab" });
    const shown = tabsOf(space);
    if (!shown.some(([key]) => key === tab) && ["runs", "schedule", "params", "notify", "settings", "secrets", "access", "integrations"].includes(tab)) {
        tab = "status";
        id = null;
    }
    const shownTab = TABS.find(([key]) => key === tab);
    setTitle(shownTab === undefined ? "Status" : shownTab[1], name);
    const open = openApp(space);
    mount(view, h("a", { href: route(), class: "crumb" }, icon("back"), "All spaces"), h("div", { class: "top" }, h("div", { class: "head" }, tile(space.title, space.name), h("div", null, h("h1", null, bdi(space.title === null || space.title === "" ? space.name : space.title)), h("p", { class: "sub" }, stateMark(space.state), " ", ...(spaceStateWords(space.state) === "" ? [] : [spaceStateWords(space.state), " "]), space.title === null || space.title === "" ? null : h("span", { class: "m" }, bdi(space.name), " \u00b7 "), addressText(space.url)))), open), ...partsOf(space, name, tab), body);
    switch (tab) {
        case "versions":
            await versionsTab(mine, body, space, name);
            break;
        case "settings":
            await settingsTab(mine, body, space, name);
            break;
        case "secrets":
            await secretsTab(mine, body, space, name);
            break;
        case "access":
            await accessTab(mine, body, space, name);
            break;
        case "integrations":
            await integrationsTab(mine, body, space, name);
            break;
        case "deployments":
            if (id === null) {
                await deploymentsTab(mine, body, space, name);
            }
            else {
                await deploymentTab(mine, body, space, name, id);
            }
            break;
        case "logs":
            await logsTab(mine, body, name, id);
            break;
        case "runs":
            if (id === null) {
                await runsTab(mine, body, space, name);
            }
            else {
                await runTab(mine, body, space, name, id);
            }
            break;
        case "schedule":
            await scheduleTab(mine, body, space, name);
            break;
        case "params":
            await paramsTab(mine, body, space, name);
            break;
        case "addresses":
            await addressesTab(mine, body, space, name);
            break;
        case "source":
            await sourceTab(mine, body, space, name);
            break;
        case "mail":
            await mailTab(mine, body, space, name);
            break;
        case "notify":
            await notifyTab(mine, body, space, name);
            break;
        default:
            await statusTab(mine, body, space, name);
    }
}
function card(title, more, ...kids) {
    return h("section", { class: "card" }, h("header", null, h("h2", null, title), more), ...kids);
}
function slotBars(used, total) {
    const count = Math.max(0, Math.min(total, 12));
    const bars = [];
    for (let i = 0; i < count; i += 1) {
        bars.push(h("span", { class: i < used ? "f" : "" }));
    }
    return h("span", { class: "slots", role: "img", "aria-label": String(used) + " of " + String(total) + " slots in use" }, ...bars);
}
function fact(label, value) {
    return [h("dt", null, label), h("dd", null, value)];
}
function ownerOf(space) {
    const { galaxy } = space;
    return galaxy ? h("span", null, "The galaxy ", space.my_galaxy_permissions?.[0] ? h("a", { href: route("galaxies", galaxy) }, bdi(galaxy)) : bdi(galaxy)) : bdi(space.owner);
}
function mountWords(mount) {
    return h("span", null, mount.read_only ? "only reads it at " : "writes to it at ", h("code", null, visible(mount.path)));
}
async function latestLines(mine, holder, name) {
    try {
        const answer = await call("/api/v1/spaces/" + encodeURIComponent(name) + "/logs?limit=8");
        if (stale(mine)) {
            return;
        }
        if (answer.items.length === 0) {
            mount(holder, h("p", { class: "quiet" }, "No line yet. Lines appear here when an instance writes them."));
            return;
        }
        mount(holder, h("pre", { class: "log", role: "region", tabindex: "0", "aria-label": "Latest log lines" }, ...answer.items.map((line) => h("span", null, h("span", { class: "at" }, when(line.at).slice(11, 19) + " "), h("span", { class: line.stream === "stderr" ? "err" : "" }, lineText(line.text)), "\n"))));
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
async function statusTab(mine, body, space, name) {
    const more = space.my_permissions?.some((perm) => perm !== "space.open" && perm !== "space.runs.read");
    const uploaded = h("div", null);
    if (space.active_version !== null && can(space, "space.deployments.read")) {
        void uploadedNote(mine, uploaded, space);
    }
    const running = card("Running now", null, h("dl", null, ...fact("Version", space.active_version === null ? "None" : String(space.active_version)), ...fact("State", words(space.state)), ...fact("Type", space.type === "" ? "None yet" : bdi(space.type)), ...fact("Title", space.title === null ? "None" : bdi(space.title)), ...fact("Last changed", whenShort(space.updated_at))), uploaded);
    const access = card("Who can open it", null, h("dl", null, ...fact("Visible to", words(space.visibility)), ...fact("Owner", ownerOf(space)), ...fact("Your role", space.my_role ? words(space.my_role) : more ? "By permissions" : "None"), ...(space.mounts?.[0] ? fact("Volumes it uses", h("ul", null, ...space.mounts.map((m) => h("li", null, bdi(m.volume), ": ", mountWords(m))))) : [])));
    if (!can(space, "space.logs.read")) {
        mount(body, h("div", { class: "g" }, card("Instances", null, h("p", { class: "quiet" }, notLet("see its instances"))), h("div", null, running, access)));
        return;
    }
    const count = h("span", { class: "mt" }, "");
    const instances = h("div", null, h("p", { "aria-busy": "true", class: "quiet" }, "Loading."));
    const lines = h("div", null, h("p", { "aria-busy": "true", class: "quiet" }, "Loading."));
    const pods = h("div", null);
    mount(body, h("div", { class: "g" }, h("div", null, card("Instances", count, instances), card("Latest log lines", link(route("spaces", name, "logs"), "Open the log"), lines)), h("div", null, running, access)), pods);
    void latestLines(mine, lines, name);
    try {
        const answer = await call("/api/v1/spaces/" + encodeURIComponent(name) + "/instances");
        if (stale(mine)) {
            return;
        }
        const rows = itemsOf(answer);
        mount(count, instanceCounts(rows));
        if (rows.length === 0) {
            mount(instances, emptyState("No instance runs.", ...(space.active_version !== null ? ["One starts on the next request."] : deployLineFor(space))));
            return;
        }
        mount(instances, h("ul", null, ...rows.map((i) => h("li", { class: "li" }, h("div", { class: "x" }, h("span", { class: "nm", title: i.id }, "Instance " + shortId(i.id)), h("span", { class: "mt" }, "Version " + String(i.version) + " \u00b7 started " + whenShort(i.started_at)), slotBars(i.slots_in_use, i.slots)), stateMark(i.state), link(route("spaces", name, "logs", i.id), "Log", h("span", { class: "visually-hidden" }, " of instance " + shortId(i.id)))))));
        mount(pods, podsTable(rows));
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(instances, e);
        }
    }
}
function instanceCounts(rows) {
    const known = ["starting", "draining", "stopping", "exited", "crashed", "lost"];
    const others = new Set([...known, ...rows.map((i) => i.state)]);
    others.delete("ready");
    const of = (state) => rows.filter((i) => i.state === state).length;
    return [
        String(of("ready")) + " running",
        ...[...others].filter((state) => of(state) > 0).map((state) => String(of(state)) + " " + words(state)),
    ].join(", ");
}
function podsTable(rows) {
    const withPod = rows.filter((i) => i.pod !== undefined);
    if (withPod.length === 0) {
        return null;
    }
    const nodes = withPod.some((i) => i.pod?.node !== undefined);
    const stale = withPod.some((i) => i.pod?.stale === true);
    return h("div", null, h("h2", null, "Pods"), stale
        ? h("p", { role: "alert", class: "problem" }, "The Hub has read no complete list of the pods for a while: a row below is as last seen at the time it gives.")
        : null, table(["Pod", "Phase", "Restarts", "Created", "Seen"].concat(nodes ? ["Node"] : []), withPod.map((i) => {
        const p = i.pod;
        const cells = [
            bdi(visible(cut(p?.name ?? "", 120))),
            p?.phase === undefined ? "Unknown" : words(p.phase),
            p?.restarts === undefined ? "Unknown" : String(p.restarts),
            when(p?.created_at),
            (p?.stale === true ? "As last seen at " : "") + when(p?.seen_at),
        ];
        if (nodes) {
            cells.push(p?.node === undefined ? "" : bdi(visible(cut(p.node, 120))));
        }
        return cells;
    })));
}
function programCell(v) {
    const words = bdi(programWords(v.program, v.interpreter_version));
    const hash = uploadedHash(v.program);
    if (hash === "") {
        return words;
    }
    const whole = "SHA-256 " + hash;
    return h("span", { title: whole }, words, " ", h("span", { "aria-hidden": "true" }, h("code", null, cut(hash, 12))), h("span", { class: "visually-hidden" }, whole));
}
async function uploadedNote(mine, holder, space) {
    let note = "Where the program of this version came from could not be read.";
    try {
        const answer = await call("/api/v1/spaces/" + encodeURIComponent(space.name) + "/versions?limit=200");
        const now = answer.items.find((v) => v.number === space.active_version);
        if (now !== undefined) {
            note = now.program?.kind === "uploaded" ? "The program that " + (space.kind === "job" ? "runs" : "serves") + " was uploaded. The Hub did not build it." : "";
        }
    }
    catch {
    }
    if (!stale(mine) && note !== "") {
        mount(holder, h("p", { class: "quiet" }, note));
    }
}
async function versionsTab(mine, body, space, name) {
    const at = route("spaces", name, "versions");
    mount(body, h("h2", null, "Versions"), h("p", { "aria-busy": "true" }, "Loading."));
    try {
        const answer = await call("/api/v1/spaces/" + encodeURIComponent(name) + "/versions");
        if (stale(mine)) {
            return;
        }
        const rows = itemsOf(answer);
        const message = h("p", { "aria-live": "polite" });
        const keep = h("input", { type: "checkbox", id: "rollback-keep" });
        const change = can(space, "space.deploy");
        mount(body, h("h2", null, "Versions"), rows.length === 0
            ? emptyState("No version yet.", ...deployLineFor(space))
            : table(["Number", "Serving", "Made", "How", "Source", "Program", "Action"], rows.map((v) => [
                String(v.number),
                v.active ? "Serving" : "",
                when(v.created_at),
                words(v.trigger),
                v.source ? bdi(sourceText(v.source)) : "",
                programCell(v),
                change && !v.active && !v.not_understood
                    ? on(h("button", { type: "button", "aria-label": "Roll back to version " + String(v.number) }, "Roll back"), {
                        click: () => {
                            const rollback = { kind: "rollback", version: v.number };
                            if (keep.checked) {
                                rollback.keep_settings = true;
                            }
                            void reviewChange(name, rollback, at, message);
                        },
                    })
                    : "",
            ])), change && rows.length > 0
            ? h("div", null, h("p", null, h("label", null, keep, " Keep the settings the space has now; otherwise the version's own settings come back")), h("p", null, "A rollback is agreed to on a page of the Hub. If the space follows its Git source, following stops."))
            : null, message);
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(body, e, h("h2", null, "Versions"));
        }
    }
}
function sourceText(source) {
    const commit = source.commit === undefined ? "" : source.commit.slice(0, 12);
    return [source.repository, source.ref, commit].filter((p) => p).join(" ");
}
async function deploymentsTab(mine, body, space, name) {
    mount(body, h("h2", null, "Deployments"), h("p", { "aria-busy": "true" }, "Loading."));
    try {
        const answer = await call("/api/v1/spaces/" + encodeURIComponent(name) + "/deployments");
        if (stale(mine)) {
            return;
        }
        const rows = itemsOf(answer);
        const logs = can(space, "space.logs.read");
        mount(body, h("h2", null, "Deployments"), rows.length === 0
            ? emptyState("No deployment yet.", ...deployLineFor(space))
            : table(["Started", "State", "Phase", "Version", "By", "Ended", "Log"], rows.map((d) => [
                when(d.created_at),
                stateMark(d.state),
                d.phase === null ? "" : stepWords(d.phase),
                d.version === null ? "" : String(d.version),
                bdi(d.user),
                when(d.finished_at),
                logs ? link(route("spaces", name, "deployments", d.id), "Open") : "",
            ])));
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(body, e, h("h2", null, "Deployments"));
        }
    }
}
function isOver(row) {
    return row.finished_at !== null || ENDED.includes(row.state);
}
function endParts(state, error) {
    const { line, whole } = messageParts(error?.message ?? "");
    return ["Ended: " + stateWords(state) + "." + (line === "" ? "" : " " + line), whole];
}
function endView(place) {
    let shown = null;
    return (state, error) => {
        const end = JSON.stringify([state, error?.message ?? ""]);
        if (end !== shown) {
            shown = end;
            mount(place, ...endParts(state, error));
        }
    };
}
function canceller(mine, id, ended) {
    const path = "/api/v1/deployments/" + encodeURIComponent(id);
    const place = h("div", null);
    const said = h("div", { "aria-live": "polite" });
    const question = h("p", { "aria-live": "polite" });
    let at = { state: "", migrated: false };
    let step = "none";
    let isEnded = false;
    const offer = on(h("button", { type: "button" }, "Cancel the deployment"), {
        click: () => {
            step = "ask";
            mount(said);
            mount(question, cancelQuestion(at.state, at.migrated));
            mount(place, h("div", { class: "card ask" }, question, h("p", null, yes, " ", no)));
            focusNode(question);
        },
    });
    const show = () => {
        step = CANCELLABLE.includes(at.state) ? "offer" : "none";
        mount(place, step === "offer" ? offer : null);
    };
    const no = on(h("button", { type: "button" }, "Let it go on"), {
        click: () => {
            show();
            if (step === "offer") {
                offer.focus();
            }
        },
    });
    const ask = async () => {
        step = "asked";
        mount(place);
        mount(said, "Asking the Hub to cancel it.");
        focusNode(said);
        const done = (row) => {
            if (!stale(mine) && !isEnded && row !== null && isOver(row)) {
                ended(row);
            }
            return stale(mine) || isEnded;
        };
        try {
            const row = await send(path + "/cancel", null);
            if (done(row)) {
                return;
            }
            mount(said, CANCELLABLE.includes(row.state)
                ? "Cancel asked. The Hub stops the step that goes on."
                : tooLateWords(row.state));
        }
        catch (e) {
            const row = await call(path).catch(() => null);
            if (done(row)) {
                return;
            }
            mount(said, ...failureParts(e));
            show();
        }
    };
    const yes = on(h("button", { type: "button" }, "Cancel the deployment"), {
        click: () => {
            void ask();
        },
    });
    const close = (words) => {
        const held = place.contains(document.activeElement);
        mount(place);
        mount(said, words);
        if (held) {
            focusNode(said, true);
        }
    };
    return {
        box: h("div", null, place, said),
        now(state, migrated) {
            at = { state, migrated };
            if (step === "ask" && CANCELLABLE.includes(state)) {
                const asked = cancelQuestion(state, migrated);
                if (question.textContent !== asked) {
                    mount(question, asked);
                }
            }
            else if (step === "ask") {
                step = "none";
                close(tooLateWords(state));
            }
            else if (step !== "asked" && (step === "offer") !== CANCELLABLE.includes(state)) {
                const held = place.contains(document.activeElement);
                show();
                if (held) {
                    focusNode(said, true);
                }
                else if (step === "offer") {
                    mount(said);
                }
            }
        },
        over() {
            isEnded = true;
            step = "none";
            mount(place);
            mount(said);
        },
    };
}
async function deploymentTab(mine, body, space, name, id) {
    if (stale(mine)) {
        return;
    }
    const back = link(route("spaces", name, "deployments"), "All deployments");
    const phases = h("ol", { class: "phases" });
    const log = h("pre", { class: "log tall", role: "region", tabindex: "0", "aria-label": "Deployment log" });
    const state = h("p", null);
    const result = h("div", { class: "result", "aria-live": "polite" }, "Following the log.");
    const path = "/api/v1/deployments/" + encodeURIComponent(id);
    const showEnd = endView(result);
    let over = false;
    let ended = false;
    const end = (row) => {
        const held = cancel.box.contains(document.activeElement);
        over = true;
        ended = true;
        cancel.over();
        mount(state, stateMark(row.state));
        showEnd(row.state, row.error);
        if (held) {
            focusNode(result, true);
        }
    };
    const cancel = canceller(mine, id, end);
    mount(body, back, h("h2", null, "Deployment"), state, result, cancel.box, h("h3", null, "Phases"), phases, h("h3", null, "Log"), log);
    const row = await call(path).catch(() => null);
    if (stale(mine)) {
        return;
    }
    const offers = can(space, "space.deploy");
    if (row !== null) {
        over = isOver(row);
        mount(state, stateMark(row.state));
        if (offers && !over) {
            cancel.now(row.state, false);
        }
    }
    const controller = new AbortController();
    stopCurrent = () => controller.abort();
    const lines = logView(log, MAX_LINES, null);
    let migrated = false;
    const closed = async (...otherwise) => {
        if (ended) {
            return;
        }
        const last = await call(path).catch(() => null);
        if (stale(mine) || ended) {
            return;
        }
        if (last !== null && isOver(last)) {
            end(last);
        }
        else {
            mount(result, ...otherwise, " This page follows the deployment no more: load it again to see how it went on.");
        }
    };
    try {
        await follow(path + "/log?follow=true", controller.signal, (frame) => {
            let data;
            try {
                data = JSON.parse(frame.data);
            }
            catch {
                return;
            }
            if (frame.event === "phase" && data.name !== undefined) {
                add(phases, h("li", null, stepWords(data.name) + ": " + words(data.status ?? "")));
                migrated = migrated || (data.name === "migrate" && data.status === "succeeded");
                if (!over && data.status === "started") {
                    const now = STATE_OF_PHASE.get(data.name) ?? data.name;
                    mount(state, stateMark(now));
                    if (offers) {
                        cancel.now(now, migrated);
                    }
                }
            }
            else if (frame.event === "line" && typeof data.text === "string") {
                lines.push(lineText(data.text));
            }
            else if (frame.event === "result") {
                end({ state: data.state ?? "", error: data.error });
            }
        });
        await closed("The log has ended.");
    }
    catch (e) {
        if (!controller.signal.aborted) {
            await closed(...failureParts(e));
        }
    }
}
function lineNode(line, needle) {
    if (needle === "" && line.stream !== "stderr") {
        return line.text + "\n";
    }
    const kids = [];
    if (needle === "") {
        kids.push(line.text);
    }
    else {
        let from = 0;
        for (let at = line.text.indexOf(needle); at >= 0; at = line.text.indexOf(needle, from)) {
            kids.push(line.text.slice(from, at), h("span", { class: "hit" }, needle));
            from = at + needle.length;
        }
        kids.push(line.text.slice(from));
    }
    kids.push("\n");
    return h("span", { class: line.stream === "stderr" ? "err" : "" }, ...kids);
}
function logView(pre, cap, empty) {
    const lines = [];
    let waiting = [];
    let scheduled = false;
    let needle = "";
    let hidden = [];
    const matches = (line) => (needle === "" || line.text.includes(needle)) && !hidden.includes(line.stream);
    const showEmpty = () => {
        if (empty !== null) {
            empty.hidden = pre.childNodes.length > 0;
        }
    };
    const flush = () => {
        scheduled = false;
        const batch = waiting;
        waiting = [];
        for (const line of batch) {
            if (matches(line)) {
                add(pre, lineNode(line, needle));
            }
        }
        while (pre.childNodes.length > cap && pre.firstChild !== null) {
            pre.firstChild.remove();
        }
        showEmpty();
    };
    showEmpty();
    return {
        push(line, stream = "") {
            const kept = { text: line, stream };
            lines.push(kept);
            if (lines.length > cap) {
                lines.shift();
            }
            waiting.push(kept);
            if (waiting.length > cap) {
                waiting.splice(0, waiting.length - cap);
            }
            if (!scheduled) {
                scheduled = true;
                window.requestAnimationFrame(flush);
            }
        },
        filter(text, away = []) {
            needle = text;
            hidden = away;
            waiting = [];
            mount(pre, ...lines.filter(matches).slice(-cap).map((line) => lineNode(line, needle)));
            showEmpty();
        },
    };
}
function lineText(text) {
    return visible(cut(text, LINE_CUT));
}
function shortId(id) {
    return visible(id.slice(0, 8));
}
function instanceHeader(i) {
    const rows = [
        h("dt", null, "Instance"),
        h("dd", null, bdi(i.id)),
        h("dt", null, "Version"),
        h("dd", null, String(i.version)),
        h("dt", null, "State"),
        h("dd", null, stateMark(i.state)),
        h("dt", null, "Slots in use"),
        h("dd", null, String(i.slots_in_use) + " of " + String(i.slots)),
        h("dt", null, "Started"),
        h("dd", null, when(i.started_at)),
    ];
    if (typeof i.spec_current === "boolean") {
        rows.push(h("dt", null, "Settings"), h("dd", null, i.spec_current ? "Runs the current settings" : "Runs older settings; it is replaced when it ends"));
    }
    if (i.pod !== undefined) {
        rows.push(h("dt", null, "Pod"), h("dd", null, bdi(visible(cut(i.pod.name, 120)))));
        if (i.pod.node !== undefined) {
            rows.push(h("dt", null, "Node"), h("dd", null, bdi(visible(cut(i.pod.node, 120)))));
        }
    }
    return h("section", { "aria-label": "Instance " + shortId(i.id), class: "instance" }, h("dl", null, ...rows));
}
async function instancesOf(name) {
    try {
        return itemsOf(await call("/api/v1/spaces/" + encodeURIComponent(name) + "/instances"));
    }
    catch {
        return null;
    }
}
async function logsTab(mine, body, name, instance) {
    mount(body, h("h2", null, "Logs"), h("p", { "aria-busy": "true" }, "Loading."));
    const rows = await instancesOf(name);
    if (stale(mine)) {
        return;
    }
    const log = h("pre", { class: "log tall", role: "region", tabindex: "0", "aria-label": instance === null ? "Log of all instances" : "Log of instance " + shortId(instance) });
    const note = h("p", { "aria-live": "polite" }, "Connecting.");
    const search = h("input", { type: "text", id: "search", placeholder: "Text to find", "aria-label": "Find in the loaded lines" });
    const empty = emptyState("Nothing to show.", "Lines appear here when an instance writes them.");
    const lines = logView(log, MAX_LINES, empty);
    const box = (id, label) => {
        const input = h("input", { type: "checkbox", id });
        input.checked = true;
        return [input, h("label", null, input, " " + label)];
    };
    const [outBox, outLabel] = box("stream-stdout", "Standard output");
    const [errBox, errLabel] = box("stream-stderr", "Standard error");
    const refilter = () => {
        const away = [];
        if (!outBox.checked) {
            away.push("stdout");
        }
        if (!errBox.checked) {
            away.push("stderr");
        }
        lines.filter(search.value, away);
    };
    on(search, { input: refilter });
    on(outBox, { click: refilter });
    on(errBox, { click: refilter });
    const streams = h("div", { class: "seg", role: "group", "aria-label": "Streams to show" }, outLabel, " ", errLabel);
    const controller = new AbortController();
    stopCurrent = () => controller.abort();
    const stop = on(h("button", { type: "button" }, "Stop following"), {
        click: () => controller.abort(),
    });
    const choice = (id, text) => h("li", null, h("a", { href: id === null ? route("spaces", name, "logs") : route("spaces", name, "logs", id), "aria-current": id === instance ? "true" : false, title: id ?? false }, text));
    const options = (rows ?? []).map((i) => choice(i.id, shortId(i.id) + " \u00b7 version " + String(i.version) + " \u00b7 " + words(i.state)));
    if (instance !== null && !(rows ?? []).some((i) => i.id === instance)) {
        options.push(choice(instance, shortId(instance)));
    }
    const chooser = h("nav", { "aria-label": "Instance to read the log of" }, h("ul", { class: "seg" }, choice(null, "All instances"), ...options));
    const shown = instance === null ? undefined : (rows ?? []).find((i) => i.id === instance);
    const header = shown === undefined ? null : instanceHeader(shown);
    mount(body, h("h2", null, "Logs"), chooser, header, h("div", { class: "bar" }, h("label", { class: "find" }, icon("find"), h("span", { class: "visually-hidden" }, "Find in the lines loaded "), search), streams, stop), note, empty, log);
    const run = async () => {
        try {
            mount(note, instance === null
                ? "Following. The newest " + String(MAX_LINES) + " lines are kept."
                : "Following the log of instance " + shortId(instance) + ". The newest " + String(MAX_LINES) + " lines are kept.");
            const wanted = instance === null ? "" : "&instance=" + encodeURIComponent(instance);
            await follow("/api/v1/spaces/" + encodeURIComponent(name) + "/logs?follow=true&limit=200" + wanted, controller.signal, (frame) => {
                if (frame.event !== "line") {
                    return;
                }
                let data;
                try {
                    data = JSON.parse(frame.data);
                }
                catch {
                    return;
                }
                const prefix = instance === null ? shortId(String(data.instance)) + " " : "";
                lines.push(prefix + when(data.at) + " " + words(data.stream) + " " + lineText(data.text), data.stream);
            });
            if (instance === null) {
                mount(note, "The stream ended.");
                return;
            }
            const now = await instancesOf(name);
            const gone = now !== null && !now.some((i) => i.id === instance && !["exited", "crashed", "lost"].includes(i.state));
            mount(note, gone ? "This instance has ended." : "The stream ended.");
        }
        catch (e) {
            if (controller.signal.aborted) {
                mount(note, "Stopped following.");
            }
            else {
                mount(note, ...failureParts(e), " ", link(route("spaces", name, "logs"), "All instances"));
            }
        }
    };
    void run();
}
function notFound() {
    setTitle("Not found");
    mount(root(), h("h1", null, "Not found"), h("p", null, "There is no such screen. "), link(route(), "All spaces"));
}
async function show() {
    screenCount += 1;
    const mine = screenCount;
    markSide();
    const note = document.getElementById("note");
    if (note !== null) {
        mount(note);
    }
    const alert = document.getElementById("alert");
    if (alert !== null) {
        mount(alert);
    }
    if (stopCurrent !== null) {
        stopCurrent();
        stopCurrent = null;
    }
    const parts = routeParts();
    if (parts === null || (parts[0] !== undefined && !["", "spaces", "galaxies", "admin", "tokens"].includes(parts[0]))) {
        notFound();
        focusHeading();
        return;
    }
    const [first, name, tab, id] = parts;
    setTitle(...titleOf(parts));
    if (first === "admin") {
        await adminScreen(mine, parts.slice(1));
    }
    else if (first === "tokens") {
        await tokensScreen(mine);
    }
    else if (first === "galaxies" && !hasGalaxies) {
        mount(root(), h("h1", null, "Galaxies"), h("p", null, "Galaxies are turned off on this Hub."));
    }
    else if (first === "galaxies") {
        await (name ? galaxyScreen(mine, name, tab) : galaxiesScreen(mine));
    }
    else if (first === "spaces" && name !== undefined) {
        await spaceScreen(mine, name, tab ?? "status", id ?? null);
    }
    else {
        await listScreen(mine);
    }
    if (!stale(mine)) {
        focusHeading();
    }
}
function valueText(value) {
    const text = typeof value === "string" ? value : JSON.stringify(value);
    return visible(cut(text === undefined ? "" : text, 200));
}
function mayCancel(run) {
    return (run.state === "queued" || run.state === "running") && run.trigger !== "deploy" && run.trigger !== "rollback" && run.trigger !== "migrate";
}
function runPath(id) {
    return "/api/v1/runs/" + encodeURIComponent(id);
}
async function runsTab(mine, body, space, name) {
    const base = "/api/v1/spaces/" + encodeURIComponent(name);
    const rows = [];
    let next = null;
    const holder = h("div", null);
    const more = h("button", { type: "button", hidden: true }, "Load more");
    const message = h("p", { "aria-live": "polite" });
    const starts = can(space, "space.runs.start");
    const draw = () => {
        mount(holder, rows.length === 0
            ? emptyState("No run yet.", ...(starts
                ? ["Start one here, or with ", command("openseat run"), "."]
                : [notLet("start one")]))
            : table(["Started", "State", "How", "Version", "By", "Variant", "Ended", "Details", "Action"], rows.map((r) => [
                when(r.created_at),
                stateMark(r.state),
                stepWords(r.trigger),
                r.version === null ? "" : String(r.version),
                r.requested_by === null ? "" : bdi(r.requested_by),
                r.variant ? bdi(r.variant) : "",
                when(r.finished_at),
                link(route("spaces", name, "runs", r.id), "Open"),
                starts && mayCancel(r) ? cancelButton(r, message, draw) : "",
            ])));
        more.hidden = next === null;
    };
    const page = async () => {
        try {
            const after = next === null ? "" : "&after=" + encodeURIComponent(next);
            const answer = await call(base + "/runs?limit=50" + after);
            if (stale(mine)) {
                return;
            }
            rows.push(...answer.items);
            next = answer.next;
            draw();
        }
        catch (e) {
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
    const start = h("div", null);
    mount(body, h("h2", null, "Runs"), start, message, holder, more);
    mount(holder, h("p", { "aria-busy": "true" }, "Loading."));
    const starting = starts
        ? startPanel(mine, name, message, space).then((panel) => {
            if (!stale(mine)) {
                mount(start, panel);
            }
        })
        : Promise.resolve();
    await Promise.all([starting, page()]);
}
function cancelButton(run, message, redraw) {
    return on(h("button", { type: "button", "aria-label": "Cancel the run of " + when(run.created_at) }, "Cancel"), {
        click: () => {
            void (async () => {
                try {
                    const answer = await send(runPath(run.id) + "/cancel", null);
                    run.state = answer.state;
                    run.finished_at = answer.finished_at;
                    mount(message, "Cancel asked: the run is " + words(answer.state) + ".");
                    redraw();
                }
                catch (e) {
                    mount(message, ...failureParts(e));
                }
            })();
        },
    });
}
async function startPanel(mine, name, message, space) {
    const holder = h("div", null);
    let declared = {};
    const document = isDocument(space);
    const reads = can(space, "space.settings.read");
    if (!document && reads) {
        try {
            declared = await call("/api/v1/spaces/" + encodeURIComponent(name) + "/params");
        }
        catch {
            declared = {};
        }
    }
    if (stale(mine)) {
        return holder;
    }
    const inputs = Object.keys(declared)
        .sort()
        .map((key) => {
        const decl = declared[key];
        const choices = decl?.choices ? ", one of " + decl.choices.map((c) => valueText(c)).join(", ") : "";
        const input = h("input", {
            type: "text",
            placeholder: valueText(decl?.default),
            "aria-label": "Value of " + visible(cut(key, 60)),
        });
        return [key, h("div", null, h("label", null, bdi(key), " (", words(decl?.type ?? ""), choices, ") ", input))];
    });
    const start = on(h("button", { type: "button" }, "Start a run"), {
        click: () => {
            const params = {};
            for (const [key, field] of inputs) {
                const input = field.querySelector("input");
                const value = input === null ? "" : input.value;
                if (value !== "") {
                    params[key] = value;
                }
            }
            void startRun(name, Object.keys(params).length === 0 ? null : { params }, message);
        },
    });
    mount(holder, h("details", { open: true }, h("summary", null, "Start a run"), document
        ? h("p", null, "A document takes no values for one run; its variants render with values. This renders the default.")
        : !reads
            ? h("p", null, notLet("read its parameters. The run uses their defaults"))
            : inputs.length === 0
                ? h("p", null, "This space declares no parameters.")
                : h("p", null, "Leave a value empty to use its default."), ...inputs.map(([, field]) => field), h("p", null, start)));
    return holder;
}
async function startRun(name, body, message) {
    try {
        const run = await send("/api/v1/spaces/" + encodeURIComponent(name) + "/runs", body);
        goToRoute(route("spaces", name, "runs", run.id));
    }
    catch (e) {
        mount(message, ...failureParts(e));
    }
}
async function runTab(mine, body, space, name, id) {
    const back = link(route("spaces", name, "runs"), "All runs");
    const facts = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    const message = h("p", { "aria-live": "polite" });
    const result = h("div", { class: "result", "aria-live": "polite" }, "Following the log.");
    const log = h("pre", { class: "log", role: "region", tabindex: "0", "aria-label": "Run log" });
    mount(body, back, h("h2", null, "Run"), facts, message, h("h3", null, "Log"), result, log);
    const showEnd = endView(result);
    let why = null;
    const draw = (run) => {
        const held = document.activeElement;
        const top = held?.scrollTop ?? 0;
        const rows = [
            h("dt", null, "State"),
            h("dd", null, stateMark(run.state)),
            h("dt", null, "How"),
            h("dd", null, stepWords(run.trigger) + (run.attempt > 1 ? ", attempt " + String(run.attempt) : "")),
            h("dt", null, "Version"),
            h("dd", null, run.version === null ? "None yet" : String(run.version)),
            h("dt", null, "Asked by"),
            h("dd", null, run.requested_by === null ? "Nobody: the Hub" : bdi(run.requested_by)),
            h("dt", null, "Variant"),
            h("dd", null, run.variant ? bdi(run.variant) : "The default"),
            h("dt", null, "Made"),
            h("dd", null, when(run.created_at)),
            h("dt", null, "Started"),
            h("dd", null, when(run.started_at)),
            h("dt", null, "Ended"),
            h("dd", null, when(run.finished_at)),
        ];
        if (run.scheduled_for) {
            rows.push(h("dt", null, "Firing"), h("dd", null, when(run.scheduled_for)));
        }
        if (run.exit_code !== null) {
            rows.push(h("dt", null, "Exit code"), h("dd", null, String(run.exit_code)));
        }
        if (run.reason) {
            const message = run.message ?? "";
            why = why?.message === message ? why : { message, ...messageParts(message) };
            const { line, whole } = why;
            rows.push(h("dt", null, "Why it did not succeed"), h("dd", null, bdi(run.reason), line === "" ? null : " ", line === "" ? null : h("bdi", null, line), whole));
        }
        const params = run.params ? Object.keys(run.params).sort() : [];
        if (params.length > 0) {
            rows.push(h("dt", null, "Parameters"), h("dd", null, h("ul", null, ...params.map((key) => h("li", null, bdi(key), " = ", h("code", null, valueText(run.params?.[key])))))));
        }
        mount(facts, h("dl", null, ...rows), can(space, "space.runs.start") && mayCancel(run)
            ? h("p", null, on(h("button", { type: "button" }, "Cancel this run"), {
                click: () => {
                    void (async () => {
                        try {
                            const answer = await send(runPath(id) + "/cancel", null);
                            mount(message, "Cancel asked: the run is " + words(answer.state) + ".");
                            draw(answer);
                        }
                        catch (e) {
                            mount(message, ...failureParts(e));
                        }
                    })();
                },
            }))
            : (run.trigger === "migrate" || run.trigger === "deploy") && (run.state === "queued" || run.state === "running")
                ? h("p", null, "It is a step of a deployment and ends with it. ", link(route("spaces", name, "deployments"), "See the deployments"), ".")
                : null);
        if (held instanceof HTMLElement && facts.contains(held)) {
            held.focus({ preventScroll: true });
            held.scrollTop = top;
        }
    };
    const read = async () => {
        try {
            const run = await call(runPath(id));
            if (!stale(mine)) {
                draw(run);
            }
        }
        catch (e) {
            if (!stale(mine)) {
                stopped(facts, e);
            }
        }
    };
    await read();
    if (stale(mine)) {
        return;
    }
    const controller = new AbortController();
    stopCurrent = () => controller.abort();
    const lines = logView(log, MAX_LINES, null);
    try {
        await follow(runPath(id) + "/log?follow=true", controller.signal, (frame) => {
            let data;
            try {
                data = JSON.parse(frame.data);
            }
            catch {
                return;
            }
            if (frame.event === "line" && typeof data.text === "string") {
                lines.push((data.stream === undefined ? "" : words(data.stream) + " ") + lineText(data.text));
            }
            else if (frame.event === "result") {
                showEnd(data.state ?? "", { message: data.message ?? "" });
                void read();
            }
        });
        if (result.textContent === "Following the log.") {
            mount(result, "The log has ended.");
        }
    }
    catch (e) {
        if (!controller.signal.aborted) {
            mount(result, ...failureParts(e));
        }
    }
}
function scheduleStateWords(state) {
    switch (state) {
        case "active":
            return "Firings start runs.";
        case "paused":
            return "Firings do not happen, and are not made up afterwards.";
        case "waiting":
            return "The space has no active version: firings start nothing until it has one.";
        default:
            return "";
    }
}
const LOOK_FIRST = "Look at what is there before you prepare it again.";
function reviewWords(review) {
    switch (review.state) {
        case "done":
            return "The change was made.";
        case "begun":
            return "The Hub took the change and is making it. It was not refused.";
        case "failed": {
            const { error, changes_made: made, changes_total: total } = review;
            const code = error ? " (" + visible(cut(error, 60)) + ")" : "";
            const counts = typeof made === "number" && typeof total === "number" ? String(made) + " of " + String(total) + " changes were made." : "";
            if (made !== 0 && (error === "deploy.interrupted" || error === "storage.database_unavailable" || (counts === "" && typeof total === "number"))) {
                return `The Hub or its database stopped while it made the change${code}. ${counts === "" ? "Nobody knows whether it was made." : "At least " + counts} ${LOOK_FIRST}`;
            }
            return made ? `The Hub made a part of the change and then stopped${code}. ${counts} ${LOOK_FIRST}` : `The change was refused${code}. ${counts}`.trim();
        }
        case "expired":
            return "The review ran out before it was agreed to. Nothing changed.";
        case "running":
            return "The Hub is making the change. If this stays, the Hub stopped before it ended. " + LOOK_FIRST;
        case "waiting":
            return "The review is still waiting on the Hub's page. Nothing changed yet.";
        default:
            return "The Hub did not say how the review ended.";
    }
}
function begunChange(id) {
    const said = h("div", null, "The space is being brought to the change. ");
    const look = on(h("button", { type: "button", class: "btn s" }, "See how it stands"), {
        click: () => {
            void (async () => {
                try {
                    const { state, error, note } = await call("/api/v1/changes/" + encodeURIComponent(id));
                    const words = new Map([
                        ["queued", "It waits for another change of the space. "],
                        ["starting", "The new instances are starting. "],
                        ["succeeded", "It is done: the space runs with the change. "],
                        ["failed", "It did not work. "],
                    ]);
                    const { line, whole } = messageParts(error?.message ?? note ?? "");
                    mount(said, words.get(state) ?? "The Hub did not say how it stands. ", line, " ", whole);
                    look.hidden = state === "succeeded" || state === "failed";
                }
                catch (e) {
                    mount(said, ...failureParts(e), " ");
                }
            })();
        },
    });
    return h("div", { "aria-live": "polite" }, said, look);
}
async function showReviewOutcome(id, mine) {
    const place = document.getElementById("note");
    if (place === null) {
        return;
    }
    try {
        const review = await call("/api/v1/reviews/" + encodeURIComponent(id));
        if (stale(mine)) {
            return;
        }
        mount(place, h("p", { class: "note" }, reviewWords(review)), review.note ? h("p", { class: "warn" }, visible(cut(review.note, 400))) : null, ...(review.change_ids ?? []).map(begunChange));
    }
    catch (e) {
        if (stale(mine)) {
            return;
        }
        mount(place, failed(e));
    }
    focusNode(place);
}
async function reviewChange(space, change, at, message, changed) {
    try {
        const review = await send("/api/v1/reviews", {
            space,
            changes: [change],
            return_to: "/",
        });
        if (typeof review.id !== "string" || typeof review.page !== "string" || !goToReview(review.id, review.page, at)) {
            mount(message, "The Hub's answer was not a review the dashboard can send you to.");
        }
    }
    catch (e) {
        if (changed !== undefined && e.code === "conflict.revision") {
            changed();
            return;
        }
        mount(message, ...failureParts(e));
    }
}
async function scheduleTab(mine, body, space, name) {
    const path = "/api/v1/spaces/" + encodeURIComponent(name) + "/schedule";
    const at = route("spaces", name, "schedule");
    const holder = h("div", null);
    const message = h("p", { "aria-live": "polite" });
    mount(body, h("h2", null, "Schedule"), holder, message);
    mount(holder, h("p", { "aria-busy": "true" }, "Loading."));
    const edits = can(space, "space.schedule.edit");
    const form = edits ? scheduleForm(name, at, message) : null;
    const draw = (data) => {
        if (data === null) {
            mount(holder, emptyState("No schedule is set.", ...(edits ? ["Set one here, or with ", command("openseat schedule"), "."] : [])), form);
            return;
        }
        mount(holder, h("dl", null, h("dt", null, "Schedule"), h("dd", null, h("code", null, visible(cut(data.schedule, 100)))), h("dt", null, "Time zone"), h("dd", null, bdi(data.timezone)), h("dt", null, "Missed firings"), h("dd", null, data.missed === "run_once" ? "The newest runs, once" : "None of them runs"), ...(edits && data.state !== "waiting" ? [] : fact("State", h("span", null, stateMark(data.state), " ", scheduleStateWords(data.state)))), h("dt", null, "Next firings"), h("dd", null, data.next.length === 0 ? "None" : h("ul", null, ...data.next.map((t) => h("li", null, visible(cut(t, 40)))))), h("dt", null, "Last firing"), h("dd", null, data.last === null
            ? "None yet"
            : h("span", null, visible(cut(data.last.scheduled_for, 40)), " ", runLink(space, name, data.last.run_id, "Open its run")))), edits
            ? scheduleState("The schedule", "schedule-state", data.state, path, "", message, async (answer) => draw(answer))
            : null, edits
            ? h("div", { class: "actions" }, on(h("button", { type: "button" }, "Clear the schedule"), {
                click: () => {
                    void reviewChange(name, { kind: "schedule_clear" }, at, message);
                },
            }))
            : null, form);
    };
    try {
        const data = await call(path);
        if (!stale(mine)) {
            draw(data);
        }
    }
    catch (e) {
        if (stale(mine)) {
            return;
        }
        if (e.code === "schedule.not_set") {
            draw(null);
        }
        else {
            stopped(holder, e);
        }
    }
}
function scheduleState(what, id, state, path, query, message, done) {
    const small = query !== "";
    return stateControl(what, id, ["active", "paused"].map((s) => [s, s === "active" ? "Active" : "Paused", small ? "" : scheduleStateWords(s)]), state === "paused" ? state : "active", async (value) => {
        const pause = value === "paused";
        try {
            const answer = await send(path + (pause ? "/pause" : "/resume") + query, null);
            mount(message, what + (pause ? " is paused." : " is active."));
            await done(answer);
        }
        catch (e) {
            mount(message, ...failureParts(e));
        }
    }, small);
}
function scheduleForm(name, at, message) {
    const fields = h("input", { type: "text", id: "schedule-fields", placeholder: "0 7 * * 1-5", "aria-label": "Schedule, five fields" });
    const zone = h("input", { type: "text", id: "schedule-zone", placeholder: "UTC", "aria-label": "Time zone" });
    const missed = h("input", { type: "checkbox", id: "schedule-missed" });
    const review = on(h("button", { type: "button" }, "Review the change"), {
        click: () => {
            const text = fields.value.trim();
            if (text === "") {
                mount(message, "Give the five fields of the schedule.");
                return;
            }
            const change = { kind: "schedule_set", schedule: text };
            const where = zone.value.trim();
            if (where !== "") {
                change.timezone = where;
            }
            if (missed.checked) {
                change.missed = "run_once";
            }
            void reviewChange(name, change, at, message);
        },
    });
    return h("details", null, h("summary", null, "Set a schedule"), h("p", null, "A schedule set here lasts until the next deployment, which takes the schedule from the project file. You agree to the change on a page of the Hub."), h("div", { class: "field" }, h("label", null, "Five fields: minute, hour, day of the month, month, day of the week ", fields)), h("div", { class: "field" }, h("label", null, "Time zone, empty for UTC ", zone)), h("div", { class: "field" }, h("label", null, missed, " If firings are missed, run the newest once")), h("p", null, review));
}
function runLink(space, name, id, text) {
    return can(space, "space.runs.read") ? link(route("spaces", name, "runs", id), text) : text;
}
async function paramsTab(mine, body, space, name) {
    const base = "/api/v1/spaces/" + encodeURIComponent(name);
    const declared = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    const variants = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    const message = h("p", { "aria-live": "polite" });
    mount(body, h("h2", null, "Parameters"), declared, h("h2", null, "Variants"), message, variants, h("p", null, "The parameters a document declares and its variants are written in the project file (", h("code", null, "[params]"), " and ", h("code", null, "[variants.<name>]"), ") and change with a deployment: edit the file, then run ", h("code", null, "openseat deploy"), ". Values for one run are given when you start it, on the Runs screen."));
    const drawParams = async () => {
        if (!can(space, "space.settings.read")) {
            mount(declared, h("p", null, notLet("read the parameters it declares")));
            return;
        }
        try {
            const answer = await call(base + "/params");
            if (stale(mine)) {
                return;
            }
            const keys = Object.keys(answer).sort();
            mount(declared, keys.length === 0
                ? emptyState("The active version declares no parameters.", "Declare them in the project file under ", command("[params]"), ", then deploy again.")
                : table(["Name", "Type", "Default", "Choices"], keys.map((key) => {
                    const decl = answer[key];
                    return [
                        bdi(key),
                        words(decl?.type ?? ""),
                        h("code", null, valueText(decl?.default)),
                        decl?.choices ? decl.choices.map((c) => valueText(c)).join(", ") : "",
                    ];
                })));
        }
        catch (e) {
            if (!stale(mine)) {
                stopped(declared, e);
            }
        }
    };
    const changes = can(space, "space.schedule.edit");
    const drawVariants = async () => {
        try {
            const answer = await call(base + "/variants");
            if (stale(mine)) {
                return;
            }
            mount(variants, answer.length === 0
                ? emptyState("This space has no variants.", "Declare them in the project file under ", command("[variants.<name>]"), ", then deploy again.")
                : table(["Name", "Values", "Schedule", "Serves", "Address", "Action"], answer.map((v) => [
                    bdi(v.name),
                    valuesText(v.params),
                    v.schedule === null
                        ? "None"
                        : h("div", null, h("code", null, visible(cut(v.schedule.schedule, 100))), " (", bdi(v.schedule.timezone), ") ", changes && v.schedule.state !== "waiting" ? null : stateMark(v.schedule.state), changes
                            ? scheduleState("The schedule of the variant " + visible(cut(v.name, 60)), "variant-state-" + v.name, v.schedule.state, base + "/schedule", "?variant=" + encodeURIComponent(v.name), message, drawVariants)
                            : null),
                    v.output === null
                        ? "No output yet"
                        : h("span", null, "Version " + String(v.output.version) + ", ", runLink(space, name, v.output.run_id, "run"), ", " + when(v.output.published_at)),
                    addressLink(v.address),
                    can(space, "space.runs.start")
                        ? on(h("button", { type: "button", "aria-label": "Render now: the variant " + visible(cut(v.name, 60)) }, "Render now"), {
                            click: () => void startRun(name, { variant: v.name }, message),
                        })
                        : "",
                ])));
        }
        catch (e) {
            if (!stale(mine)) {
                stopped(variants, e);
            }
        }
    };
    await Promise.all([drawParams(), drawVariants()]);
}
function valuesText(values) {
    const keys = Object.keys(values).sort();
    return keys.length === 0 ? "None" : keys.map((k) => visible(cut(k, 60)) + " = " + valueText(values[k])).join(", ");
}
function kindWords(kind) {
    switch (kind) {
        case "generated":
            return "Made from the name";
        case "alias":
            return "Alias";
        case "domain":
            return "Custom domain";
        default:
            return words(kind);
    }
}
async function addressesTab(mine, body, space, name) {
    const at = route("spaces", name, "addresses");
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    const message = h("p", { "aria-live": "polite" });
    mount(body, h("h2", null, "Addresses"), holder, message);
    try {
        const rows = await call("/api/v1/spaces/" + encodeURIComponent(name) + "/addresses");
        if (stale(mine)) {
            return;
        }
        const change = can(space, "space.addresses.manage");
        mount(holder, rows.length === 0
            ? emptyState("The space has no address.", ...(change ? ["Add one here, or with ", command("openseat addresses add"), "."] : []))
            : table(["Address", "Kind", "Names the space", "Certificate", "Link", "Action"], rows.map((a) => [
                bdi(a.value),
                kindWords(a.kind),
                a.primary ? "Yes" : "",
                a.kind === "domain" ? (a.certificate === true ? "Served" : "Not served: no certificate covers it") : "",
                addressLink(a.url),
                change ? addressActions(name, at, a, message) : "",
            ])), change && rows.length > 1
            ? stateControl("The address that names the space", "address-primary", rows.map((a) => [a.value, visible(cut(a.value, 60)), ""]), rows.find((a) => a.primary)?.value ?? "", (value) => reviewChange(name, { kind: "address_primary", value }, at, message))
            : null, change ? addressForm(name, at, message) : h("p", null, notLet("change its addresses")));
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
function addressActions(name, at, address, message) {
    const label = visible(cut(address.value, 60));
    const buttons = [];
    if (address.kind === "alias" || address.kind === "domain") {
        buttons.push(on(h("button", { type: "button", "aria-label": "Take off the space: " + label }, "Take off"), {
            click: () => {
                void reviewChange(name, { kind: "address_remove", value: address.value }, at, message);
            },
        }));
    }
    return h("div", { class: "actions" }, ...buttons);
}
function addressForm(name, at, message) {
    const alias = h("input", { type: "text", id: "address-alias", placeholder: "sales-report", "aria-label": "Alias" });
    const domain = h("input", { type: "text", id: "address-domain", placeholder: "reports.example.com", "aria-label": "Custom domain" });
    const ask = (input, domainKind) => {
        const value = input.value.trim();
        if (value === "") {
            mount(message, domainKind ? "Give the domain." : "Give the alias.");
            return;
        }
        const change = { kind: "address_add", value };
        if (domainKind) {
            change.domain = true;
        }
        void reviewChange(name, change, at, message);
    };
    return h("details", null, h("summary", null, "Add an address"), h("p", null, "Every change of an address is agreed to on a page of the Hub, with your password and the name of the space typed."), h("div", { class: "field" }, h("label", null, "An alias: a name of letters, digits and dashes ", alias)), h("p", null, on(h("button", { type: "button" }, "Review adding the alias"), { click: () => ask(alias, false) })), h("div", { class: "field" }, h("label", null, "A custom domain ", domain)), h("p", null, on(h("button", { type: "button" }, "Review adding the domain"), { click: () => ask(domain, true) })));
}
function stopWords(reason) {
    switch (reason) {
        case "owner_lost_access":
            return "the person who set it up is disabled or can no longer deploy to the space";
        case "connection_missing":
            return "the person who set it up has no working connection to the integration";
        case "owner_inactive":
            return "the person who set it up has not signed in for longer than the Hub allows";
        case "superseded":
            return "a person rolled the space back or deployed a bundle";
        case "unfollowed":
            return "a person turned it off";
        default:
            return words(reason);
    }
}
async function sourceTab(mine, body, space, name) {
    const path = "/api/v1/spaces/" + encodeURIComponent(name) + "/source";
    const at = route("spaces", name, "source");
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    const message = h("p", { "aria-live": "polite" });
    mount(body, h("h2", null, "Git source"), holder, message);
    const change = can(space, "space.deploy");
    const form = change ? sourceForm(name, at, message) : null;
    try {
        const data = await call(path);
        if (stale(mine)) {
            return;
        }
        mount(holder, h("dl", null, h("dt", null, "Integration"), h("dd", null, bdi(data.integration)), h("dt", null, "Repository"), h("dd", null, bdi(data.repository)), h("dt", null, "Ref"), h("dd", null, bdi(data.ref)), h("dt", null, "Directory"), h("dd", null, bdi(data.path)), h("dt", null, "Set by"), h("dd", null, bdi(data.set_by), " ", when(data.set_at)), ...(change ? [] : fact("Following", data.follow ? "On. " + FOLLOWS + " with the account of the person who set it." : "Off")), ...(data.follow || !data.stopped_reason ? [] : fact("Following stopped because", stopWords(data.stopped_reason))), h("dt", null, "Last tried"), h("dd", null, data.tried_commit
            ? visible(cut(data.tried_commit, 12)) +
                ", " +
                String(data.tries ?? 0) +
                " time" +
                (data.tries === 1 ? "" : "s") +
                (data.tried_given_up ? "; following will not try it again" : "")
            : "Nothing yet")), change ? followControl(name, at, data, message) : null, change
            ? h("div", { class: "actions" }, on(h("button", { type: "button" }, "Remove the source"), {
                click: () => {
                    void reviewChange(name, { kind: "source_clear" }, at, message);
                },
            }))
            : null, form);
    }
    catch (e) {
        if (stale(mine)) {
            return;
        }
        if (e.code === "source.not_set") {
            mount(holder, emptyState("The space has no Git source.", ...(form !== null ? ["Set one here, or with ", command("openseat source set"), "."] : [])), form);
        }
        else {
            stopped(holder, e);
        }
    }
}
const FOLLOWS = "The Hub deploys whenever the branch or tag moves,";
function followControl(name, at, data, message) {
    const { integration, repository, ref, path, follow } = data;
    return stateControl("Following the branch or tag", "source-following", [
        ["on", "On", FOLLOWS + (follow ? " with the account of the person who set it." : " with your account. This sets the source again, in your name.")],
        ["off", "Off", "Nothing is deployed by itself."],
    ], follow ? "on" : "off", (value) => reviewChange(name, value === "off" ? { kind: "source_unfollow" } : { kind: "source_set", integration, repository, ref, path, follow: true }, at, message));
}
function sourceForm(name, at, message) {
    const integration = h("input", { type: "text", id: "source-integration", placeholder: "github", "aria-label": "Integration" });
    const repository = h("input", { type: "text", id: "source-repository", placeholder: "acme/site", "aria-label": "Repository" });
    const ref = h("input", { type: "text", id: "source-ref", placeholder: "main", "aria-label": "Branch or tag" });
    const where = h("input", { type: "text", id: "source-path", placeholder: ".", "aria-label": "Directory" });
    const follow = h("input", { type: "checkbox", id: "source-follow" });
    const review = on(h("button", { type: "button" }, "Review the change"), {
        click: () => {
            const value = (el) => el.value.trim();
            if (value(integration) === "" || value(repository) === "" || value(ref) === "") {
                mount(message, "Give the integration, the repository and the branch or tag.");
                return;
            }
            const change = {
                kind: "source_set",
                integration: value(integration),
                repository: value(repository),
                ref: value(ref),
            };
            if (value(where) !== "") {
                change.path = value(where);
            }
            if (follow.checked) {
                change.follow = true;
            }
            void reviewChange(name, change, at, message);
        },
    });
    return h("details", null, h("summary", null, "Set the source"), h("p", null, "Setting a source is agreed to on a page of the Hub, with your password and the name of the space typed. You need a working connection to the integration (Account pages)."), h("div", { class: "field" }, h("label", null, "Integration ", integration)), h("div", { class: "field" }, h("label", null, "Repository ", repository)), h("div", { class: "field" }, h("label", null, "Branch or tag ", ref)), h("div", { class: "field" }, h("label", null, "Directory in the repository, empty for its root ", where)), h("div", { class: "field" }, h("label", null, follow, " Deploy whenever the branch or tag moves, with my account")), h("p", null, review));
}
function listText(list) {
    return list.length === 0 ? "Nobody" : list.map((r) => visible(cut(r, 100))).join(", ");
}
async function mailTab(mine, body, space, name) {
    const at = route("spaces", name, "mail");
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    const message = h("p", { "aria-live": "polite" });
    mount(body, h("h2", null, "Mail"), holder, message);
    try {
        const data = await call("/api/v1/spaces/" + encodeURIComponent(name) + "/mail");
        if (stale(mine)) {
            return;
        }
        mount(holder, h("dl", null, h("dt", null, "A run that succeeds is mailed to"), h("dd", null, listText(data.on_success)), h("dt", null, "A run that fails, times out or is lost is mailed to"), h("dd", null, listText(data.on_failure)), h("dt", null, "Set by"), h("dd", null, data.set_by === null ? "Nobody has set them" : bdi(data.set_by))), h("p", null, "A list holds owner, collaborators, viewers and addresses the Hub allows. A variant has settings of its own, which the command line shows and changes (", h("code", null, "openseat mail"), ")."), can(space, "space.notifications.manage") ? mailForm(name, at, data, message) : h("p", null, notLet("change its mail settings")));
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
function mailForm(name, at, data, message) {
    const success = h("input", { type: "text", id: "mail-success", value: data.on_success.join(", "), "aria-label": "Mailed when a run succeeds" });
    const failure = h("input", { type: "text", id: "mail-failure", value: data.on_failure.join(", "), "aria-label": "Mailed when a run fails" });
    const split = (el) => el.value
        .split(",")
        .map((part) => part.trim())
        .filter((part) => part !== "");
    const review = on(h("button", { type: "button" }, "Review the change"), {
        click: () => {
            void reviewChange(name, { kind: "mail_set", on_success: split(success), on_failure: split(failure) }, at, message);
        },
    });
    return h("details", null, h("summary", null, "Change the mail settings"), h("p", null, "Separate the entries with commas. Empty lists mail nobody. You agree to the change on a page of the Hub."), h("div", { class: "field" }, h("label", null, "Mailed when a run succeeds ", success)), h("div", { class: "field" }, h("label", null, "Mailed when a run fails ", failure)), h("p", null, review));
}
function suspendedWords(reason) {
    switch (reason) {
        case "owner_changed":
            return "the owner of the space changed. The new owner sets it again, which makes a new signing secret";
        default:
            return words(reason);
    }
}
function outcomeWords(outcome) {
    switch (outcome) {
        case "connect":
            return "no connection";
        case "timeout":
            return "no answer in time";
        case "tls":
            return "the secure connection was refused";
        case "address_refused":
            return "the address is refused by the Hub's rule for addresses";
        case "redirect":
            return "the receiver answered with a redirect, which is not followed";
        case "expired":
            return "given up after 24 hours";
        default:
            return visible(cut(outcome, 40));
    }
}
function count(n, one, many) {
    return String(n) + " " + (n === 1 ? one : many);
}
async function notificationsAreOff() {
    try {
        const meta = await call("/api/v1/meta");
        return !(meta.features ?? []).includes("notifications");
    }
    catch {
        return false;
    }
}
function commandBlock(lines) {
    return h("pre", { class: "log" }, h("code", null, lines.join("\n")));
}
function notifyCommands(name, set) {
    const space = visible(cut(name, 100));
    return h("div", null, h("p", null, set
        ? "Setting a new address, a new signing secret and a test delivery are done with the command line, because each shows a secret once, and the dashboard never sees one:"
        : "A notification is set with the command line, because it shows a signing secret once, and the dashboard never sees one:"), commandBlock(set
        ? [
            "openseat notify -s " + space + " --url <https address> --on failure",
            "openseat notify -s " + space + " --rotate-secret",
            "openseat notify -s " + space + " --test",
        ]
        : ["openseat notify -s " + space + " --url <https address> --on failure"]));
}
async function notifyTab(mine, body, space, name) {
    const path = "/api/v1/spaces/" + encodeURIComponent(name) + "/notify";
    const manages = can(space, "space.notifications.manage");
    const at = route("spaces", name, "notify");
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    const message = h("p", { "aria-live": "polite" });
    mount(body, h("h2", null, "Notifications"), holder, message);
    const [off, shown] = await Promise.all([
        notificationsAreOff(),
        call(path).then((data) => ({ data }), (e) => ({ error: e })),
    ]);
    if (stale(mine)) {
        return;
    }
    const offNote = off
        ? h("p", { class: "note" }, "Notifications are off on this Hub: the operator turns them on with ", h("code", null, "notifications.enabled"), ". Nothing is sent, and a notification cannot be set until then.")
        : null;
    if ("error" in shown) {
        if (shown.error.code === "notify.not_set") {
            mount(holder, offNote, emptyState("The space has no notification. When a run or a deployment of it ends, nobody is told.", ...(manages ? ["Set one with ", command("openseat notify"), "."] : [])), notifyCommands(name, false));
        }
        else {
            stopped(holder, shown.error);
        }
        return;
    }
    const data = shown.data;
    mount(holder, offNote, h("dl", null, h("dt", null, "Posts to"), h("dd", null, bdi(data.host), " (the address itself is never shown)"), h("dt", null, "Told when"), h("dd", null, data.on === "always" ? "A run or a deployment ends, whatever the outcome" : "A run or a deployment ends in failure"), h("dt", null, "State"), h("dd", null, data.suspended
        ? "Suspended: " + suspendedWords(data.suspended) + ". Nothing is sent meanwhile."
        : "Active"), h("dt", null, "Set by"), h("dd", null, data.set_by ? bdi(data.set_by) : "An account that is gone"), h("dt", null, "Last delivery"), h("dd", null, data.last_outcome
        ? outcomeWords(data.last_outcome) + (data.last_outcome_at ? ", " : "")
        : "Nothing yet", data.last_outcome && data.last_outcome_at ? when(data.last_outcome_at) : null), h("dt", null, "Given up"), h("dd", null, count(data.given_up, "notification", "notifications") + " (the receiver did not take them)"), h("dt", null, "Dropped"), h("dd", null, count(data.dropped, "notification", "notifications") + " (to make room for newer ones)")), manages
        ? h("div", { class: "actions" }, on(h("button", { type: "button" }, "Clear the notification"), {
            click: () => {
                void reviewChange(name, { kind: "notify_clear" }, at, message);
            },
        }))
        : h("p", null, notLet("clear its notification")), notifyCommands(name, true));
}
const SETTING_KEYS = [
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
function flattenSettings(prefix, value, out) {
    if (value !== null && typeof value === "object" && !Array.isArray(value)) {
        for (const [name, inner] of Object.entries(value)) {
            if (prefix === "" && name === "variants") {
                continue;
            }
            flattenSettings(prefix === "" ? name : prefix + "." + name, inner, out);
        }
    }
    else {
        out[prefix] = value;
    }
}
function nestedSetting(key, value) {
    const parts = key.split(".");
    const section = parts[0] ?? "";
    const rest = parts.slice(1);
    let inner = value;
    for (let i = rest.length - 1; i >= 0; i--) {
        inner = Object.fromEntries([[rest[i] ?? "", inner]]);
    }
    return Object.fromEntries([[section, inner]]);
}
function settingValue(kind, typed) {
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
async function settingsTab(mine, body, space, name) {
    const at = route("spaces", name, "settings");
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    const message = h("p", { "aria-live": "polite" });
    mount(body, h("h2", null, "Settings"), holder, message);
    try {
        const answer = await call("/api/v1/spaces/" + encodeURIComponent(name));
        if (stale(mine)) {
            return;
        }
        const set = {};
        flattenSettings("", answer.settings ?? {}, set);
        const known = SETTING_KEYS.map((k) => k.key);
        const env = Object.keys(set)
            .filter((k) => k.startsWith(ENV_PREFIX))
            .sort();
        const others = Object.keys(set)
            .filter((k) => !known.includes(k) && !k.startsWith(ENV_PREFIX))
            .sort();
        const change = can(space, "space.settings.edit");
        mount(holder, h("p", null, "What the space has set; a key that is not listed has its default. A change is agreed to on a page of the Hub; a setting marked with a star needs your password and the name of the space typed there."), table(["Setting", "Value now", "New value", "Action"], SETTING_KEYS.map((k) => settingRow(k, set[k.key], change, name, at, message))), h("h3", null, "Environment of the launch command"), env.length === 0
            ? emptyState("No variable is set for the launch command.", ...(change ? ["Set one with ", command("openseat settings set"), "."] : []))
            : table(["Variable", "Value", "Action"], env.map((key) => [
                h("code", null, visible(cut(key.slice(ENV_PREFIX.length), 100))),
                h("code", null, valueText(set[key])),
                change
                    ? h("div", { class: "actions" }, on(h("button", { type: "button", "aria-label": "Remove the variable " + visible(cut(key.slice(ENV_PREFIX.length), 100)) }, "Remove"), {
                        click: () => {
                            void reviewChange(name, { kind: "settings", unset: [key] }, at, message);
                        },
                    }))
                    : "",
            ])), change ? envForm(name, at, message) : null, others.length === 0
            ? null
            : h("p", null, "Also set, and changed with the command line: ", others.map((k) => visible(cut(k, 60)) + " = " + valueText(set[k])).join(", "), "."), h("p", null, "The launch command, the schedule of a job and the settings of its variants are changed with ", h("code", null, "openseat settings"), ", ", h("code", null, "openseat deploy"), " and the project file. ", answer.self_access === true ? "The space may read its own state over its Hub socket." : ""), change ? null : h("p", null, notLet("change the settings")));
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
function settingRow(k, now, change, name, at, message) {
    const label = visible(k.key);
    const shown = h("code", null, k.key + (k.strong ? " *" : ""));
    const state = now === undefined ? "" : k.kind === "flag" ? (now === true ? "On" : "Off") : valueText(now);
    const current = now === undefined ? "Default" : h("code", null, state);
    if (!change) {
        return [shown, current, "", ""];
    }
    const buttons = [];
    let input = null;
    if (k.kind === "flag" || k.kind === "pick") {
        const states = k.hint.split(" ").map((v) => [v, v, ""]);
        input = stateControl("Value of " + label, "set-" + k.key, now === undefined ? [["", "Default", ""], ...states] : states, state, (v) => reviewChange(name, { kind: "settings", settings: nestedSetting(k.key, k.kind === "flag" ? v === "On" : v) }, at, message), true);
    }
    else {
        const field = h("input", { type: "text", placeholder: k.hint, "aria-label": "New value of " + label });
        input = field;
        buttons.push(on(h("button", { type: "button", "aria-label": "Review the change to " + label }, "Review the change"), {
            click: () => {
                const made = settingValue(k.kind, field.value);
                if ("problem" in made) {
                    mount(message, label + ": " + made.problem);
                    return;
                }
                void reviewChange(name, { kind: "settings", settings: nestedSetting(k.key, made.value) }, at, message);
            },
        }));
    }
    if (now !== undefined) {
        buttons.push(on(h("button", { type: "button", "aria-label": "Return to default: " + label }, "Return to default"), {
            click: () => {
                void reviewChange(name, { kind: "settings", unset: [k.key] }, at, message);
            },
        }));
    }
    return [shown, current, input, h("div", { class: "actions" }, ...buttons)];
}
function envForm(name, at, message) {
    const variable = h("input", { type: "text", id: "env-name", placeholder: "REPORT_DIR", "aria-label": "Variable name" });
    const value = h("input", { type: "text", id: "env-value", "aria-label": "Variable value" });
    const review = on(h("button", { type: "button" }, "Review the change"), {
        click: () => {
            const key = variable.value.trim();
            if (!SETTING_NAME.test(key)) {
                mount(message, "Give a name of letters, digits and underscores.");
                return;
            }
            void reviewChange(name, { kind: "settings", settings: nestedSetting(ENV_PREFIX + key, value.value) }, at, message);
        },
    });
    return h("details", null, h("summary", null, "Set a variable"), h("p", null, "The process receives it as part of its environment. Do not put a secret here: a secret has its own part, and is never shown again. A change of the launch environment is agreed to with your password and the name of the space typed."), h("div", { class: "field" }, h("label", null, "Name ", variable)), h("div", { class: "field" }, h("label", null, "Value ", value)), h("p", null, review));
}
const SECRET_NAME = /^[A-Za-z_][A-Za-z0-9_]{0,127}$/;
async function secretsTab(mine, body, space, name) {
    const at = route("spaces", name, "secrets");
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    const message = h("p", { "aria-live": "polite" });
    mount(body, h("h2", null, "Secrets"), holder, message);
    try {
        const answer = await call("/api/v1/spaces/" + encodeURIComponent(name) + "/secrets");
        if (stale(mine)) {
            return;
        }
        const rows = itemsOf(answer);
        const provided = Array.isArray(answer) ? [] : (answer.provided_by_hub ?? []);
        const change = can(space, "space.secrets.edit");
        mount(holder, h("p", null, "A secret reaches the space's instances as an environment variable. Its value is never shown, here or anywhere: the names are all the Hub gives back."), rows.length === 0
            ? emptyState("The space has no secret.", ...(change ? ["Set one here, or with ", command("openseat secrets set"), "."] : []))
            : table(["Name", "Changed", "Action"], rows.map((s) => [
                h("code", null, visible(cut(s.name, 100))),
                when(s.updated_at),
                change
                    ? on(h("button", { type: "button", "aria-label": "Delete the secret " + visible(cut(s.name, 100)) }, "Delete"), {
                        click: () => {
                            void reviewChange(name, { kind: "secret_delete", name: s.name }, at, message);
                        },
                    })
                    : "",
            ])), ...provided.map((given) => h("p", { class: "provided" }, h("code", null, visible(cut(given, 100))), " is provided by the Hub")), change ? secretForm(name, at, message) : h("p", null, notLet("change the secrets")));
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
function secretForm(name, at, message) {
    const secret = h("input", { type: "text", id: "secret-name", autocomplete: "off", "data-1p-ignore": "true", "data-lpignore": "true", placeholder: "DATABASE_URL", "aria-label": "Name of the secret" });
    const value = h("input", { type: "password", id: "secret-value", autocomplete: "off", "data-1p-ignore": "true", "data-lpignore": "true", "aria-label": "Value of the secret" });
    const review = on(h("button", { type: "button" }, "Review the change"), {
        click: () => {
            const key = secret.value.trim();
            const typed = value.value;
            if (!SECRET_NAME.test(key)) {
                mount(message, "Give a name of letters, digits and underscores.");
                return;
            }
            if (typed === "") {
                mount(message, "Give the value of the secret.");
                return;
            }
            value.value = "";
            void reviewChange(name, { kind: "secret_set", name: key, value: typed }, at, message);
        },
    });
    return h("details", null, h("summary", null, "Set a secret"), h("p", null, "A secret that has this name is replaced. The change is agreed to on a page of the Hub, with your password and the name of the space typed; the value is sealed there and is never shown again."), h("div", { class: "field" }, h("label", null, "Name ", secret)), h("div", { class: "field" }, h("label", null, "Value ", value)), h("p", null, review));
}
const VISIBILITIES = [
    ["private", "Private", "Only people with a role in it."],
    ["all_users", "All users", "Everyone with an account on this Hub."],
    ["public", "Public", "Anyone, without signing in."],
];
function visibilityWords(visibility) {
    const found = VISIBILITIES.find(([key]) => key === visibility);
    return found === undefined ? words(visibility) : found[1] + ". " + found[2];
}
function sourcesOf(data) {
    const from = (source, rules) => rules.map((r) => ({ source, principal_kind: r.principal_kind, principal: r.principal, space_role: r.role }));
    return (data.sources ?? [
        ...from("rule", data.rules),
        ...from("bound_rule", data.galaxy_bound ?? []),
        ...(data.visibility === "private" ? [] : [{ source: "visibility", visibility: data.visibility, space_role: "viewer" }]),
    ]);
}
async function accessTab(mine, body, space, name, said = "") {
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
        const data = await call("/api/v1/spaces/" + encodeURIComponent(name) + "/access");
        let roles = [];
        let all = [];
        let unread = null;
        if (manages) {
            try {
                [roles, all] = await Promise.all([rolesOf("space"), catalogue()]);
            }
            catch (e) {
                unread = e;
            }
        }
        if (stale(mine)) {
            return;
        }
        const held = new Set(space.my_permissions);
        const lacks = (role) => lacking(role, held, all);
        const closed = data.visibility === "private";
        const sources = sourcesOf(data).filter((s) => sourceWords(s).length > 0);
        const fixed = roles.some((role) => role.name === "viewer" && lacks(role).length > 0);
        const shut = notLet(closed ? "open it to all users or the public" : "make it private");
        const ask = async (edit) => {
            const next = edit(data);
            if (typeof next === "string") {
                mount(message, next);
                return;
            }
            await reviewChange(name, { kind: "access", ...next, revision: data.revision }, at, message, () => {
                if (!stale(mine)) {
                    void accessTab(mine, body, space, name, "Somebody changed this space since the page was shown, so no review was prepared. The access is shown as it is now: look at it and choose again.");
                }
            });
        };
        mount(holder, manages
            ? stateControl("Who can open this space", "access-open", VISIBILITIES.map(([key, title, help]) => [key, title, help, fixed && (key === "private") !== closed ? shut : null]), data.visibility, (key) => ask((now) => ({ visibility: key, rules: now.rules })))
            : null, manages ? h("p", { class: "help" }, "You agree to the change on a page of the Hub.") : null, h("dl", null, ...(manages ? [] : fact("Who can open it", visibilityWords(data.visibility) + " " + notLet("change this"))), h("dt", null, "The owner"), h("dd", null, ownerOf(space), space.galaxy ? ". Its members have what their role in the galaxy gives in its spaces." : " has every role, with no rule.")), h("h3", null, "Who can use this space, and why"), space.galaxy && !space.my_galaxy_permissions?.[0] ? h("p", null, "Members of the galaxy can use it too. Who they are is shown to its members.") : null, sources.length === 0
            ? emptyState("No rule gives a user or a group a role.", ...(manages ? ["Give one here, or with ", command("openseat access grant"), "."] : []))
            : table(["Who", "Why", "Role", ...(manages ? ["Action"] : [])], sources.map((s, i) => [
                ...sourceWords(s),
                s.visibility === "public" ? "can only open it" : bdi(s.space_role ?? ""),
                ...(manages ? [s.principal === undefined ? "" : ruleActions("access-rule-" + String(i), s, roles, lacks, ask, message)] : []),
            ]), true), sources.length === 0 ? null : h("p", null, "What a user may do is also limited by their server role."), data.every_space_roles?.[0] ? h("p", null, "On this Hub, these server roles reach every space: ", bdi(data.every_space_roles.join(", ")), ".") : null, !manages
            ? null
            : unread === null
                ? ruleForm(roles, lacks, ask, message)
                : h("div", null, h("p", null, "No role can be given here now: the Hub's roles could not be read."), failed(unread)));
        if (said !== "") {
            mount(message, said);
            focusNode(message);
        }
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
function sourceWords(s) {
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
function sameRule(a, b) {
    return a.principal_kind === b.principal_kind && a.principal === b.principal;
}
function ruleActions(id, source, roles, lacks, ask, message) {
    const rule = { principal_kind: source.principal_kind ?? "", principal: source.principal ?? "", role: source.space_role ?? "" };
    const bound = source.source === "bound_rule";
    const label = visible(cut(rule.principal, 60));
    if (roles.some((role) => role.name === rule.role && lacks(role).length > 0)) {
        return h("span", { class: "help" }, "This role holds more than you do, so you cannot change the rule.");
    }
    const place = h("div", null);
    const open = () => {
        const shut = place.hasChildNodes();
        setAria(change, "aria-expanded", String(!shut));
        if (shut) {
            mount(place);
            return;
        }
        const picker = rolePicker(id, "The role of " + label, roles, rule.role, lacks);
        mount(place, picker.element, reviewButton("Review the role", "Review the role of " + label, picker, message, (role) => void ask((now) => ({
            visibility: now.visibility,
            rules: now.rules.map((r) => (sameRule(r, rule) ? { principal_kind: r.principal_kind, principal: r.principal, role } : r)),
        }))));
    };
    const change = on(h("button", { type: "button", "aria-label": "Change the role of " + label }, "Change the role"), { click: open });
    setAria(change, "aria-expanded", "false");
    return h("div", null, h("div", { class: "actions" }, roles.length === 0 || bound ? null : change, on(h("button", { type: "button", "aria-label": "Take away the rule of " + label }, "Take away"), {
        click: () => void ask((now) => bound
            ? { visibility: now.visibility, rules: now.rules, end_bound: [{ principal_kind: rule.principal_kind, principal: rule.principal }] }
            : { visibility: now.visibility, rules: now.rules.filter((r) => !sameRule(r, rule)) }),
    })), place);
}
function reviewButton(text, label, picker, message, give) {
    return on(h("button", { type: "button", "aria-label": label }, text), {
        click: () => {
            const role = picker.chosen();
            if (role === null) {
                mount(message, "Choose a role.");
            }
            else {
                give(role);
            }
        },
    });
}
function ruleForm(roles, lacks, ask, message) {
    const who = h("input", { type: "text", id: "access-who", placeholder: "bob", "aria-label": "User or group name" });
    const group = h("input", { type: "checkbox", id: "access-group" });
    const picker = rolePicker("access-role", "Role", roles, null, lacks);
    const give = (role) => {
        const principal = who.value.trim();
        if (principal === "") {
            mount(message, "Give the name of the user or the group.");
            return;
        }
        const rule = {
            principal_kind: group.checked ? "group" : "user",
            principal,
            role,
        };
        void ask((now) => now.galaxy_bound?.some((r) => sameRule(r, rule))
            ? "This user has a rule that counts while they are a member of the galaxy. Take that rule away first."
            : { visibility: now.visibility, rules: [...now.rules.filter((r) => !sameRule(r, rule)), rule] });
    };
    return h("details", null, h("summary", null, "Give a user or a group a role"), h("p", null, "The change is agreed to on a page of the Hub, with your password and the name of the space typed."), h("div", { class: "field" }, h("label", null, "Name ", who)), h("div", { class: "field" }, h("label", null, group, " It is a group")), picker.element, h("p", null, reviewButton("Review the rule", "Review the rule", picker, message, give)));
}
function accountWords(as) {
    switch (as) {
        case "viewer":
            return "Each viewer's own, for the viewers who agree";
        case "service":
            return "One shared account, the same for everyone";
        case "owner":
            return "The owner's, in the runs of this job";
        default:
            return words(as);
    }
}
function wayOf(space, kind) {
    if (!can(space, "space.deploy")) {
        return null;
    }
    if (kind === "service") {
        return may("server.integrations.manage") ? "service" : null;
    }
    const own = !space.galaxy && space.owner === signedInName;
    if (space.kind === "job") {
        return own ? "owner" : null;
    }
    return own || space.galaxy ? "viewer" : null;
}
async function integrationsTab(mine, body, space, name) {
    const at = route("spaces", name, "integrations");
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    const message = h("p", { "aria-live": "polite" });
    mount(body, h("h2", null, "Integrations"), h("p", null, "An integration lets the application of this space use an account at another service."), holder, message);
    try {
        const [attached, answer] = await Promise.all([
            call("/api/v1/spaces/" + encodeURIComponent(name) + "/integrations"),
            call("/api/v1/integrations"),
        ]);
        if (stale(mine)) {
            return;
        }
        const listed = itemsOf(answer);
        const own = can(space, "space.deploy") && (!!space.galaxy || space.owner === signedInName);
        const rows = listed.filter((i) => own || wayOf(space, i.kind) !== null || attached.some((a) => a.integration === i.name));
        mount(holder, rows.length === 0
            ? listed.length === 0
                ? emptyState("This Hub has no integration.", ...(may("server.integrations.manage") ? ["Add one in ", link(route("admin", "integrations"), "Administration, Integrations"), "."] : ["An administrator of the Hub adds them."]))
                : emptyState("No integration is connected to the space.")
            : table(["Integration", "Whose account it uses", "State", "Action"], rows.map((i) => integrationCells(space, name, i, attached.find((a) => a.integration === i.name), own, at, message)), true), own || wayOf(space, "service") !== null
            ? rows.length === 0 ? null : h("p", { class: "help" }, "You agree to each change on a page of the Hub, with your password and the name of the space typed.")
            : h("p", null, space.galaxy || space.owner === signedInName ? notLet("connect or disconnect an integration") : "Only the owner of the space connects or disconnects an integration."));
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
function integrationCells(space, name, i, now, own, at, message) {
    const way = wayOf(space, i.kind);
    const review = () => {
        const state = space.owner_approval?.current_state;
        if (now) {
            void reviewChange(name, { kind: "integration_detach", integration: i.name }, at, message);
        }
        else if (way === "owner" && typeof state !== "string") {
            mount(message, "The Hub did not say what state of the space you saw.");
        }
        else {
            void reviewChange(name, { kind: "integration_attach", integration: i.name, as: way, ...(way === "owner" ? { state } : {}) }, at, message);
        }
    };
    const job = space.kind === "job" && i.kind !== "service";
    const more = !job
        ? null
        : now
            ? now.as === "viewer" ? "A job has no viewer: its runs get no token this way." : null
            : way === null ? "A job has no viewer, so it can only use a shared account." : "Connecting it approves the state of the space that you see now.";
    const acts = way !== null || (now && own);
    const verb = now ? "Disconnect" : "Connect";
    return [
        h("span", null, h("span", { class: "nm" }, bdi(i.display_name)), h("span", { class: "mt" }, serviceName(i), " (", bdi(i.name), ")")),
        h("div", null, !now && job && way === null ? "None" : accountWords(now ? now.as : (way ?? (i.kind === "service" ? "service" : "viewer"))), more === null ? null : h("div", { class: "help" }, more)),
        h("span", null, h("span", { class: "state", "data-state": !!now && "active" }, now ? "Connected" : "Not connected"), now ? h("span", { class: "mt" }, "by ", now.attached_by === "" ? "an account that was removed" : bdi(now.attached_by), ", " + when(now.attached_at).slice(0, 10)) : null),
        acts
            ? h("div", { class: "actions" }, on(h("button", { type: "button", "aria-label": verb + " " + visible(cut(i.display_name, 60)) }, verb), { click: review }))
            : now || i.kind !== "service" ? "" : h("span", { class: "help" }, "An administrator of the Hub connects it."),
    ];
}
const NO_ROLE = {
    kind: "server",
    name: "No server role",
    description: "The group gives its members no server role.",
    permissions: [],
    locked: false,
    seeded: false,
    revision: 0,
};
let signedInName = "";
function freshSignInButton() {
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
async function adminReview(change, at, message, space) {
    try {
        const review = await send("/api/v1/reviews", {
            ...(space === undefined ? {} : { space }),
            changes: [change],
            return_to: "/",
        });
        if (typeof review.id !== "string" || typeof review.page !== "string" || !goToReview(review.id, review.page, at)) {
            mount(message, "The Hub's answer was not a review the dashboard can send you to.");
        }
    }
    catch (e) {
        mount(message, failed(e));
    }
}
async function serverRoles(id, now, ...first) {
    const [roles, all] = await Promise.all([rolesOf("server"), catalogue()]);
    return rolePicker(id, "Server role", [...first, ...roles], now, (role) => lacking(role, mine, all));
}
function roleButton(label, name, now, pick, change, place) {
    const title = label + " of " + visible(cut(name, 60));
    const open = async () => {
        try {
            const picker = await pick();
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
        }
        catch (e) {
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
const ADMIN_PARTS = [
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
function adminPart(name) {
    return ADMIN_PARTS.find(([key, , , perm]) => may(perm) && (!name || key === name));
}
async function adminScreen(mine, rest) {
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
async function pagedScreen(mine, body, title, part, form, drawn, at = route("admin", part)) {
    const place = { at, panel: h("div", null), message: h("p", { "aria-live": "polite" }) };
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    const more = h("button", { type: "button", hidden: true }, "Load more");
    mount(body, h("h2", null, title), place.panel, holder, more, place.message, form && form(place));
    const rows = [];
    let next = null;
    const page = async () => {
        try {
            const after = next === null ? "" : "&after=" + encodeURIComponent(next);
            const answer = await call("/api/v1/" + part + "?limit=50" + after);
            if (stale(mine)) {
                return;
            }
            rows.push(...answer.items);
            next = answer.next;
            mount(holder, drawn(rows, place));
            more.hidden = next === null;
        }
        catch (e) {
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
async function usersScreen(mine, body) {
    await pagedScreen(mine, body, "Users", "users", may("server.users.manage") ? createUserForm : null, (rows, place) => rows.length === 0 ? emptyState("There are no users.", "Create one here, or with ", command("openseat admin users create"), ".") : usersTable(rows, place));
}
function usersTable(rows, place) {
    const manage = may("server.users.manage");
    return table(["Name", "Email", "Role", "State", "Groups", ...(manage ? ["Actions"] : [])], rows.map((u, i) => [
        bdi(u.name),
        u.email === null ? "" : bdi(u.email),
        heldRoles(u),
        h("div", null, manage && u.name !== signedInName ? userState(u, String(i), place) : u.disabled ? "Disabled" : "Enabled", u.must_change_password && !u.disabled ? h("span", { class: "help" }, "Still has its one-time password") : null),
        u.groups.length === 0 ? "" : h("span", null, ...u.groups.map((g, i) => (i === 0 ? bdi(g) : h("span", null, ", ", bdi(g))))),
        ...(manage ? [userActions(u, place)] : []),
    ]));
}
function heldRoles(user) {
    const through = (user.roles ?? []).filter((r) => r.via.startsWith("group:"));
    return h("div", null, bdi(user.role), ...through.map((r) => h("div", { class: "help" }, bdi(r.name), " through ", bdi(r.via.slice(6)))));
}
function userState(user, row, place) {
    return stateControl("State of " + visible(cut(user.name, 60)), "user-state-" + row, [
        ["enabled", "Enabled", ""],
        ["disabled", "Disabled", ""],
    ], user.disabled ? "disabled" : "enabled", (state) => adminReview({ kind: state === "disabled" ? "user_disable" : "user_enable", name: user.name }, place.at, place.message), true);
}
function userActions(user, place) {
    if (user.name === signedInName) {
        return h("span", null, "Your account. Another administrator disables, demotes or deletes it.");
    }
    return h("div", { class: "actions" }, roleButton("Change the role", user.name, user.role, () => serverRoles("role", user.role), (role) => ({ kind: "user_role", name: user.name, role }), place), on(h("button", { type: "button", "aria-label": "Reset password " + visible(cut(user.name, 60)) }, "Reset password"), {
        click: () => void adminReview({ kind: "user_reset_password", name: user.name }, place.at, place.message),
    }));
}
function createUserForm(place) {
    const name = h("input", { type: "text", id: "new-user-name", "aria-label": "Name of the new user" });
    const email = h("input", { type: "text", id: "new-user-email", "aria-label": "Email address of the new user, if any" });
    const roles = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    let picker = null;
    serverRoles("new-user-role", "viewer").then((made) => {
        picker = made;
        mount(roles, made.element);
    }, (e) => mount(roles, failed(e)));
    const create = on(h("button", { type: "button" }, "Review the new user"), {
        click: () => {
            const role = picker?.chosen();
            if (!role) {
                mount(place.message, "Choose a role for the new user.");
                return;
            }
            const given = email.value.trim();
            const change = {
                kind: "user_create",
                name: name.value.trim(),
                role,
            };
            if (given !== "") {
                change.email = given;
            }
            void adminReview(change, place.at, place.message);
        },
    });
    return h("details", null, h("summary", null, "Create a user"), h("p", null, "The Hub shows the new account's one-time password once, on the page where you agree to the change."), h("div", { class: "field" }, h("label", null, "Name ", name)), h("div", { class: "field" }, h("label", null, "Email address (optional) ", email)), roles, h("p", { class: "actions" }, create));
}
async function groupsScreen(mine, body) {
    const manage = may("server.groups.manage");
    await pagedScreen(mine, body, "Groups", "groups", manage ? createGroupForm : null, (rows, place) => rows.length === 0
        ? emptyState("There are no groups.", ...(manage ? ["Create one here, or with ", command("openseat admin groups create"), "."] : []))
        : groupsTable(rows, place));
}
function groupsTable(rows, place) {
    const manage = may("server.groups.manage");
    return table(["Name", "Server role", "Members", ...(manage ? ["Actions"] : [])], rows.map((g) => [
        bdi(g.name),
        g.role ? bdi(g.role) : "None",
        memberList(g, manage, place),
        ...(manage ? [groupActions(g, place)] : []),
    ]));
}
function memberList(group, manage, place) {
    if (group.members.length === 0) {
        return h("span", null, "No members");
    }
    return h("ul", null, ...group.members.map((m) => h("li", null, bdi(m), manage ? " " : null, manage
        ? on(h("button", { type: "button", "aria-label": "Remove " + visible(cut(m, 60)) + " from " + visible(cut(group.name, 60)) }, "Remove"), {
            click: () => {
                void adminReview({ kind: "group_members", name: group.name, remove: [m] }, place.at, place.message);
            },
        })
        : null)));
}
function groupActions(group, place) {
    const change = (role) => ({ kind: "group_role", name: group.name, role: role === NO_ROLE.name ? null : role });
    const add = h("input", { type: "text", "aria-label": "Users to add to " + visible(cut(group.name, 60)) });
    return h("span", null, roleButton("Change the server role", group.name, group.role ?? NO_ROLE.name, () => serverRoles("role", group.role ?? NO_ROLE.name, NO_ROLE), change, place), " ", h("label", null, "Add ", add), " ", on(h("button", { type: "button" }, "Add members"), {
        click: () => {
            const names = namesOf(add);
            if (names.length === 0) {
                mount(place.message, "Give the names of the users to add, separated by commas.");
                return;
            }
            void adminReview({ kind: "group_members", name: group.name, add: names }, place.at, place.message);
        },
    }), " ", on(h("button", { type: "button", "aria-label": "Delete " + visible(cut(group.name, 60)) }, "Delete"), {
        click: () => {
            void adminReview({ kind: "group_delete", name: group.name }, place.at, place.message);
        },
    }));
}
function namesOf(input) {
    return input.value
        .split(",")
        .map((part) => part.trim())
        .filter((part) => part !== "");
}
function createGroupForm(place) {
    const name = h("input", { type: "text", id: "new-group-name", "aria-label": "Name of the new group" });
    const members = h("input", { type: "text", id: "new-group-members", "aria-label": "Members of the new group" });
    return h("details", null, h("summary", null, "Create a group"), h("p", null, "Members are existing users, separated by commas. You agree to the change on a page of the Hub."), h("div", { class: "field" }, h("label", null, "Name ", name)), h("div", { class: "field" }, h("label", null, "Members ", members)), h("p", null, on(h("button", { type: "button" }, "Review the change"), {
        click: () => {
            void adminReview({ kind: "group_create", name: name.value.trim(), members: namesOf(members) }, place.at, place.message);
        },
    })));
}
const ROLES_AT = route("admin", "roles");
async function rolesScreen(mine, body, rest) {
    const kind = rest[0];
    const name = rest[1] ?? "";
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    mount(body, kind ? h("a", { href: ROLES_AT, class: "crumb" }, icon("back"), "All roles") : null, h("h2", null, kind ? bdi(name) : "Roles"), holder);
    try {
        const role = kind ? await call("/api/v1/roles" + route(kind, name).slice(1)) : null;
        const [server, space, galaxy, all] = await Promise.all([rolesOf("server"), rolesOf("space"), rolesOf("galaxy"), catalogue()]);
        if (!stale(mine)) {
            mount(holder, server[0]?.holders ? null : h("p", { class: "note" }, "Sign in again to see who holds each role. ", freshSignInButton()), ...(role
                ? rolePage(role, { server, space, galaxy }, all)
                : [rolesTable("Server roles", server), rolesTable("Space roles", space), hasGalaxies ? rolesTable("Galaxy roles", galaxy) : null, roleForm("space", null, space, all), roleForm("server", null, space, all), hasGalaxies ? roleForm("galaxy", null, space, all) : null]));
        }
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
function heldBy(held) {
    return [[held.users, "account"], [held.rules, "rule"], [held.groups, "group"], [held.members ?? 0, "member"], [held.tokens, "token"]].filter(([n]) => n > 0).map(([n, one]) => count(n, one, one + "s") + (one === "rule" ? " in " + count(held.spaces, "space", "spaces") : one === "member" ? " in " + count(held.galaxies ?? 0, "galaxy", "galaxies") : "")).join(", ") || "Nobody";
}
function rolesTable(title, rows) {
    const cells = rows.map((r) => [
        link(route("admin", "roles", r.kind, r.name), bdi(r.name)),
        bdi(r.description),
        r.seeded ? "Seeded" : "Yours",
        ...(r.holders ? [heldBy(r.holders)] : []),
    ]);
    return h("div", null, h("h3", null, title), table(["Name", "Description", "Origin", ...(rows[0]?.holders ? ["Held by"] : [])], cells));
}
function rolePage(role, roles, all) {
    const fact = (name, value) => (value ? [h("dt", null, name), h("dd", null, bdi(value))] : []);
    const held = role.holders;
    const followers = role.followers ?? [];
    return [
        h("p", null, bdi(role.description)),
        h("dl", null, ...fact("Kind", role.kind), ...fact("Reach", role.reach === "*" ? "Everything" : role.reach), ...fact("Every-space role", role.reach && (role.every_space ?? "None")), ...fact("Role in every space of the galaxy", role.kind === "galaxy" && (role.space_role ?? "None")), ...fact("Held by", held && heldBy(held))),
        followers[0]
            ? h("div", null, h("h3", null, "Tokens that follow it"), h("ul", null, ...followers.map((t) => h("li", null, bdi(t.label), " of ", bdi(t.user))), held && held.tokens > followers.length ? h("li", null, `and ${held.tokens - followers.length} more`) : null))
            : null,
        ...(role.locked ? [h("p", null, "Everything; cannot be changed.")] : [permissionGroups(role.permissions, all), roleForm(role.kind, role, roles.space, all), roleForm(role.kind, null, roles.space, all, role)]),
        role.seeded ? null : deleteForm(role, roles),
    ];
}
function byClass(some, own = "", box) {
    return ["Read", "Change"].flatMap((title) => {
        const rows = some.filter((p) => p.class === title.toLowerCase()).map((p) => {
            const help = own + "help-" + p.name;
            return h("div", null, h(box ? "label" : "span", null, box?.(p.name, help), h("code", null, p.name)), h("p", { class: "help why", id: box ? help : false }, p.description, box && FIXED.get(p.name)));
        });
        return rows[0] ? [h("fieldset", null, h("legend", null, title), ...rows)] : [];
    });
}
function permissionGroups(names, all) {
    const groups = byClass(all.filter((p) => names.includes(p.name)));
    return groups[0] ? h("div", null, ...groups) : emptyState("The role has no permissions.");
}
const FIXED = new Map([["space.open", " Every space role holds it."], ["galaxy.open", " Every galaxy role holds it."], ["server.roles.manage", " Only the role admin holds it."]]);
function rolePart(title, same, fields, change) {
    const message = h("p", { "aria-live": "polite" });
    const ask = () => {
        const asked = change();
        if (typeof asked === "string") {
            mount(message, asked);
        }
        else {
            void adminReview(asked[0], asked[1], message, asked[2]);
        }
    };
    const review = on(h("button", { type: "button", "aria-label": "Review the change: " + title }, "Review the change"), { click: ask });
    return h("details", null, h("summary", null, title), h("p", null, "Or with ", same), ...fields, review, message);
}
function roleForm(kind, now, spaceRoles, all, from = now) {
    const own = from === now ? "" : "copy-";
    const name = control("Name", own + kind + "-role-name", "text", "Letters a to z, digits and -, at most 32.", now?.name);
    const description = control("Description", own + kind + "-role-description", "text", null, from?.description);
    const boxes = [];
    const box = (value, help) => {
        const input = h("input", { type: "checkbox", id: own + "role-" + value, value, checked: (from?.permissions ?? ["space.open", "galaxy.open"]).includes(value), disabled: FIXED.has(value), "aria-describedby": help });
        boxes.push(input);
        return input;
    };
    const asChoices = (roles) => roles.map((r) => [r.name, r.name, visible(r.description)]);
    const wide = {};
    const change = () => {
        const form = {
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
        ...byClass(all.filter((p) => p.kind === kind && (hasGalaxies || !p.name.startsWith("server.galaxies.") || from?.permissions.includes(p.name))), own, box),
    ];
    if (kind === "server") {
        wide.reach = from?.reach ?? "viewer";
        wide.every_space = from?.every_space ?? null;
        const reads = new Set(all.filter((p) => p.class === "read").map((p) => p.name));
        const everywhere = spaceRoles.filter((r) => r.name === wide.every_space || !lacking(r, reads, all)[0]);
        fields.push(choices("Reach: the most an account may hold in a space", own + "role-reach", [["*", "Everything", ""], ...asChoices(spaceRoles)], wide.reach, (value) => (wide.reach = value)), choices("Every-space role", own + "role-every", [["", "None", ""], ...asChoices(everywhere)], wide.every_space ?? "", (value) => (wide.every_space = value || null)));
    }
    if (kind === "galaxy") {
        wide.space_role = from?.space_role ?? null;
        fields.push(choices("Role in every space of the galaxy", own + "role-gives", [["", "None", "Its holders have in a space only what the space itself gives them."], ...asChoices(spaceRoles)], wide.space_role ?? "", (value) => (wide.space_role = value || null)));
    }
    return rolePart(now ? "Edit" : from ? "Copy" : `Create a ${kind} role`, now ? command("openseat admin roles edit") : command("openseat admin roles create"), fields, change);
}
function roleUpdate(now, form) {
    return Object.fromEntries(Object.entries(form).filter(([key, value]) => String(value ?? "") !== String(now[key] ?? "")));
}
function deleteForm(role, roles) {
    if (role.kind === "space") {
        const naming = [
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
    const free = held && held.users + held.groups + held.rules + (held.members ?? 0) === 0;
    return rolePart("Delete", command("openseat admin roles delete"), [role.kind === "galaxy" ? null : h("p", null, "The tokens that follow it are revoked."), free ? null : move.element], () => [
        { kind: "role_delete", role_kind: role.kind, name: role.name, replace_with: move.chosen() },
        ROLES_AT,
    ]);
}
const GALAXIES_AT = route("galaxies");
const GALAXY_IS = "A galaxy is a group of spaces that belongs to a team instead of one person. Members share its spaces, and the spaces stay when somebody leaves.";
const GIB = 2 ** 30;
function within(galaxy, perm) {
    return galaxy.my_galaxy_permissions?.includes(perm) ?? false;
}
async function galaxiesScreen(mine) {
    const offers = h("div", { class: "gx", "aria-busy": "true" });
    const old = h("div", { "aria-busy": "true" });
    const body = h("div", { class: "gx" });
    mount(root(), h("h1", null, "Galaxies"), h("p", { class: "sub" }, GALAXY_IS), old, offers, body);
    await Promise.all([
        offersPart(mine, offers),
        oldSignIn(mine, old).finally(() => old.removeAttribute("aria-busy")),
        pagedScreen(mine, body, "Galaxies you may open", "galaxies", null, (rows) => rows.length === 0
            ? emptyState("You are in no galaxy.", ...(may("server.galaxies.create")
                ? ["Create one with ", command("openseat galaxy create"), "."]
                : ["Ask an owner of a galaxy to add you, or an administrator of the Hub to create one."]))
            : h("ul", { class: "card" }, ...rows.map(galaxyRow))),
    ]);
}
function galaxyRow(galaxy) {
    return h("li", { class: "row" }, tile(galaxy.title, galaxy.name), h("div", null, h("a", { href: route("galaxies", galaxy.name), class: "nm-link" }, h("span", { class: "nm" }, bdi(galaxy.title || galaxy.name))), h("span", { class: "mt" }, bdi(galaxy.name), " · " + count(galaxy.counts.spaces, "space", "spaces"))), h("div", { class: "h about" }, bdi(galaxy.description)));
}
async function oldSignIn(mine, place) {
    if (!may("server.galaxies.manage")) {
        return;
    }
    const roles = await rolesOf("server").catch(() => []);
    if (!stale(mine) && !roles[0]?.holders) {
        mount(place, h("p", { class: "note" }, "Galaxies you are not a member of are listed only for 15 minutes after you sign in. ", freshSignInButton()));
    }
}
async function offersPart(mine, place) {
    try {
        const offers = await call("/api/v1/offers");
        if (stale(mine) || offers.length === 0) {
            return;
        }
        const message = h("p", { "aria-live": "polite" });
        mount(place, h("h2", null, "Spaces offered to you"), h("p", null, "If you accept one, you own it, and the members of its galaxy lose what the galaxy gave them there."), h("ul", { class: "card" }, ...offers.map((offer) => offerRow(offer, message))), message);
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(place, e);
        }
    }
    finally {
        place.removeAttribute("aria-busy");
    }
}
function offerRow(offer, message) {
    const along = [
        count(offer.secret_count ?? 0, "secret", "secrets"),
        count(offer.attachment_count ?? 0, "integration", "integrations"),
        count(offer.rule_count ?? 0, "access rule", "access rules"),
        ...(offer.has_source ? ["a Git source"] : []),
    ];
    return h("li", { class: "li offer" }, h("div", { class: "x" }, h("span", { class: "nm" }, bdi(offer.space)), h("span", { class: "mt" }, "From the galaxy ", bdi(offer.galaxy), ", offered by ", bdi(offer.by_user), " until " + whenShort(offer.expires_at)), h("span", { class: "mt" }, "Comes with " + along.join(", ")), may("server.spaces.create")
        ? h("span", { class: "mt" }, "Or decline it with ", command("openseat spaces decline"))
        : h("span", { class: "mt" }, "Your role on this Hub does not let you own a space, so you cannot accept it.")), may("server.spaces.create")
        ? on(h("button", { type: "button", "aria-label": "Review accepting it: " + visible(cut(offer.space, 60)) }, "Review accepting it"), {
            click: () => void adminReview({ kind: "space_move", to: "me" }, GALAXIES_AT, message, offer.space),
        })
        : null);
}
const GALAXY_PARTS = [
    ["spaces", "Spaces", "galaxy.open"],
    ["members", "Members", "galaxy.open"],
    ["volumes", "Volumes", "galaxy.open"],
    ["events", "Events", "galaxy.events.read"],
];
async function galaxyScreen(mine, name, tab) {
    const view = root();
    const back = h("a", { href: GALAXIES_AT, class: "crumb" }, icon("back"), "All galaxies");
    const path = "galaxies/" + encodeURIComponent(name);
    mount(view, h("p", { "aria-busy": "true" }, "Loading."));
    let galaxy;
    try {
        galaxy = await call("/api/v1/" + path);
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(view, e, back, h("h1", null, "Galaxy"));
        }
        return;
    }
    if (stale(mine)) {
        return;
    }
    const parts = GALAXY_PARTS.filter(([, , perm]) => within(galaxy, perm));
    const [key, label] = parts.find(([part]) => part === tab) ?? ["spaces", "Spaces"];
    setTitle(label, name);
    const body = h("div", { id: "tab", class: "gx" });
    mount(view, back, h("div", { class: "top" }, h("div", { class: "head" }, tile(galaxy.title, name), h("div", null, h("h1", null, bdi(galaxy.title || name)), h("p", { class: "sub" }, galaxy.title ? h("span", { class: "m" }, bdi(name)) : null, galaxy.title && galaxy.description ? " · " : null, h("bdi", null, visible(galaxy.description)))))), h("nav", { "aria-label": "Parts of the galaxy" }, h("div", { class: "tabs" }, ...parts.map(([part, text]) => h("a", { href: part === "spaces" ? route("galaxies", name) : route("galaxies", name, part), "aria-current": part === key && "page" }, text)))), body);
    if (key === "members") {
        await galaxyMembers(mine, body, galaxy, path);
    }
    else if (key === "volumes") {
        await galaxyVolumes(mine, body, galaxy, path);
    }
    else if (key === "events") {
        await eventsScreen(mine, body, path + "/events", "Events", "What the Hub recorded of this galaxy, its members and its spaces.");
    }
    else {
        await galaxySpaces(mine, body, galaxy, path);
    }
}
async function galaxySpaces(mine, body, galaxy, path) {
    const at = route("galaxies", galaxy.name);
    const creates = within(galaxy, "galaxy.spaces.create");
    const gives = within(galaxy, "galaxy.spaces.transfer");
    const { spaces } = galaxy.counts;
    const made = h("div", { "aria-busy": gives && "true" });
    if (gives) {
        void offersMade(mine, made, path);
    }
    const forms = h("div", null, creates ? h("p", null, command("openseat deploy --galaxy"), " makes a new space in it.") : null, made, creates ? moveForm(galaxy.name, at) : null, may("server.galaxies.manage") ? limitsForm(galaxy, at) : null);
    await pagedScreen(mine, body, "Spaces", path + "/spaces", () => forms, (rows, place) => h("div", null, h("p", null, `The galaxy has ${spaces} of at most ${count(galaxy.bounds.max_spaces, "space", "spaces")}. You see those you may open.`), rows.length === 0
        ? emptyState(spaces === 0 ? "The galaxy has no spaces." : "You may open none of the galaxy's spaces.", spaces > 0 ? "Ask an owner of the galaxy for access." : creates ? "Make one with the command below, or move one of yours in." : "A member who may create spaces makes the first one.")
        :
            spacesList(rows, gives ? (space) => (can(space, "space.delete") ? offerButton(space.name, place) : null) : undefined)), at);
}
async function offersMade(mine, place, path) {
    try {
        const offers = await call("/api/v1/" + path + "/offers");
        if (!stale(mine) && offers.length > 0) {
            mount(place, h("h3", null, "Spaces offered to a person"), h("ul", { class: "card" }, ...offers.map((offer) => h("li", { class: "li offer" }, h("div", { class: "x" }, h("span", { class: "nm" }, bdi(offer.space)), h("span", { class: "mt" }, "Offered to ", bdi(offer.to_user), " by ", bdi(offer.by_user), " until " + whenShort(offer.expires_at)))))), h("p", null, command("openseat spaces withdraw"), " takes back an offer."));
        }
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(place, e);
        }
    }
    finally {
        place.removeAttribute("aria-busy");
    }
}
function panelButton(label, title, place, open, review = "Review the change") {
    const button = on(h("button", { type: "button", class: "btn s", "aria-label": title }, label), {
        click: () => {
            const { fields, ask } = open();
            const said = note("panel-note");
            const go = on(h("button", { type: "button", class: "p" }, review), {
                click: () => {
                    const asked = ask();
                    if (typeof asked === "string") {
                        mount(said, asked);
                    }
                    else {
                        void adminReview(asked[0], place.at, said, asked[1]);
                    }
                },
            });
            const close = on(h("button", { type: "button" }, "Close"), { click: () => closePanel(place.panel, button) });
            openPanel(place.panel, h("section", { class: "card panel", "aria-label": title }, h("h3", null, title), ...fields, h("p", { class: "actions" }, go, close), said));
        },
    });
    return button;
}
function offerButton(space, place) {
    return panelButton("Offer", "Offer " + visible(cut(space, 60)) + " to a person", place, () => {
        const to = control("User name", "offer-to", "text", "They have seven days to accept. Until then nothing changes. If they accept, they own the space, and the galaxy's members lose what the galaxy gave them there.");
        return {
            fields: [to.box],
            ask: () => {
                const account = valueOf(to.input);
                return account === "" ? "Give the name of the user." : [{ kind: "space_move", to: { account } }, space];
            },
        };
    }, "Review the offer");
}
function moveForm(galaxy, at) {
    const space = control("Name of the space", "move-space", "text", "A space that you own.");
    return rolePart("Move a space of yours into this galaxy", command("openseat spaces move"), [h("p", null, "The galaxy owns it from then on: its owners and admins may change it, give it away and delete it. You can still deploy to it while you are a member."), space.box], () => {
        const name = valueOf(space.input);
        return name === "" ? "Give the name of the space." : [{ kind: "space_move", to: { galaxy } }, at, name];
    });
}
function limitsForm(galaxy, at) {
    const { max_spaces, max_volumes, volume_quota } = galaxy.bounds;
    const fields = [
        ["max_spaces", 1, control("Spaces", "limit-spaces", "text", null, String(max_spaces))],
        ["max_volumes", 1, control("Volumes", "limit-volumes", "text", "Volumes are storage that spaces of the galaxy share.", String(max_volumes))],
        ["volume_quota", GIB, control("Total storage for all volumes, in GiB", "limit-quota", "text", null, String(volume_quota / GIB))],
    ];
    return rolePart("Change the limits", command("openseat admin galaxies bounds"), [h("p", null, "The most the galaxy may have. If you set a limit below what the galaxy already has, nothing is removed; it just cannot get more."), ...fields.map(([, , field]) => field.box)], () => {
        const changed = fields.filter(([, , { input }]) => input.value.trim() !== input.defaultValue);
        const bounds = Object.fromEntries(changed.map(([key, unit, { input }]) => [key, input.value.trim() === "" ? NaN : Math.round(Number(input.value) * unit)]));
        return changed.length === 0
            ? "Change one of the limits."
            : Object.values(bounds).some((n) => !Number.isSafeInteger(n) || n < 0)
                ? "A limit is a number, 0 or more."
                : [{ kind: "galaxy_bounds", galaxy: galaxy.name, bounds }, at];
    });
}
async function galaxyMembers(mine, body, galaxy, path) {
    const place = { at: route("galaxies", galaxy.name, "members"), panel: h("div", null), message: h("p", { "aria-live": "polite" }) };
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    mount(body, h("h2", null, "Members"), h("p", null, "The role of a member counts in every space of the galaxy, also in one that is made later. The role of a group is held by everyone in the group."), place.panel, holder, place.message);
    try {
        const [members, roles, all] = await Promise.all([call("/api/v1/" + path + "/members"), rolesOf("galaxy"), catalogue()]);
        if (stale(mine)) {
            return;
        }
        const held = new Set(galaxy.my_galaxy_permissions);
        const lacks = (role) => lacking(role, held, all);
        const gives = (role) => (role.locked ? Infinity : role.seeded ? role.permissions.length : 0);
        const worded = [...roles].sort((a, b) => gives(b) - gives(a) || (a.name < b.name ? -1 : 1)).map((role) => ({ ...role, description: `${role.description} ${role.space_role ? "In every space: the role " + role.space_role + "." : "No role in its spaces."}` }));
        const manages = within(galaxy, "galaxy.members.manage");
        const change = (member, role) => ({ kind: "galaxy_member", galaxy: galaxy.name, principal_kind: member.kind, principal: member.name, role });
        const actions = (member) => roles.some((role) => role.name === member.role && lacks(role).length > 0)
            ? h("span", { class: "help" }, "This role can do more than you can.")
            : h("div", { class: "actions" }, roleButton("Change the role", member.name, member.role, () => Promise.resolve(rolePicker("role", "Galaxy role", worded, member.role, lacks)), (role) => change(member, role), place), on(h("button", { type: "button", "aria-label": "Remove " + visible(cut(member.name, 60)) }, "Remove"), {
                click: () => void adminReview(change(member, null), place.at, place.message),
            }));
        mount(holder, members.length === 0
            ? emptyState("The galaxy has no members.", manages ? "Add one below." : "An administrator of the Hub names an owner.")
            : table(["Name", "Kind", "Role", ...(manages ? ["Actions"] : [])], members.map((m) => [h("span", { class: "nm" }, bdi(m.name)), words(m.kind), bdi(m.role), ...(manages ? [actions(m)] : [])]), true), ...(manages
            ? [memberForm(worded, lacks, change, place.at)]
            : [h("h3", null, "What each role gives"), h("dl", null, ...worded.flatMap((role) => fact(visible(role.name), bdi(role.description))))]));
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
function memberForm(roles, lacks, change, at) {
    const name = control("User or group name", "new-member-name", "text", null);
    const group = h("input", { type: "checkbox", id: "new-member-group" });
    const picker = rolePicker("new-member", "Role", roles, null, lacks);
    return rolePart("Add a member", command("openseat galaxy members add"), [name.box, h("div", { class: "field" }, h("label", null, group, "It is a group")), picker.element], () => {
        const role = picker.chosen();
        const who = valueOf(name.input);
        return who === "" ? "Give the name of the user or the group." : role === null ? "Choose a role." : [change({ kind: group.checked ? "group" : "user", name: who, role }, role), at];
    });
}
async function galaxyVolumes(mine, body, galaxy, path) {
    const place = { at: route("galaxies", galaxy.name, "volumes"), panel: h("div", null), message: h("p", null) };
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    mount(body, h("h2", null, "Volumes"), h("p", null, "A volume is storage that the spaces of the galaxy share. What is in it stays when a space is deployed again or deleted. Its storage limit is the most it may hold."), place.panel, holder);
    try {
        const manages = within(galaxy, "galaxy.volumes.manage");
        const [volumes, spaces] = await Promise.all([call("/api/v1/" + path + "/volumes"), manages ? spacesToConnect(path) : []]);
        if (stale(mine)) {
            return;
        }
        const { max_volumes, volume_quota } = galaxy.bounds;
        const { volumes: has, quota_used } = galaxy.counts;
        const work = { galaxy: galaxy.name, place, spaces, left: Math.max(0, volume_quota - quota_used) };
        const room = has < max_volumes && work.left > 0;
        mount(holder, h("p", null, `The galaxy has ${has} of at most ${count(max_volumes, "volume", "volumes")}. Their storage limits together take ${size(quota_used)} of ${size(volume_quota)}.`), ...(volumes.length === 0
            ? [emptyState("The galaxy has no volumes.", !room ? "An administrator of the Hub first gives the galaxy storage for them." : manages ? "Make one below." : "A member who may manage volumes makes the first one.")]
            : volumes.map((volume) => volumeCard(volume, manages || (volume.state === "deleting" && may("server.galaxies.manage")) ? work : null))), manages && volumes.length > 0 && spaces.length === 0 ? h("p", null, "The galaxy has no space whose settings you may change, so you can connect none.") : null, manages && room ? newVolumeForm(work, volumes[0]?.kind ?? "") : null, manages && !room && volumes.length > 0 ? h("p", null, "The galaxy may not have another volume: an administrator of the Hub sets its limits.") : null);
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
async function spacesToConnect(path) {
    const rows = [];
    let after = "";
    for (;;) {
        const page = await call("/api/v1/" + path + "/spaces?limit=100" + after);
        rows.push(...page.items);
        if (page.next === null) {
            return rows.filter((space) => can(space, "space.settings.edit"));
        }
        after = "&after=" + encodeURIComponent(page.next);
    }
}
function volumeFields(id, left, now) {
    const limit = control("Storage limit, in GiB", id + "-limit", "text", `The most it may hold. The galaxy can give it up to ${size(left)}.`, now && String(now.quota / GIB));
    const several = h("input", { type: "checkbox", id: id + "-writers", checked: now?.shared_writers ?? false, "aria-describedby": id + "-writers-help" });
    return {
        boxes: [
            limit.box,
            h("div", { class: "field" }, h("label", null, several, "Several spaces may write to it at once"), h("p", { class: "help", id: id + "-writers-help" }, "Their programs must then agree who writes what. Leave this off if a database is in it.")),
        ],
        read: () => {
            const quota = Math.round(Number(limit.input.value) * GIB);
            return Number.isSafeInteger(quota) && quota > 0 ? { quota, shared_writers: several.checked } : "The storage limit is a number of GiB, more than 0.";
        },
    };
}
function newVolumeForm(work, usual) {
    const name = control("Name", "new-volume-name", "text", "Letters a to z, digits and -.");
    const backend = control("Name of the Podman backend", "new-volume-backend", "text", "An administrator of the Hub knows it.");
    const { boxes, read } = volumeFields("new-volume", work.left);
    let kind = usual;
    const chosen = (value) => {
        kind = value;
        backend.box.hidden = value !== "podman";
    };
    chosen(usual);
    return rolePart("Make a volume", command("openseat galaxy volume create"), [
        name.box,
        ...boxes,
        choices("What runs the spaces that will use it", "new-volume-kind", [
            ["systemd", "systemd", "The spaces run on the Hub's own machines."],
            ["podman", "Podman", "The spaces run in containers."],
            ["process", "process", "For testing only: nothing separates the spaces."],
        ], usual, chosen),
        h("p", { class: "help" }, "Only spaces that run there can use the volume, and this does not change later. An administrator of the Hub knows which it is."),
        backend.box,
    ], () => {
        const [called, entry, limits] = [valueOf(name.input), valueOf(backend.input), read()];
        return called === ""
            ? "Give the volume a name."
            : typeof limits === "string"
                ? limits
                : kind === ""
                    ? "Choose what runs the spaces."
                    : kind === "podman" && entry === ""
                        ? "Give the name of the Podman backend."
                        : [{ kind: "volume_create", galaxy: work.galaxy, volume: { name: called, kind, ...(kind === "podman" ? { backend: entry } : {}), ...limits } }, work.place.at];
    });
}
const REPLACED = "The Hub replaces the running instances of the space, so its pages may stop for a moment. A run that is going keeps the volumes it has.";
function volumeButtons(volume, { galaxy, place, spaces, left }) {
    const shown = visible(cut(volume.name, 60));
    const of = { galaxy, volume: volume.name };
    if (volume.state === "deleting") {
        return [
            may("server.galaxies.manage")
                ? panelButton("Restore", "Restore " + shown, place, () => ({
                    fields: [h("p", null, "The volume comes back with its files. No space is connected to it then: connect them again.")],
                    ask: () => [{ kind: "volume_restore", ...of }],
                }))
                : null,
        ];
    }
    if (volume.state !== "ready" && volume.state !== "over_quota") {
        return [];
    }
    return [
        spaces.length === 0 ? null : panelButton("Connect to a space", "Connect to a space: " + shown, place, () => connectPanel(volume, of, spaces)),
        panelButton("Change the limit", "Change the limit of " + shown, place, () => {
            const { boxes, read } = volumeFields("volume", left + volume.quota, volume);
            return {
                fields: [h("p", null, `The limit may be lower than what the volume holds. The volume is then over its limit: ${volume.method === "hard" ? "every further write fails, " : ""}no other space can start to write to it, and as long as it is over, the limit can only be raised.`), ...boxes],
                ask: () => {
                    const now = read();
                    if (typeof now === "string") {
                        return now;
                    }
                    const update = {
                        ...(now.quota === volume.quota ? {} : { quota: now.quota }),
                        ...(now.shared_writers === volume.shared_writers ? {} : { shared_writers: now.shared_writers }),
                    };
                    return Object.keys(update).length === 0 ? "Change the limit, or who may write." : [{ kind: "volume_update", ...of, update }];
                },
            };
        }),
        volume.mounts.length > 0
            ? h("span", { class: "help" }, "To delete it, first disconnect it from every space.")
            : panelButton("Delete", "Delete " + shown, place, () => ({
                fields: [h("p", null, "No space can use it from then on. Its files are kept for 24 hours, unless your Hub is set to another time; this page then shows until when. Until that date an administrator of the Hub can bring it back. After it the files are removed for good.")],
                ask: () => [{ kind: "volume_delete", ...of }],
            })),
    ];
}
function connectPanel(volume, of, spaces) {
    const path = control("Folder in the space", "connect-path", "text", "Where the programs of the space find the volume. It begins with /mnt/.", "/mnt/" + volume.name);
    let space = "";
    let mode = "read";
    const uses = new Set(volume.mounts.map((m) => m.space));
    return {
        fields: [
            h("p", null, REPLACED),
            choices("Space", "connect-space", spaces.map(({ name }) => [name, visible(cut(name, 60)), uses.has(name) ? "It uses the volume now. The folder and the choice below replace the old ones." : ""]), "", (value) => {
                space = value;
            }),
            path.box,
            choices("What the space may do", "connect-mode", [
                ["read", "Only read the files", ""],
                ["write", "Read and write the files", volume.shared_writers ? "" : "Only one space at a time may write to this volume."],
            ], mode, (value) => {
                mode = value;
            }),
        ],
        ask: () => {
            const folder = valueOf(path.input);
            return space === "" ? "Choose a space." : folder === "" ? "Give the folder." : [{ kind: "volume_mount", ...of, mount: { path: folder, read_only: mode === "read" } }, space];
        },
    };
}
function disconnectButton(volume, space, { galaxy, place }) {
    return panelButton("Disconnect", "Disconnect " + visible(cut(space, 60)) + " from " + visible(cut(volume, 60)), place, () => ({
        fields: [h("p", null, "The space no longer finds the files. They stay in the volume. " + REPLACED)],
        ask: () => [{ kind: "volume_mount", galaxy, volume, mount: null }, space],
    }));
}
function volumeCard(volume, work) {
    const { state, used, unshared_files: unshared } = volume;
    const measured = volume.measured_at ? ", measured " + whenShort(volume.measured_at) : "";
    const over = state === "over_quota" || (used ?? 0) > volume.quota;
    const said = [
        state === "creating" ? "Its storage is being made." : null,
        state === "deleting" ? `It is deleted. Until ${whenShort(volume.delete_after)} an administrator of the Hub can bring it back; then its files are removed for good.` : null,
        state === "removing" ? "Its files are being removed." : null,
    ].filter((words) => words !== null);
    const warned = [
        ["problem", over ? (used === null ? "What it holds could not be measured, so it counts as over its limit." : "It holds more than its storage limit.") + " No other space can start to write to it." : null],
        ["warn", unshared ? count(unshared, "file", "files") + " in it cannot be used by the other spaces: the program that wrote them keeps them private." : null],
    ];
    return h("section", { class: "card panel volume", "aria-label": "Volume " + visible(volume.name) }, h("div", { class: "actions" }, h("h3", null, bdi(volume.name)), stateMark(state)), ...said.map((words) => h("p", null, words)), ...warned.map(([kind, words]) => (words === null ? null : h("p", { class: kind }, words))), h("dl", null, ...fact("In use", used === null ? (measured ? "Unknown" + measured : `Not measured yet; the limit is ${size(volume.quota)}`) : `${size(used)} of ${size(volume.quota)}${measured}`), ...fact("Storage limit", volume.method === "hard" ? "Enforced: a write above it fails." : volume.method === "measured" ? "Not enforced: the Hub only measures now and then, and a space can write more." : "Kept in a way this page does not know."), ...fact("Writers", volume.shared_writers ? "Several spaces at once" : "One space at a time"), ...fact("Backend", bdi(volume.kind + (volume.backend ? ", " + volume.backend : ""))), ...fact("Used by", volume.mounts.length === 0
        ? "No space uses it."
        : h("ul", null, ...volume.mounts.map((m) => h("li", null, bdi(m.space), " ", mountWords(m), work?.spaces.some(({ name }) => name === m.space) ? h("span", null, " ", disconnectButton(volume.name, m.space, work)) : null))))), work && h("div", { class: "actions" }, ...volumeButtons(volume, work)));
}
function size(bytes) {
    const units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let unit = 0;
    let n = bytes;
    for (; n >= 1024 && unit < 4; unit += 1) {
        n /= 1024;
    }
    return Math.round(n * 10) / 10 + " " + units.slice(unit)[0];
}
function givesNow({ entry, held, spaces, spaces_more: more }) {
    const places = more > 0 ? [...spaces, `${more} not named here`] : spaces;
    const what = held[0] === "*" ? "Everything you may do" : held.join(", ") || "Nothing now";
    return h("li", null, h("span", { class: "nm" }, bdi(entry)), h("p", { class: "help" }, visible(cut(what + (places[0] ? ". Spaces: " + places.join(", ") : ""), 9000))));
}
async function myTokens(after) {
    const { items, next } = await call("/api/v1/tokens?limit=200" + after);
    return next === null ? items : [...items, ...(await myTokens("&after=" + encodeURIComponent(next)))];
}
async function tokensScreen(mine) {
    const fill = (place, content) => {
        mount(place, h("p", { "aria-busy": "true" }, "Loading."));
        return content.then((made) => mount(place, made), (e) => stale(mine) || stopped(place, e));
    };
    const nowPart = ({ id, label }) => {
        const place = h("div", { "aria-live": "polite" });
        const summary = on(h("summary", { "aria-label": "What it can do now: " + visible(cut(label, 60)) }, "What it can do now"), {
            click: () => void (part.hasAttribute("open") || fill(place, call("/api/v1/tokens/" + id).then(({ gives }) => h("ul", null, ...gives.map(givesNow))))),
        });
        const part = h("details", null, summary, place);
        return part;
    };
    const holder = h("div", null);
    mount(root(), h("h1", null, "Tokens"), holder, h("p", null, "Make and revoke tokens on the ", link(getHubOrigin() + "/auth/account", "account page"), " or with ", command("openseat tokens"), ". The dashboard's own token is not listed."));
    await fill(holder, myTokens("").then((tokens) => tokens[0]
        ? table(["Label", "Scope", "Last used", "Expires"], tokens.map((t) => [
            h("div", null, bdi(t.label), t.form === "connect" ? " (for Posit Connect)" : null),
            h("div", null, h("ul", null, ...(t.entries?.length ? t.entries : t.scopes).map((entry) => h("li", null, bdi(entry)))), nowPart(t)),
            whenShort(t.last_used_at) || "Never",
            whenShort(t.expires_at),
        ]))
        : emptyState("You have no API tokens.")));
}
const SERVICES = [
    ["github", "GitHub", "GitHub.com, as an OAuth App.", "At GitHub: Settings, Developer settings, OAuth Apps, New OAuth App. Enter it as the authorization callback URL."],
    ["gitlab", "GitLab (GitLab.com or your own)", "Users connect their GitLab account.", "At GitLab: Preferences or Admin, Applications. Enter it as the redirect URI."],
    ["oauth2", "Another OAuth 2 or OpenID Connect service", "Its addresses are typed, or read from the service.", "In the service's client or application settings, enter it as the redirect address."],
];
const NAME_RULE = /^[a-z][a-z0-9-]{0,39}$/;
function nameProblem(name) {
    if (name === "") {
        return "Give the integration a name.";
    }
    if (!NAME_RULE.test(name) || name.endsWith("-")) {
        return "Use lower-case letters, digits and -, beginning with a letter, at most 40.";
    }
    return null;
}
function scopesOf(input) {
    return input.value
        .split(/[\s,]+/)
        .filter((part) => part !== "");
}
function valueOf(input) {
    return input.value.trim();
}
function control(label, id, kind, help, value = "") {
    const attrs = {
        type: kind,
        id,
        value,
        autocomplete: kind === "password" ? "new-password" : "off",
        "data-1p-ignore": true,
        "data-lpignore": true,
        ...(help === null ? {} : { "aria-describedby": id + "-help" }),
    };
    const input = h("input", attrs);
    const err = h("p", { class: "err", id: id + "-err", hidden: true });
    const box = h("div", { class: "field" }, h("label", null, h("span", null, label), input), help === null ? null : h("p", { class: "help", id: id + "-help" }, help), err);
    return { box, input, err, id, help };
}
function flag(c, text) {
    const help = c.help === null ? "" : c.id + "-help ";
    if (text === null) {
        mount(c.err);
        c.err.hidden = true;
        setAria(c.input, "aria-invalid", null);
        setAria(c.input, "aria-describedby", c.help === null ? null : c.id + "-help");
        return;
    }
    mount(c.err, text);
    c.err.hidden = false;
    setAria(c.input, "aria-invalid", "true");
    setAria(c.input, "aria-describedby", help + c.id + "-err");
}
function httpsProblem(text) {
    try {
        const url = new URL(text);
        return url.protocol === "https:" && url.hostname !== "" ? null : "The address must begin with https://.";
    }
    catch {
        return "This is not an address. It must begin with https://.";
    }
}
function openPanel(host, panel) {
    mount(host, panel);
    const heading = panel.querySelector("h3");
    if (heading instanceof HTMLElement) {
        focusNode(heading);
    }
}
function closePanel(host, opener) {
    mount(host);
    opener.focus();
}
function redirectFor(name) {
    return getHubOrigin() + "/auth/integrations/" + (name === "" ? "<name>" : encodeURIComponent(name)) + "/callback";
}
function note(id) {
    return h("p", { "aria-live": "polite", id });
}
function copyField(label, id, value, message) {
    const input = h("input", { type: "text", id, value, readonly: true });
    const copy = on(h("button", { type: "button", "aria-label": "Copy " + label.toLowerCase() }, "Copy"), {
        click: () => {
            navigator.clipboard.writeText(input.value).then(() => mount(message, "Copied the " + label.toLowerCase() + "."), () => {
                input.focus();
                input.select();
                mount(message, "Copying was refused. The address is selected: press Ctrl+C.");
            });
        },
    });
    return [h("div", { class: "field" }, h("label", null, h("span", null, label), h("span", { class: "inline" }, input, copy))), input, copy];
}
async function integrationsScreen(mine, body) {
    const at = route("admin", "integrations");
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    const panel = h("div", { id: "integration-panel" });
    const add = on(h("button", { type: "button", class: "p" }, "Add an integration"), {
        click: () => openPanel(panel, addPanel(at, () => closePanel(panel, add))),
    });
    mount(body, h("h2", null, "Integrations"), h("p", null, "An integration lets people connect their account at another service, such as GitHub, GitLab or a company login. Every change is agreed to on a page of the Hub, which never shows the client secret."), h("p", { class: "actions" }, add), panel, holder);
    try {
        const answer = await call("/api/v1/integrations");
        if (stale(mine)) {
            return;
        }
        const rows = itemsOf(answer);
        mount(holder, rows.length === 0 ? emptyState("There are no integrations.", "Choose Add an integration above to register the first one.") : integrationsTable(rows, at, panel));
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
function serviceName(i) {
    if (i.template === "github") {
        return "GitHub";
    }
    const where = i.template === "gitlab" ? i.base_url : i.endpoints?.authorize_url;
    const host = where === undefined || httpsProblem(where) !== null ? "" : visible(cut(new URL(where).host, 80));
    return i.template === "gitlab" ? (host === "gitlab.com" || host === "" ? "GitLab" : "GitLab at " + host) : host === "" ? "OAuth 2 service" : "OAuth 2 service at " + host;
}
function whoseAccount(kind) {
    return kind === "service" ? "One shared account of the Hub" : "Each person's own account";
}
function integrationsTable(rows, at, panel) {
    const head = ["Name", "Service", "Whose account it uses"];
    const shown = rows.some((i) => i.connections !== undefined);
    return table(shown ? [...head, "Connections", "Action"] : [...head, "Action"], rows.map((i) => {
        const edit = on(h("button", { type: "button", "aria-label": "Edit " + visible(cut(i.name, 60)) }, "Edit"), {
            click: () => openPanel(panel, managePanel(i, at, () => closePanel(panel, edit))),
        });
        return [
            h("span", null, h("span", { class: "nm" }, bdi(i.display_name)), h("span", { class: "mt" }, bdi(i.name))),
            serviceName(i),
            whoseAccount(i.kind),
            ...(shown ? [i.connections === undefined ? "" : String(i.connections)] : []),
            edit,
        ];
    }));
}
function managePanel(i, at, close) {
    const copied = note("manage-copy-note");
    const message = note("manage-note");
    const removal = note("manage-delete-note");
    const [redirect] = copyField("Redirect address", "manage-redirect", i.redirect_uri, copied);
    const e = i.endpoints;
    const facts = [
        ["Address of the GitLab", i.base_url],
        ["Authorization address", e?.authorize_url],
        ["Token address", e?.token_url],
        ["User-info address", e?.userinfo_url],
        ["Revocation address", e?.revoke_url],
        ["Field holding the account id", e?.account_id_field],
        ["Field holding the account name", e?.account_name_field],
    ];
    const given = facts.flatMap(([k, v]) => (v === undefined ? [] : fact(k, bdi(v))));
    const display = control("Display name", "manage-display", "text", null, i.display_name);
    const scopes = control("Scopes", "manage-scopes", "text", "Separated by spaces. Changing them makes every user connect again.", i.scopes.join(" "));
    const secret = control("Replace the client secret", "manage-secret", "password", "Leave empty to keep the current one. The Hub seals the new one and never shows it.");
    const change = on(h("button", { type: "button", class: "p" }, "Review the change"), {
        click: () => {
            const update = {};
            if (valueOf(display.input) !== i.display_name) {
                update.display_name = valueOf(display.input);
            }
            const wanted = scopesOf(scopes.input);
            if (wanted.slice().sort().join(" ") !== i.scopes.slice().sort().join(" ")) {
                update.scopes = wanted;
            }
            if (secret.input.value !== "") {
                update.client_secret = secret.input.value;
            }
            if (Object.keys(update).length === 0) {
                mount(message, "Nothing is different from what the integration has.");
                return;
            }
            void adminReview({ kind: "integration_update", name: i.name, update }, at, message).then(() => {
                secret.input.value = "";
            });
        },
    });
    return h("section", { class: "card panel", "aria-label": "Edit " + visible(cut(i.name, 60)) }, h("h3", null, "Edit ", bdi(i.display_name)), h("dl", null, ...fact("Service", serviceName(i)), ...fact("Whose account it uses", whoseAccount(i.kind)), ...fact("Client id", bdi(i.client_id))), given.length === 0 ? null : h("details", null, h("summary", null, "Advanced: addresses"), h("dl", null, ...given)), h("p", { class: "help" }, "These cannot change: delete the integration and add it again for another service or client id."), redirect, copied, h("p", { class: "help" }, "The redirect address is the one to enter at the service."), h("h4", null, "Change"), secret.box, display.box, scopes.box, h("p", { class: "actions" }, change, on(h("button", { type: "button" }, "Close"), { click: close })), message, h("h4", null, "Delete"), h("p", null, "This removes the integration, every connection to it and every space source that uses it. The service is asked to revoke the tokens. The review names the spaces that use it, and counts those you cannot open."), h("p", { class: "actions" }, on(h("button", { type: "button" }, "Review deleting it"), { click: () => void adminReview({ kind: "integration_delete", name: i.name }, at, removal) })), removal);
}
function addPanel(at, close) {
    const copied = note("new-integration-copy-note");
    const findNote = note("new-integration-find-note");
    const message = note("new-integration-note");
    let service = "github";
    let kind = "user";
    const c = (label, id, help, type = "text") => control(label, "new-integration-" + id, type, help);
    const name = c("Name", "name", "A short name for the Hub, such as github. It becomes a part of the redirect address. Lower-case letters, digits and -, at most 40.");
    const display = c("Display name (optional)", "display", "Shown on pages. The name, if left empty.");
    const [redirectBox, redirect, copy] = copyField("Redirect address", "new-integration-redirect", redirectFor(""), copied);
    const hint = h("p", { class: "help" });
    const clientId = c("Client id", "client", null);
    const secret = c("Client secret", "secret", "The Hub seals it and never shows it again.", "password");
    const base = c("Address of your GitLab", "base", "Leave empty for GitLab.com.");
    const discover = c("Discovery address", "discover", "The issuer, or the address of its metadata document. The Hub reads the service's addresses there. Without one, give them under Advanced.");
    const authorize = c("Authorization address", "authorize", null);
    const token = c("Token address", "token", null);
    const userinfo = c("User-info address (optional)", "userinfo", "Where the Hub reads whose account it is. Needed when each user connects their own.");
    const revoke = c("Revocation address (optional)", "revoke", null);
    const idField = c("Field holding the account id", "id-field", "Empty means sub.");
    const nameField = c("Field holding the account name", "name-field", "Empty means preferred_username.");
    const scopes = c("Scopes", "scopes", "Separated by spaces. Examples: repo (GitHub), read_api (GitLab). Empty asks for none.");
    const offered = h("div", { hidden: true });
    const creds = h("p", { class: "help", id: "new-integration-creds" });
    const find = on(h("button", { type: "button", id: "new-integration-find" }, "Fill in from the service"), { click: () => void discovery() });
    const who = choices("Whose account does it use?", "new-integration-kind", [["user", whoseAccount("user"), "People connect it themselves."], ["service", whoseAccount("service"), "The Hub gets a token with the client id and secret alone (client credentials)."]], kind, (v) => {
        kind = v;
    });
    const advanced = h("details", null, h("summary", null, "Advanced: addresses and names of fields"), authorize.box, token.box, userinfo.box, revoke.box, idField.box, nameField.box);
    const lacks = () => valueOf(authorize.input) === "" || valueOf(token.input) === "" || (kind === "user" && valueOf(userinfo.input) === "");
    const oauth = h("div", null, discover.box, h("p", { class: "actions" }, find), findNote, who, creds);
    const checks = [];
    const sync = () => {
        const wanted = scopesOf(scopes.input);
        for (const [scope, box] of checks) {
            box.checked = wanted.includes(scope);
        }
    };
    on(scopes.input, { input: sync });
    const show = () => {
        mount(hint, (SERVICES.find(([key]) => key === service) ?? [])[3] ?? "");
        base.box.hidden = service !== "gitlab";
        oauth.hidden = advanced.hidden = service !== "oauth2";
    };
    on(name.input, {
        input: () => {
            const text = valueOf(name.input);
            redirect.value = redirectFor(text);
            copy.disabled = nameProblem(text) !== null;
            flag(name, text === "" ? null : nameProblem(text));
        },
    });
    copy.disabled = true;
    show();
    const discovery = async () => {
        const url = valueOf(discover.input);
        const problem = url === "" ? "Give the issuer or the address of the metadata document." : httpsProblem(url);
        flag(discover, problem);
        if (problem !== null) {
            discover.input.focus();
            mount(findNote, "Nothing was filled in: " + problem);
            return;
        }
        find.disabled = true;
        mount(findNote, "Reading the service.");
        try {
            const found = await call("/api/v1/integration-discovery?url=" + encodeURIComponent(url));
            const given = [
                [authorize, found.authorize_url],
                [token, found.token_url],
                [userinfo, found.userinfo_url],
                [revoke, found.revoke_url],
                [idField, found.account_id_field],
                [nameField, found.account_name_field],
            ];
            let count = 0;
            for (const [ctl, value] of given) {
                ctl.input.value = value ?? "";
                flag(ctl, null);
                count += value === undefined ? 0 : 1;
            }
            const empty = scopesOf(scopes.input).length === 0;
            checks.length = 0;
            mount(offered, h("fieldset", null, h("legend", null, "Scopes the service offers"), h("div", { class: "picks" }, ...found.scopes_supported.map((scope) => {
                const box = h("input", { type: "checkbox", id: "new-integration-offered-" + scope });
                on(box, {
                    input: () => {
                        const rest = scopesOf(scopes.input).filter((s) => s !== scope);
                        scopes.input.value = (box.checked ? [...rest, scope] : rest).join(" ");
                    },
                });
                checks.push([scope, box]);
                return h("label", { class: "pick" }, box, scope);
            }))));
            offered.hidden = found.scopes_supported.length === 0;
            if (empty && found.scopes_supported.includes("openid")) {
                scopes.input.value = "openid";
            }
            sync();
            mount(creds, found.client_credentials ? "" : "This service does not say it offers client credentials.");
            flag(discover, null);
            advanced.open = lacks();
            mount(findNote, "Filled in from " + visible(cut(found.issuer, 120)) + ": " + String(count) + (count === 1 ? " field, " : " fields, ") + String(found.scopes_supported.length) + (found.scopes_supported.length === 1 ? " scope" : " scopes") + " offered. " + (lacks() ? "It did not give every address: fill in the rest under Advanced." : "You can look at them under Advanced."));
        }
        catch (e) {
            flag(discover, failureText(e));
            advanced.open = true;
            mount(findNote, "The service could not be read, so nothing was changed. " + failureText(e));
        }
        finally {
            find.disabled = false;
        }
    };
    const review = () => {
        const problems = [];
        const need = (ctl, text) => {
            flag(ctl, text);
            if (text !== null) {
                problems.push([ctl, text]);
            }
        };
        const address = (ctl, why) => {
            const text = valueOf(ctl.input);
            need(ctl, text === "" ? why : httpsProblem(text));
        };
        need(name, nameProblem(valueOf(name.input)));
        need(clientId, valueOf(clientId.input) === "" ? "Paste the client id the service gave you." : null);
        need(secret, secret.input.value === "" ? "Paste the client secret the service gave you." : null);
        if (service === "gitlab") {
            address(base, null);
        }
        if (service === "oauth2") {
            address(authorize, "Give the address where users agree.");
            address(token, "Give the address where the Hub gets tokens.");
            address(userinfo, kind === "user" ? "Needed to know whose account connects. Give it, or choose the shared identity." : null);
            address(revoke, null);
        }
        const first = problems[0];
        if (first !== undefined) {
            if (problems.some(([ctl]) => advanced.contains(ctl.input))) {
                advanced.open = true;
            }
            first[0].input.focus();
            mount(message, String(problems.length) + (problems.length === 1 ? " thing to fix: " : " things to fix; the first: ") + first[1]);
            return;
        }
        const integration = {
            name: valueOf(name.input),
            template: service,
            kind: service === "oauth2" ? kind : "user",
            client_id: valueOf(clientId.input),
            client_secret: secret.input.value,
            scopes: scopesOf(scopes.input),
        };
        const own = [["display_name", display]];
        if (service === "gitlab") {
            own.push(["base_url", base]);
        }
        if (service === "oauth2") {
            own.push(["authorize_url", authorize], ["token_url", token], ["userinfo_url", userinfo], ["revoke_url", revoke], ["account_id_field", idField], ["account_name_field", nameField]);
        }
        for (const [key, ctl] of own) {
            if (valueOf(ctl.input) !== "") {
                integration[key] = valueOf(ctl.input);
            }
        }
        if (service === "gitlab" && integration.base_url === undefined) {
            integration.base_url = "https://gitlab.com";
        }
        void adminReview({ kind: "integration_create", integration }, at, message).then(() => {
            secret.input.value = "";
        });
    };
    return h("section", { class: "card panel", "aria-label": "Add an integration" }, h("h3", null, "Add an integration"), h("ol", { class: "steps" }, h("li", null, h("h4", null, "Choose the service"), choices("Service", "new-integration-service", SERVICES.map(([k, title, line]) => [k, title, line]), service, (v) => {
        service = v;
        show();
    }), base.box, oauth), h("li", null, h("h4", null, "Register the Hub at the service"), name.box, redirectBox, copied, hint), h("li", null, h("h4", null, "Paste what the service gave you"), clientId.box, secret.box), h("li", null, h("h4", null, "Say what it may do, and how pages name it"), scopes.box, offered, display.box)), advanced, h("p", { class: "actions" }, on(h("button", { type: "button", class: "p", id: "new-integration-review" }, "Review and create"), { click: review }), on(h("button", { type: "button" }, "Cancel"), { click: close })), message);
}
function levelWords(level) {
    const detail = level.from ?? level.limit ?? level.reason;
    const state = level.state === undefined ? "unknown" : words(level.state);
    return detail === undefined ? state : state + " (" + visible(cut(detail, 120)) + ")";
}
async function backendsScreen(mine, body) {
    const at = route("admin", "backends");
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    const message = h("p", { "aria-live": "polite" });
    mount(body, h("h2", null, "Backends"), h("p", null, "Where content runs. Closing a backend lets its spaces go on and takes no new one; stopping it stops its instances and runs and makes its spaces unavailable. Each change is a review on a page of the Hub."), holder, message);
    try {
        const rows = itemsOf(await call("/api/v1/admin/backends"));
        if (stale(mine)) {
            return;
        }
        mount(holder, rows.length === 0 ? emptyState("There are no backends.", "The operator sets them in the Hub's configuration.") : backendsTable(rows, at, message), ...rows.map((b) => kubernetesPanel(b)));
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
function backendsTable(rows, at, message) {
    const manage = may("server.backends.manage");
    return table(["Name", "Kind", "State", "Spaces", "Instances", "Notes", "Protections"], rows.map((b, i) => [
        bdi(b.name),
        bdi(b.kind),
        manage ? backendState(b, String(i), at, message) : words(b.state),
        unreadOf(b, "database") ? "Unknown" : String(b.spaces),
        unreadOf(b, "database") ? "Unknown" : String(b.instances),
        backendNotes(b),
        protectionsOf(b),
    ]));
}
function unreadOf(b, part) {
    return b.unknown !== undefined && b.unknown.includes(part);
}
function backendNotes(b) {
    const notes = [];
    if (b.unknown !== undefined && b.unknown.length > 0) {
        notes.push("Not read: " +
            b.unknown.map((p) => visible(cut(p, 40))).join(", ") +
            (b.unknown_why === undefined || b.unknown_why.length === 0 ? "" : " (" + b.unknown_why.map((w) => visible(cut(w, 160))).join("; ") + ")") +
            ".");
        if (unreadOf(b, "database")) {
            notes.push("Backends the configuration no longer has may be missing from this list.");
        }
    }
    if (b.default) {
        notes.push("The default backend.");
    }
    if (b.testing_only) {
        notes.push("For testing only.");
    }
    if (b.unprotected) {
        notes.push("Content on it could read what the Hub holds.");
    }
    if (b.publishers.length > 0) {
        notes.push("Publishers: " + b.publishers.map((p) => visible(cut(p, 60))).join(", ") + ".");
    }
    if (b.warning !== undefined) {
        notes.push(visible(cut(b.warning, 300)));
    }
    return h("div", { class: "notes" }, notes.length === 0 ? "None" : notes.join(" "));
}
function protectionsOf(b) {
    if (b.protections.length === 0) {
        return h("span", null, "None known");
    }
    return h("details", null, h("summary", null, String(b.protections.length) + " protections"), h("ul", null, ...b.protections.map((p) => h("li", null, bdi(p.name), p.required ? " (required)" : "", ": instances " + levelWords(p.instances) + "; builds " + levelWords(p.builds) + "; runs " + levelWords(p.runs), p.decided_at === undefined ? "" : "; decided " + when(p.decided_at)))));
}
function ago(seconds) {
    if (seconds < 120) {
        return String(seconds) + " s ago";
    }
    if (seconds < 7200) {
        return String(Math.floor(seconds / 60)) + " min ago";
    }
    return String(Math.floor(seconds / 3600)) + " h ago";
}
function kubernetesPanel(b) {
    const k = b.kubernetes;
    if (k === undefined) {
        return null;
    }
    const pair = (name, value) => [name, value];
    const text = (value, max) => bdi(visible(cut(value, max)));
    const rows = [
        pair("Namespace", text(k.namespace, 120)),
        pair("Hub", k.mode === "outside" ? "Outside the cluster" : k.mode === "inside" ? "In the cluster" : words(k.mode)),
    ];
    if (k.route !== undefined) {
        rows.push(pair("Route to the pods", words(k.route)));
    }
    if (k.relay_address !== undefined) {
        rows.push(pair("Relay address", text(k.relay_address, 120)));
    }
    rows.push(pair("The API", k.api_read_at === undefined
        ? "No complete list of pods was read since the Hub started."
        : "Answered when the Hub last read the pods, " + when(k.api_read_at) + "."));
    const t = b.api_token;
    if (t !== undefined) {
        rows.push(pair("Credential", h("span", null, t.credential === undefined ? "A token" : text(t.credential, 80), t.context === undefined ? "" : ", context ", t.context === undefined ? null : text(t.context, 80), ": " + words(t.level) + ". ", text(t.text, 300), t.ends_at === undefined ? "" : " Ends " + when(t.ends_at) + ".")));
    }
    const l = k.hub_lock;
    if (l !== undefined) {
        rows.push(pair("hub.lock", h("span", null, words(l.mode) + ", gate " + (l.gate === "open" ? "open" : l.gate === "shut" ? "shut" : "not known"), l.confirmed_secs_ago === undefined ? ", not confirmed yet" : ", last confirmed " + ago(l.confirmed_secs_ago), l.why === undefined ? "" : ": ", l.why === undefined ? null : text(l.why, 300))));
    }
    if (k.stood_down !== undefined) {
        rows.push(pair("Stood down", text(k.stood_down, 300)));
    }
    const sweep = b.sweep;
    if (sweep !== undefined) {
        rows.push(pair("Sweep of pods without a row", h("span", null, words(sweep.state), sweep.why === undefined ? "" : ": ", sweep.why === undefined ? null : text(sweep.why, 300), sweep.unknown_pods === undefined || sweep.unknown_pods.length === 0
            ? ""
            : " Found: " + sweep.unknown_pods.slice(0, 20).map((p) => visible(cut(p, 80))).join(", ") + ".", sweep.to_open === undefined ? "" : " To turn it on: ", sweep.to_open === undefined ? null : text(sweep.to_open, 300))));
    }
    rows.push(pair("Protections examined", b.established_at === undefined ? "Not yet" : when(b.established_at)));
    return h("div", null, h("h3", null, "Kubernetes: " + visible(cut(b.name, 60))), table(["Part", "Value"], rows), b.protections.length === 0
        ? h("p", null, "No protection is known yet.")
        : table(["Protection", "Required", "Instances", "Builds", "Runs", "Decided"], b.protections.map((p) => [
            bdi(p.name),
            p.required ? "Yes" : "No",
            levelWords(p.instances),
            levelWords(p.builds),
            levelWords(p.runs),
            p.decided_at === undefined ? "" : when(p.decided_at),
        ])));
}
const BACKEND_STATES = [
    ["open", "Open"],
    ["closed", "Closed"],
    ["stopped", "Stopped"],
];
function backendState(b, row, at, message) {
    const set = (state) => adminReview({ kind: "backend_state", name: b.name, state }, at, message);
    const name = visible(cut(b.name, 60));
    return h("div", { class: "stack" }, BACKEND_STATES.some(([state]) => state === b.state) ? null : words(b.state), stateControl("State of " + name, "backend-state-" + row, BACKEND_STATES.map(([state, title]) => [state, title, "", state === "closed" && b.default ? "not for the default backend" : null]), b.state, set, true), b.state === "stopped" ? on(h("button", { type: "button", "aria-label": "Stop again: " + name }, "Stop again"), { click: () => void set("stopped") }) : null);
}
async function nodesScreen(mine, body) {
    const at = route("admin", "nodes");
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    const message = h("p", { "aria-live": "polite" });
    mount(body, h("h2", null, "Nodes"), h("p", null, "The members of the cluster; an installation with one node lists that node. Draining a node takes it out of the balancer: its instances end as others take their place and no new work starts there. A drain is a review on a page of the Hub, and it has no way back: a drained node is stopped and started again as a new member."), holder, message);
    try {
        const answer = await call("/api/v1/admin/nodes");
        if (stale(mine)) {
            return;
        }
        mount(holder, answer.nodes.length === 0 ? emptyState("There are no nodes.", "A node appears here when its Hub joins.") : nodesTable(answer.nodes, at, message));
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
function nodesTable(nodes, at, message) {
    const deadline = h("input", { type: "text", id: "drain-deadline", "aria-label": "Deadline of a drain, for example 30m or 2h; empty for none" });
    const active = nodes.filter((n) => n.state === "active").length;
    const manage = may("server.nodes.manage");
    return h("div", null, table(["Name", "State", "Release", "Platform", "Process", "Started", "Heartbeat", "Storage", "Instances", "Notes", ...(manage ? ["Actions"] : [])], nodes.map((n) => [
        h("span", null, bdi(n.name), n.this === true ? " (this node)" : ""),
        nodeState(n),
        bdi(n.release),
        bdi(n.platform),
        String(n.pid),
        when(n.started_at),
        n.heartbeat_age_ms === undefined ? "" : String(Math.round(n.heartbeat_age_ms / 1000)) + " s ago",
        n.storage === undefined ? "" : words(n.storage),
        n.instances === undefined ? "" : String(n.instances),
        nodeNotes(n),
        ...(manage ? [nodeActions(n, active, deadline, at, message)] : []),
    ])), manage ? h("div", { class: "field" }, h("label", null, "Deadline of a drain (optional, for example 30m or 2h) ", deadline)) : null);
}
function nodeState(n) {
    if (n.ended !== undefined) {
        return words(n.state) + ", " + words(n.ended);
    }
    if (n.state !== "draining") {
        return words(n.state);
    }
    const parts = [n.drained_at === undefined ? "Draining" : "Draining since " + when(n.drained_at)];
    parts.push(n.drain_deadline === undefined ? "no deadline" : "what is left stops at " + when(n.drain_deadline));
    if (n.empty === true) {
        parts.push("nothing is left on it");
    }
    return parts.join(", ");
}
function nodeActions(n, active, deadline, at, message) {
    if (n.state !== "active") {
        return h("span", null, "");
    }
    if (active < 2) {
        return h("span", null, "The only active node: it cannot be drained.");
    }
    return on(h("button", { type: "button", "aria-label": "Drain " + visible(cut(n.name, 60)) }, "Drain"), {
        click: () => {
            const change = { kind: "node_drain", name: n.name };
            const given = deadline.value.trim();
            if (given !== "") {
                change.deadline = given;
            }
            void adminReview(change, at, message);
        },
    });
}
function nodeNotes(n) {
    const notes = [];
    for (const w of n.warnings ?? []) {
        notes.push(visible(cut(w, 200)));
    }
    for (const v of n.unavailable_versions ?? []) {
        const number = v.number === undefined ? "a version" : "version " + String(v.number);
        const which = v.space === undefined ? number : number + " of " + visible(cut(v.space, 60));
        notes.push("Cannot run " +
            which +
            (v.not_understood === undefined ? "." : ": a newer release wrote its " + visible(cut(v.not_understood, 60)) + ", which this release cannot read."));
    }
    for (const d of n.differences ?? []) {
        notes.push("Differs: " + visible(cut(d.item, 100)) + (d.enforced ? " (enforced)" : ""));
    }
    if (n.likeness !== undefined) {
        notes.push("Likeness: " + words(n.likeness));
    }
    return notes.join(" ");
}
async function imagesScreen(mine, body) {
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    mount(body, h("h2", null, "Images"), h("p", null, "The images backends run content in, with each id stored versions still need. Read only."), holder);
    try {
        const rows = itemsOf(await call("/api/v1/admin/images"));
        if (stale(mine)) {
            return;
        }
        const lines = [];
        for (const image of rows) {
            const ids = [];
            if (image.current !== null) {
                ids.push(["Current", image.current]);
            }
            for (const older of image.older) {
                ids.push(["Older", older]);
            }
            if (ids.length === 0) {
                lines.push([bdi(image.name), bdi(image.reference), image.configured ? "" : "Not configured", "No id yet", "", "", ""]);
            }
            for (const [which, id] of ids) {
                lines.push([
                    bdi(image.name),
                    bdi(image.reference),
                    image.configured ? which : which + ", not configured",
                    bdi(id.id),
                    id.state === "usable" ? "Usable" : "Unusable" + (id.reason === undefined ? "" : ": " + visible(cut(id.reason, 200))),
                    bdi(id.os + " " + id.os_version + " " + id.arch),
                    String(id.spaces) + " spaces, " + String(id.versions) + " versions, " + String(id.environments) + " environments",
                ]);
            }
        }
        mount(holder, lines.length === 0 ? emptyState("There are no images.", "The operator sets them in the Hub's configuration.") : table(["Name", "Reference", "Which", "Id", "State", "System", "Used by"], lines));
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
async function typesScreen(mine, body) {
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    mount(body, h("h2", null, "Content types and interpreters"), h("p", null, "What the Hub can run. Read only: the operator's definitions are reloaded with the command line."), holder);
    try {
        const [interpreters, types] = await Promise.all([
            call("/api/v1/interpreters"),
            call("/api/v1/content-types"),
        ]);
        if (stale(mine)) {
            return;
        }
        const versions = (list) => (list.length === 0 ? "None" : list.map((v) => visible(cut(v.version, 40))).join(", "));
        mount(holder, h("h3", null, "Interpreters and tools"), table(["What", "Versions"], [
            ["Python", versions(interpreters.python)],
            ["R", versions(interpreters.r)],
            ...interpreters.tools.map((t) => [bdi(t.name), bdi(t.version)]),
        ]), h("h3", null, "Content types"), types.items.length === 0
            ? emptyState("There are no content types.", "The operator sets them in the Hub's configuration.")
            : table(["Name", "Kind", "Api", "Definition", "Origin", "Notes"], types.items.map((t) => [
                bdi(t.name),
                bdi(t.kind),
                String(t.api_version),
                bdi(t.definition_version),
                t.origin === "operator" ? "The operator's" : "Built in",
                visible(cut([...(t.unstable ?? []).map((u) => "Unstable: " + u), ...(t.load_error === undefined ? [] : [t.load_error])].join(" "), 300)),
            ])), (types.skipped ?? []).length === 0
            ? null
            : h("p", { role: "alert", class: "problem" }, "Definitions that were skipped: " + (types.skipped ?? []).map((s) => visible(cut(s.file, 80)) + " (" + visible(cut(s.error, 160)) + ")").join("; ")));
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
const EVENT_WINDOWS = [
    ["The last hour", 3_600_000],
    ["The last 24 hours", 86_400_000],
    ["The last 7 days", 7 * 86_400_000],
    ["All", 0],
];
async function eventsScreen(mine, body, path = "events", title = "Event log", what = "What the Hub recorded, of every space and of its own.") {
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    const more = h("button", { type: "button", hidden: true }, "Load more");
    const note = h("p", { "aria-live": "polite" });
    const search = h("input", { type: "text", id: "event-search", "aria-label": "Search in the events loaded" });
    const bar = h("p", null, "From: ");
    let window_ = 1;
    const rows = [];
    let next = null;
    const draw = () => {
        const needle = valueOf(search).toLowerCase();
        const shown = needle === "" ? rows : rows.filter((e) => eventText(e).toLowerCase().includes(needle));
        mount(holder, rows.length === 0
            ? emptyState("There are no events in this window.", next === null ? "Choose an earlier time." : "The Hub has not looked through all of them: load more.")
            : h("div", null, h("p", null, String(shown.length) + " of " + String(rows.length) + " events loaded, oldest first."), eventsTable(shown)));
        more.hidden = next === null;
    };
    const load = async (fresh) => {
        if (fresh) {
            rows.length = 0;
            next = null;
            mount(holder, h("p", { "aria-busy": "true" }, "Loading."));
        }
        try {
            const [, span] = EVENT_WINDOWS[window_] ?? EVENT_WINDOWS[1] ?? ["", 0];
            const since = span === 0 ? "" : "&since=" + encodeURIComponent(new Date(Date.now() - span).toISOString());
            const after = next === null ? "" : "&after=" + encodeURIComponent(next);
            const answer = await call("/api/v1/" + path + "?limit=100" + since + after);
            if (stale(mine)) {
                return;
            }
            rows.push(...answer.items);
            next = answer.next;
            draw();
        }
        catch (e) {
            if (!stale(mine)) {
                stopped(holder, e);
            }
        }
    };
    EVENT_WINDOWS.forEach(([label], index) => {
        add(bar, on(h("button", { type: "button", "aria-current": index === window_ ? "true" : false }, label), {
            click: () => {
                window_ = index;
                void load(true);
            },
        }));
        add(bar, " ");
    });
    on(search, { input: draw });
    on(more, {
        click: () => {
            void load(false);
        },
    });
    mount(body, h("h2", null, title), h("p", null, what + " Searching looks only at the events loaded."), bar, h("div", { class: "field" }, h("label", null, "Search ", search)), holder, more, note);
    await load(true);
}
function eventText(e) {
    return [e.kind, eventWords(e) ?? "", e.actor ?? nobodyNamed(e), e.space ?? "", e.reason ?? "", JSON.stringify(e.detail ?? null)].join(" ");
}
function nobodyNamed(e) {
    return e.actor_gone === true ? "An account since deleted" : "The Hub";
}
function eventWords(e) {
    const d = (e.detail ?? {});
    const by = e.actor ?? nobodyNamed(e);
    const galaxy = d.galaxy ?? "";
    const member = (d.kind === "group" ? "the group " : "") + (d.name ?? "");
    const volume = "the volume " + (d.volume?.name ?? "");
    const was = d.role_old?.name ?? d.role_old?.key;
    const is = d.role_new?.name ?? d.role_new?.key;
    switch (e.kind) {
        case "galaxy.created":
            return `${by} created the galaxy ${galaxy}, with ${d.owner} as its owner.`;
        case "galaxy.updated":
            return `${by} changed the title or the description of ${galaxy}.`;
        case "galaxy.bounds_changed":
            return `${by} changed the limits of ${galaxy}.`;
        case "galaxy.deleted":
            return `${by} deleted the galaxy ${galaxy}.`;
        case "galaxy.ownerless":
            return `${galaxy} has no owner now: ${d.user} was the last one.`;
        case "galaxy.member_changed":
            return is === undefined ? `${by} removed ${member} from ${galaxy}.` : was === undefined ? `${by} made ${member} a member of ${galaxy}, with the role ${is}.` : `${by} changed the role of ${member} in ${galaxy} from ${was} to ${is}.`;
        case "volume.created":
            return `${by} made ${volume}.`;
        case "volume.create_failed":
            return `It was not possible to make ${volume}.`;
        case "volume.resized":
            return `${by} changed ${volume}. Its storage limit is ${size(d.quota ?? 0)}.`;
        case "volume.deleted":
            return `${by} deleted ${volume}.`;
        case "volume.restored":
            return `${by} brought back ${volume}.`;
        case "volume.removed":
            return `The files of ${volume} are gone for good.`;
        case "volume.removal_delayed":
            return `The files of ${volume} could not be removed yet.`;
        case "volume.over_quota":
            return `What ${volume} holds is over its storage limit, or could not be measured.`;
        case "volume.mounted":
            return `${by} connected ${volume} to the space ${d.space}.`;
        case "volume.unmounted":
            return `${by} disconnected ${volume} from the space ${d.space}.`;
        case "space.offered":
            return `${by} offered the space to a person.`;
        case "space.offer_ended":
            return `The offer of the space ended: ${words(d.reason ?? "")}.`;
        case "space.owner_changed":
            return d.to?.name ? `${by} moved the space into the galaxy ${d.to.name}.` : d.from?.name ? `${by} owns the space now. It was in the galaxy ${d.from.name}.` : null;
        default:
            return null;
    }
}
function eventDetail(e) {
    if (e.detail === null || e.detail === undefined) {
        return "";
    }
    const raw = h("code", null, visible(cut(JSON.stringify(e.detail), 300)));
    const said = eventWords(e);
    return said === null ? raw : h("div", null, visible(cut(said, 300)), h("details", null, h("summary", null, "Details"), raw));
}
function eventsTable(rows) {
    return table(["When", "Event", "Space", "By", "Reason", "Detail"], rows.map((e) => [
        when(e.at),
        bdi(e.kind),
        e.space === null || e.space === undefined ? (e.space_gone === true ? "A space since deleted" : "") : bdi(e.space),
        e.actor === null || e.actor === undefined ? nobodyNamed(e) : bdi(e.actor),
        e.reason === null || e.reason === undefined ? "" : bdi(e.reason),
        eventDetail(e),
    ]), true);
}
async function statusScreen(mine, body) {
    const holder = h("div", null, h("p", { "aria-busy": "true" }, "Loading."));
    mount(body, h("h2", null, "Server status"), holder);
    try {
        const s = await call("/api/v1/admin/status");
        if (stale(mine)) {
            return;
        }
        const pair = (name, value) => [name, value];
        const unread = (part) => (s.unknown ?? []).includes(part);
        mount(holder, s.warnings.length === 0
            ? h("p", null, "No warnings.")
            : h("div", { role: "alert", class: "problem" }, h("ul", null, ...s.warnings.map((w) => h("li", null, visible(cut(w, 400)))))), h("h3", null, "The Hub"), table(["Part", "Value"], [
            pair("Version", bdi(s.versions.hub)),
            pair("Api versions", bdi(s.versions.api.join(", "))),
            pair("Project schemas", bdi(s.versions.project_schema.join(", "))),
            pair("Plan version", String(s.versions.plan)),
            pair("uv", unread("versions.uv") ? "Unknown" : s.versions.uv === null ? "Not found" : bdi(s.versions.uv)),
            pair("renv", s.versions.renv === null ? "Not found" : bdi(s.versions.renv)),
            pair("Content mode", bdi(s.content_mode)),
            pair("Database", unread("database") ? h("span", null, bdi(s.database.kind), ", unknown, schema " + String(s.database.schema_version)) : h("span", null, bdi(s.database.kind), s.database.available ? ", available" : ", not available", ", schema " + String(s.database.schema_version))),
            pair("This node", h("span", null, bdi(s.node.id), " on ", bdi(s.node.host), ", ", bdi(s.node.platform))),
            pair("Instances", String(s.host_budget.instances) + " of at most " + String(s.host_budget.max_instances)),
            pair("Memory", h("span", null, bdi(String(s.host_budget.memory)), s.host_budget.max_memory === null ? "" : " of at most ", s.host_budget.max_memory === null ? null : bdi(String(s.host_budget.max_memory)))),
        ]), h("h3", null, "The default backend " + visible(cut(s.backend.name, 60)) + " (" + visible(cut(s.backend.kind, 60)) + ")"), h("p", null, s.backend.ready ? "It can start instances." : "It cannot start instances: a required protection is missing."), table(["Protection", "In effect", "Required", "Notes"], s.backend.protections.map((p) => [
            bdi(p.name),
            p.present ? "Yes" : p.pending === true ? "Pending" : "No",
            p.required ? "Yes" : "No",
            p.held_missing === undefined ? "" : visible(cut(p.held_missing, 200)),
        ])), unread("backends") ? h("p", null, "The backends were not read: what they show is not known.") : null, ...(s.backends ?? []).map((b) => kubernetesPanel(b)), (s.environments_held ?? []).length === 0
            ? null
            : h("div", null, h("h3", null, "Environments held back"), table(["Environment", "Backend", "Why", "Since", "Tries"], (s.environments_held ?? []).map((e) => [
                bdi(e.key),
                e.backend === null ? "" : bdi(e.backend),
                visible(cut(e.code + ": " + e.message, 300)),
                when(e.since),
                String(e.tries),
            ]))));
    }
    catch (e) {
        if (!stale(mine)) {
            stopped(holder, e);
        }
    }
}
function hubFromPage() {
    const meta = document.querySelector('meta[name="openseat-hub"]');
    const content = meta === null ? null : meta.getAttribute("content");
    if (content === null) {
        return null;
    }
    try {
        const url = new URL(content);
        return url.origin === content ? content : null;
    }
    catch {
        return null;
    }
}
function wordmark() {
    return h("a", { href: route(), class: "wordmark" }, h("span", { class: "wordmark-name" }, "OpenSeat"), h("span", { class: "wordmark-ipa", role: "img", "aria-label": "pronounced open seat" }, "/əu.pən'si:t/"), h("span", { class: "product" }, "Dashboard"));
}
function sideLink(href, iconName, text) {
    return h("a", { href, class: "n", "aria-label": text }, icon(iconName), h("span", null, text));
}
function markSide() {
    const parts = routeParts() ?? ["?"];
    const first = parts[0] ?? "";
    const place = first === "admin" ? route("admin", adminPart(parts[1])?.[0] ?? "") : route(first === "spaces" ? "" : first);
    const links = document.querySelectorAll("#top a.n");
    links.forEach((el) => {
        if (el instanceof HTMLElement) {
            const href = el.getAttribute("href");
            markCurrent(el, href === place);
        }
    });
}
function frame(user) {
    const admin = ADMIN_PARTS.filter(([, , , perm]) => may(perm));
    const top = document.getElementById("top");
    if (top === null) {
        return;
    }
    mount(top, on(h("a", { href: "#main", class: "skip" }, "Skip to the content"), {
        click: (event) => {
            event.preventDefault();
            const main = document.getElementById("main");
            if (main !== null) {
                focusNode(main);
            }
        },
    }), wordmark(), h("nav", { "aria-label": "The dashboard" }, sideLink(route(), "grid", "Spaces"), hasGalaxies ? sideLink(route("galaxies"), "galaxy", "Galaxies") : null, sideLink(route("tokens"), "link", "Tokens"), admin[0] ? h("p", { class: "label" }, "Administration") : null, ...admin.map(([key, name, text]) => sideLink(route("admin", key), name, text))), h("div", { class: "me" }, h("div", { class: "who" }, h("span", { class: "av", "aria-hidden": "true" }, initials(user).slice(0, 1) || "?"), h("span", { class: "name" }, "Signed in as ", bdi(user))), h("nav", { "aria-label": "Your account" }, sideLink(getHubOrigin() + "/auth/account", "user", "Account pages"), on(sideLink(getHubOrigin() + "/", "out", "Sign out at the Hub"), { click: () => forgetSession() }))));
    markSide();
}
function problem(text, retry) {
    const view = document.getElementById("view");
    if (view === null) {
        return;
    }
    clearAttempts();
    screenCount += 1;
    if (stopCurrent !== null) {
        stopCurrent();
        stopCurrent = null;
    }
    const note = document.getElementById("note");
    if (note !== null) {
        mount(note);
    }
    setTitle();
    mount(view, h("h1", null, "OpenSeat dashboard"), h("p", { class: "problem" }, text), retry
        ? on(h("button", { type: "button" }, "Sign in again"), {
            click: () => {
                void goThroughTheHub();
            },
        })
        : null);
    const alert = document.getElementById("alert");
    if (alert !== null) {
        mount(alert, text);
    }
}
async function start() {
    const origin = hubFromPage();
    if (origin === null) {
        problem("The page does not say where the Hub is.", false);
        return;
    }
    if (!window.isSecureContext) {
        problem("The dashboard needs a secure connection (https) to sign in.", false);
        return;
    }
    setHubOrigin(origin);
    dropStaleTrip();
    const back = codeFromFragment();
    if (back !== null) {
        const worked = await exchange(back.code, back.state);
        if (!worked) {
            problem("The sign-in did not complete.", true);
            return;
        }
    }
    if (!haveToken()) {
        const going = await goThroughTheHub();
        if (!going) {
            problem("The Hub did not give the dashboard a sign-in. Try again.", true);
        }
        return;
    }
    let me;
    try {
        me = await call("/api/v1/users/me");
        hasGalaxies = (await call("/api/v1/meta")).galaxies !== false;
    }
    catch (e) {
        if (e.status !== 401) {
            problem(failureText(e), true);
        }
        return;
    }
    mine = new Set(me.permissions);
    signedInName = me.name;
    frame(me.name);
    const review = takeReview();
    whenTheRouteChanges(() => {
        void show();
    });
    const shown = show();
    const first = screenCount;
    await shown;
    if (review !== null) {
        await showReviewOutcome(review, first);
    }
}
void start();
