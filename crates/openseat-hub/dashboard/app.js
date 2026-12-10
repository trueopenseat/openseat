"use strict";
const TAGS = [
    "a", "bdi", "button", "code", "dd", "details", "div", "dl", "dt", "h1", "h2", "h3",
    "header", "input", "label", "li", "main", "nav", "ol", "p", "pre", "section", "span",
    "summary", "table", "tbody", "td", "th", "thead", "tr", "ul",
];
const ATTRIBUTES = [
    "aria-busy", "aria-current", "aria-label", "aria-live", "aria-selected", "class", "disabled",
    "hidden", "href", "id", "open", "placeholder", "rel", "role", "scope", "tabindex", "title",
    "type", "value", "data-state",
];
const ADDRESSES = new Set(["http:", "https:"]);
function checkedHref(href) {
    if (href.startsWith("#/")) {
        return href;
    }
    let url;
    try {
        url = new URL(href);
    }
    catch {
        return null;
    }
    if (url.protocol !== "https:" && !(url.protocol === "http:" && isLocalTest(url.hostname))) {
        return null;
    }
    if (url.username !== "" || url.password !== "") {
        return null;
    }
    return url.href;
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
function bdi(text) {
    return h("bdi", null, visible(cut(text, 200)));
}
function add(parent, kid) {
    append(parent, [kid]);
}
function focusHeading() {
    const heading = document.querySelector("h1");
    if (heading instanceof HTMLElement) {
        heading.setAttribute("tabindex", "-1");
        heading.focus();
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
function spaceStateWords(state) {
    switch (state) {
        case "not_deployed":
            return "Nothing is deployed yet.";
        case "idle":
            return "Deployed. No instance runs; one starts on the next request.";
        case "starting":
            return "The first instance is starting.";
        case "serving":
            return "Serving.";
        case "at_capacity":
            return "Every slot is in use and no further instance may start.";
        case "crash_loop":
            return "Instances keep crashing. The Hub tries again later.";
        case "platform_changed":
            return "Its environment was built for another platform. Deploy it again.";
        default:
            return visible(cut(state.replace(/_/g, " "), 40));
    }
}
function words(state) {
    return visible(cut(state.replace(/_/g, " "), 40));
}
const RENEW_BEFORE_MS = 120_000;
const MAX_FRAME_BYTES = 1_000_000;
let token = null;
let expiresAt = 0;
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
function setToken(value, expires) {
    token = value;
    const at = Date.parse(expires);
    expiresAt = Number.isNaN(at) ? Date.now() + 600_000 : at;
}
function forgetToken() {
    token = null;
    expiresAt = 0;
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
    const text = await response.text();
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
        const response = await fetch(hubOrigin + "/api/v1/auth/dashboard-token/renew", {
            method: "POST",
            credentials: "omit",
            headers: { Authorization: "Bearer " + current },
        });
        const body = await readBody(response);
        if (!response.ok) {
            forgetToken();
            throw failure(response.status, body);
        }
        const answer = body;
        if (typeof answer.token !== "string" || typeof answer.expires_at !== "string") {
            forgetToken();
            throw failure(response.status, null);
        }
        setToken(answer.token, answer.expires_at);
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
    else if (token !== null && Date.now() > expiresAt - RENEW_BEFORE_MS) {
        await renew();
    }
    if (token === null) {
        throw failure(401, null);
    }
    return token;
}
async function call(path) {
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
        headers: { Authorization: "Bearer " + bearer },
    });
    const body = await readBody(response);
    if (response.status === 401) {
        return unauthenticated(failure(401, body));
    }
    if (!response.ok) {
        throw failure(response.status, body);
    }
    return body;
}
function unauthenticated(e) {
    forgetToken();
    onUnauthenticated();
    throw e;
}
async function follow(path, signal, onFrame) {
    const bearer = await fresh();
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
    const response = await fetch(hubOrigin + "/api/v1/auth/dashboard-token", {
        method: "POST",
        credentials: "omit",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ code, secret }),
    });
    if (!response.ok) {
        return false;
    }
    const body = (await response.json());
    if (typeof body.token !== "string" || typeof body.expires_at !== "string") {
        return false;
    }
    setToken(body.token, body.expires_at);
    return true;
}
const PENDING = "openseat.dashboard.pending";
const ATTEMPTS = "openseat.dashboard.attempts";
const MAX_ATTEMPTS = 3;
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
async function goThroughTheHub() {
    const tried = Number(window.sessionStorage.getItem(ATTEMPTS) ?? "0");
    if (tried >= MAX_ATTEMPTS) {
        return false;
    }
    window.sessionStorage.setItem(ATTEMPTS, String(tried + 1));
    const secret = randomText();
    const state = randomText().slice(0, 22);
    const at = window.location.hash;
    window.sessionStorage.setItem(PENDING, JSON.stringify({ secret, state, at: ROUTE_FORM.test(at) ? at : "#/" }));
    const challenge = await digestOf(secret);
    const query = new URLSearchParams({ challenge, state });
    window.location.assign(getHubOrigin() + "/auth/dashboard?" + query.toString());
    return true;
}
async function exchange(code, state) {
    const stored = window.sessionStorage.getItem(PENDING);
    window.sessionStorage.removeItem(PENDING);
    let pending = {};
    if (stored !== null) {
        try {
            pending = JSON.parse(stored);
        }
        catch {
            pending = {};
        }
    }
    const at = typeof pending.at === "string" && ROUTE_FORM.test(pending.at) ? pending.at : "#/";
    window.history.replaceState(null, "", window.location.pathname + at);
    if (typeof pending.secret !== "string" ||
        !SECRET_FORM.test(pending.secret) ||
        pending.state !== state) {
        return false;
    }
    if (!(await exchangeCode(code, pending.secret))) {
        return false;
    }
    window.sessionStorage.removeItem(ATTEMPTS);
    return true;
}
function clearAttempts() {
    window.sessionStorage.removeItem(ATTEMPTS);
}
function routeParts() {
    const path = window.location.hash.replace(/^#\/?/, "");
    return path === "" ? [] : path.split("/").map((p) => decodeURIComponent(p));
}
function signOut() {
    forgetToken();
    window.sessionStorage.removeItem(PENDING);
    window.location.assign(getHubOrigin() + "/");
}
function onUnauthenticated() {
    void goThroughTheHub();
}
const MAX_LINES = 2000;
const LINE_CUT = 1000;
let stopCurrent = null;
function root() {
    const el = document.getElementById("view");
    if (el === null) {
        throw new Error("the page has no place for a screen");
    }
    return el;
}
function failureText(e) {
    const f = e;
    if (typeof f.status === "number" && typeof f.message === "string") {
        const code = f.code ? " (" + visible(cut(f.code, 60)) + ")" : "";
        return visible(cut(f.message, 400)) + code;
    }
    return "Something went wrong.";
}
function failed(e) {
    return h("p", { role: "alert", class: "problem" }, failureText(e));
}
function table(head, rows) {
    return h("div", { class: "scroll", role: "region", "aria-label": "Table", tabindex: "0" }, h("table", null, h("thead", null, h("tr", null, ...head.map((name) => h("th", { scope: "col" }, name)))), h("tbody", null, ...rows.map((cells) => h("tr", null, ...cells.map((cell) => h("td", null, cell)))))));
}
function stateMark(state) {
    return h("span", { class: "state", "data-state": state }, words(state));
}
async function listScreen() {
    const view = root();
    mount(view, h("h1", null, "Spaces"), h("p", { "aria-busy": "true" }, "Loading."));
    const rows = [];
    let next = null;
    const more = h("button", { type: "button", hidden: true }, "Load more");
    const holder = h("div", null);
    const draw = () => {
        const body = rows.length === 0 ? h("p", null, "You have no spaces.") : spacesTable(rows);
        mount(holder, body);
        more.hidden = next === null;
    };
    on(more, {
        click: () => {
            void page();
        },
    });
    const page = async () => {
        try {
            const after = next === null ? "" : "&after=" + encodeURIComponent(next);
            const answer = await call("/api/v1/spaces?limit=50" + after);
            rows.push(...answer.items);
            next = answer.next;
            draw();
        }
        catch (e) {
            mount(holder, failed(e));
        }
    };
    mount(view, h("h1", null, "Spaces"), holder, more);
    await page();
}
function spacesTable(rows) {
    return table(["Name", "Title", "State", "Your role", "Address"], rows.map((s) => [
        link(route("spaces", s.name), bdi(s.name)),
        s.title === null ? "" : bdi(s.title),
        stateMark(s.state),
        s.my_role ? words(s.my_role) : "",
        addressLink(s.url),
    ]));
}
const TABS = [
    ["status", "Status"],
    ["versions", "Versions"],
    ["deployments", "Deployments"],
    ["logs", "Logs"],
];
async function spaceScreen(name, tab, id) {
    const view = root();
    mount(view, h("p", { "aria-busy": "true" }, "Loading."));
    let space;
    try {
        space = await call("/api/v1/spaces/" + encodeURIComponent(name));
    }
    catch (e) {
        mount(view, link(route(), "All spaces"), failed(e));
        return;
    }
    const body = h("div", { id: "tab" });
    const tabs = h("nav", { "aria-label": "Parts of the space" }, h("ul", { class: "tabs" }, ...TABS.map(([key, label]) => h("li", null, h("a", { href: route("spaces", name, key), "aria-current": key === tab ? "page" : false }, label)))));
    mount(view, link(route(), "All spaces"), h("h1", null, bdi(space.name)), h("p", null, stateMark(space.state), " ", spaceStateWords(space.state), " ", addressLink(space.url)), tabs, body);
    switch (tab) {
        case "versions":
            await versionsTab(body, name);
            break;
        case "deployments":
            if (id === null) {
                await deploymentsTab(body, name);
            }
            else {
                await deploymentTab(body, name, id);
            }
            break;
        case "logs":
            logsTab(body, name);
            break;
        default:
            await statusTab(body, space, name);
    }
}
async function statusTab(body, space, name) {
    const facts = h("dl", null, h("dt", null, "Owner"), h("dd", null, bdi(space.owner)), h("dt", null, "Title"), h("dd", null, space.title === null ? "None" : bdi(space.title)), h("dt", null, "Type"), h("dd", null, space.type === "" ? "None yet" : bdi(space.type)), h("dt", null, "Visible to"), h("dd", null, words(space.visibility)), h("dt", null, "Active version"), h("dd", null, space.active_version === null ? "None" : String(space.active_version)), h("dt", null, "Last changed"), h("dd", null, when(space.updated_at)));
    mount(body, facts, h("h2", null, "Instances"), h("p", { "aria-busy": "true" }, "Loading."));
    try {
        const answer = await call("/api/v1/spaces/" + encodeURIComponent(name) + "/instances");
        const rows = itemsOf(answer);
        const counts = new Map();
        for (const i of rows) {
            const key = "Version " + String(i.version) + ", " + words(i.state);
            counts.set(key, (counts.get(key) ?? 0) + 1);
        }
        const summary = rows.length === 0
            ? h("p", null, "No instance runs.")
            : h("ul", null, ...Array.from(counts, ([label, n]) => h("li", null, String(n) + " × " + label)));
        mount(body, facts, h("h2", null, "Instances"), summary, rows.length === 0
            ? null
            : table(["Version", "State", "Slots in use", "Started"], rows.map((i) => [
                String(i.version),
                stateMark(i.state),
                String(i.slots_in_use) + " of " + String(i.slots),
                when(i.started_at),
            ])));
    }
    catch (e) {
        mount(body, facts, h("h2", null, "Instances"), failed(e));
    }
}
async function versionsTab(body, name) {
    mount(body, h("h2", null, "Versions"), h("p", { "aria-busy": "true" }, "Loading."));
    try {
        const answer = await call("/api/v1/spaces/" + encodeURIComponent(name) + "/versions");
        const rows = itemsOf(answer);
        mount(body, h("h2", null, "Versions"), rows.length === 0
            ? h("p", null, "No version yet.")
            : table(["Number", "Serving", "Made", "How", "Source", "Interpreter"], rows.map((v) => [
                String(v.number),
                v.active ? "Serving" : "",
                when(v.created_at),
                words(v.trigger),
                v.source ? bdi(sourceText(v.source)) : "",
                v.interpreter_version === null ? "" : bdi(v.interpreter_version),
            ])));
    }
    catch (e) {
        mount(body, h("h2", null, "Versions"), failed(e));
    }
}
function sourceText(source) {
    const commit = source.commit === undefined ? "" : source.commit.slice(0, 12);
    return [source.repository, source.ref, commit].filter((p) => p).join(" ");
}
async function deploymentsTab(body, name) {
    mount(body, h("h2", null, "Deployments"), h("p", { "aria-busy": "true" }, "Loading."));
    try {
        const answer = await call("/api/v1/spaces/" + encodeURIComponent(name) + "/deployments");
        const rows = itemsOf(answer);
        mount(body, h("h2", null, "Deployments"), rows.length === 0
            ? h("p", null, "No deployment yet.")
            : table(["Started", "State", "Phase", "Version", "By", "Ended", "Log"], rows.map((d) => [
                when(d.created_at),
                stateMark(d.state),
                d.phase === null ? "" : words(d.phase),
                d.version === null ? "" : String(d.version),
                bdi(d.user),
                when(d.finished_at),
                link(route("spaces", name, "deployments", d.id), "Open"),
            ])));
    }
    catch (e) {
        mount(body, h("h2", null, "Deployments"), failed(e));
    }
}
async function deploymentTab(body, name, id) {
    const back = link(route("spaces", name, "deployments"), "All deployments");
    const phases = h("ol", { class: "phases" });
    const log = h("pre", { class: "log", tabindex: "0", "aria-label": "Deployment log" });
    const result = h("p", { "aria-live": "polite" }, "Following the log.");
    mount(body, back, h("h2", null, "Deployment"), result, h("h3", null, "Phases"), phases, h("h3", null, "Log"), log);
    const controller = new AbortController();
    stopCurrent = () => controller.abort();
    const lines = [];
    try {
        await follow("/api/v1/deployments/" + encodeURIComponent(id) + "/log?follow=true", controller.signal, (frame) => {
            let data;
            try {
                data = JSON.parse(frame.data);
            }
            catch {
                return;
            }
            if (frame.event === "phase" && data.name !== undefined) {
                add(phases, h("li", null, words(data.name) + ": " + words(data.status ?? "")));
            }
            else if (frame.event === "line" && typeof data.text === "string") {
                lines.push(lineText(data.text));
                if (lines.length > MAX_LINES) {
                    lines.shift();
                }
                mount(log, lines.join("\n"));
            }
            else if (frame.event === "result") {
                const why = data.error?.message ? " " + visible(cut(data.error.message, 400)) : "";
                mount(result, "Ended: " + words(data.state ?? "") + "." + why);
            }
        });
        if (result.textContent === "Following the log.") {
            mount(result, "The log has ended.");
        }
    }
    catch (e) {
        if (!controller.signal.aborted) {
            mount(result, failureText(e));
        }
    }
}
function lineText(text) {
    return visible(cut(text, LINE_CUT));
}
function logsTab(body, name) {
    const lines = [];
    const log = h("pre", { class: "log", tabindex: "0", "aria-label": "Instance log" });
    const note = h("p", { "aria-live": "polite" }, "Connecting.");
    const search = h("input", { type: "text", id: "search", placeholder: "Text to find", "aria-label": "Find in the loaded lines" });
    let needle = "";
    const draw = () => {
        const shown = needle === "" ? lines : lines.filter((l) => l.includes(needle));
        mount(log, shown.length === 0 ? "Nothing to show." : shown.join("\n"));
    };
    on(search, {
        input: () => {
            needle = search.value;
            draw();
        },
    });
    const controller = new AbortController();
    stopCurrent = () => controller.abort();
    const stop = on(h("button", { type: "button" }, "Stop following"), {
        click: () => controller.abort(),
    });
    mount(body, h("h2", null, "Logs"), h("p", null, h("label", null, "Find in the lines loaded ", search), " ", stop), note, log);
    const run = async () => {
        try {
            mount(note, "Following. The newest " + String(MAX_LINES) + " lines are kept.");
            await follow("/api/v1/spaces/" + encodeURIComponent(name) + "/logs?follow=true&limit=200", controller.signal, (frame) => {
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
                lines.push(when(data.at) + " " + words(data.stream) + " " + lineText(data.text));
                if (lines.length > MAX_LINES) {
                    lines.shift();
                }
                draw();
            });
            mount(note, "The stream ended.");
        }
        catch (e) {
            mount(note, controller.signal.aborted ? "Stopped following." : failureText(e));
        }
    };
    draw();
    void run();
}
async function show() {
    if (stopCurrent !== null) {
        stopCurrent();
        stopCurrent = null;
    }
    const [first, name, tab, id] = routeParts();
    if (first === "spaces" && name !== undefined) {
        await spaceScreen(name, tab ?? "status", id ?? null);
    }
    else {
        await listScreen();
    }
    focusHeading();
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
function frame(user) {
    const app = document.getElementById("app");
    if (app === null) {
        return;
    }
    mount(app, h("header", { class: "top" }, h("a", { href: "#main", class: "skip" }, "Skip to the content"), link(route(), "Open Seat"), h("nav", { "aria-label": "The dashboard" }, h("ul", { class: "bar" }, h("li", null, "Signed in as ", bdi(user)), h("li", null, link(getHubOrigin() + "/", "Account pages")), h("li", null, on(h("button", { type: "button" }, "Sign out"), { click: () => signOut() }))))), h("main", { id: "main" }, h("div", { id: "view" })));
}
function problem(text, retry) {
    const app = document.getElementById("app");
    if (app === null) {
        return;
    }
    clearAttempts();
    mount(app, h("main", { id: "main" }, h("h1", null, "Open Seat dashboard"), h("p", { role: "alert", class: "problem" }, text), retry
        ? on(h("button", { type: "button" }, "Sign in again"), {
            click: () => {
                void goThroughTheHub();
            },
        })
        : null));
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
    }
    catch (e) {
        if (e.status !== 401) {
            problem(failureText(e), true);
        }
        return;
    }
    frame(me.name);
    whenTheRouteChanges(() => {
        void show();
    });
    await show();
}
void start();
