// glue.mjs refuses what §3.5 of the frontend design refuses, and lists the rest.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

// Runs the check over a glue with these imports and this text after them.
function glue(imports, rest = "") {
  const dir = mkdtempSync(join(tmpdir(), "glue-"));
  try {
    const file = join(dir, "app.js");
    writeFileSync(file, `export function start() {
    wasm.start();
}
function __wbg_get_imports() {
    const import0 = {
        __proto__: null,
${imports}
        __wbindgen_init_externref_table: function() {
            table.grow(4);
        },
    };
    return { __proto__: null, "./app_bg.js": import0 };
}
${rest}`);
    const script = fileURLToPath(new URL("glue.mjs", import.meta.url));
    const { status, stdout, stderr } = spawnSync(process.execPath, [script, file], { encoding: "utf8" });
    return { status, stdout, stderr };
  } finally {
    rmSync(dir, { recursive: true });
  }
}

const one = (name, body) => `        __wbg_${name}_0123456789abcdef: function() { return handleError(function (arg0, arg1, arg2) {
            ${body}
        }, arguments); },`;
const FINE = one("createElement", "const ret = arg0.createElement(getStringFromWasm0(arg1, arg2));");

test("the imports and the one export are listed, sorted", () => {
  const { status, stdout, stderr } = glue([FINE, one("add", "arg0.add(getStringFromWasm0(arg1, arg2));")].join("\n"));
  assert.equal(stderr, "");
  assert.equal(status, 0);
  assert.equal(stdout, "export start\nimport add: arg0.add(\nimport createElement: arg0.createElement(\nimport init_externref_table: table.grow(\n");
});

test("a second export is refused", () => {
  assert.match(glue(FINE, "export function more() {}\n").stderr, /export more/);
  assert.match(glue(FINE, "export class Sink {}\n").stderr, /export Sink/);
  assert.match(glue(FINE, "export { initSync, __wbg_init as default };\n").stderr, /export initSync/);
  assert.match(glue(FINE, "export default 1;\n").stderr, /export default/);
});

test("each import that the design refuses is refused", () => {
  for (const [name, body] of [
    ["set", "const ret = Reflect.set(arg0, arg1, arg2);"],
    ["get", "const ret = Reflect.get(arg0, arg1);"],
    ["deleteProperty", "const ret = Reflect.deleteProperty(arg0, arg1);"],
    ["get", "const ret = arg0[arg1];"],
    ["set", "arg0[arg1] = arg2;"],
    ["get", "const ret = arg0[getStringFromWasm0(arg1, arg2)];"],
    ["defineProperty", "const ret = Object.defineProperty(arg0, arg1, arg2);"],
    ["set_innerHTML", "arg0.innerHTML = getStringFromWasm0(arg1, arg2);"],
    ["insertAdjacentHTML", "arg0.insertAdjacentHTML(getStringFromWasm0(arg1, arg2), arg2);"],
    ["write", "arg0.write(getStringFromWasm0(arg1, arg2));"],
    ["eval", "const ret = eval(getStringFromWasm0(arg0, arg1));"],
    ["newnoargs", "const ret = new Function(getStringFromWasm0(arg0, arg1));"],
    ["open", "const ret = arg0.open(getStringFromWasm0(arg1, arg2));"],
    ["postMessage", "arg0.postMessage(arg1);"],
    ["new", "const ret = new Worker(getStringFromWasm0(arg0, arg1));"],
    ["importScripts", "importScripts(getStringFromWasm0(arg0, arg1));"],
    ["setAttributeNS", "arg0.setAttributeNS(arg1, arg2);"],
  ]) {
    const { status, stderr } = glue([FINE, one(name, body)].join("\n"));
    assert.equal(status, 1, body);
    assert.match(stderr, new RegExp(`refused: import ${name}`), body);
  }
});

test("a storage has one getter", () => {
  const getter = (n) => one("sessionStorage", "const ret = arg0.sessionStorage;").replace("0123", n);
  assert.equal(glue(getter("0123")).status, 0);
  assert.equal(glue([getter("0123"), getter("4567")].join("\n")).status, 1);
});

test("a glue whose imports cannot be read is refused", () => {
  const { status, stderr } = glue("        other: (arg0) => arg0,");
  assert.equal(status, 1);
  assert.match(stderr, /cannot read/);
});
