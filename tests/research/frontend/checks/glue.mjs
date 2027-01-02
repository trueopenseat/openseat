// The check of the glue (§3.5): lists what the module may call in the page, and
// fails on what the design refuses whatever an allow-list says.
//
//   node checks/glue.mjs <app.js>
//
// It prints a line for each export, each class of the glue and each import,
// sorted: the import's name as wasm-bindgen gives it, without its hash, and the
// first thing of the page that it touches.
import { readFileSync } from "node:fs";

const REFUSED = [
  [/\bReflect\b/, "Reflect"],
  [/\bdefineProperty\b|\bsetPrototypeOf\b/, "a property made by name"],
  [/\b(?:arg\d+|getObject\(arg\d+\))\s*\[/, "a property by a name given at run time"],
  [/\.\w*HTML\w*\s*(?:=(?!=)|\()/, "markup from a string"],
  [/\.write(?:ln)?\(/, "write"],
  [/\beval\b/, "eval"],
  [/\bFunction\(/, "Function as a constructor"],
  [/\.open\(/, "open"],
  [/\bpostMessage\b/, "postMessage"],
  [/\b(?:Shared|Service)?Worker\b/, "Worker"],
  [/\bimportScripts\b/, "importScripts"],
  [/\bsetAttribute(?:Node)?NS\b/, "setAttributeNS"],
];
const EXPORTS = ["start"];
// Of each of these, one import: the getter that one file of ours uses.
const ONE_EACH = ["localStorage", "sessionStorage"];

const file = process.argv[2];
if (file === undefined) {
  console.error("usage: node checks/glue.mjs <app.js>");
  process.exit(2);
}
const text = readFileSync(file, "utf8");
const lines = new Set();
const problems = [];

// ---- exports ---------------------------------------------------------------
for (const [, what] of text.matchAll(/^export\s+(.*)$/gm)) {
  const names = /^(?:async\s+)?(?:function\*?|class|const|let|var)\s+(\w+)/.exec(what)?.slice(1)
    ?? /^\{([^}]*)\}/.exec(what)?.[1].split(",").map((n) => n.trim().split(/\s+/)[0])
    ?? [what.split(/\W/)[0] || what];
  for (const name of names) {
    lines.add(`export ${name}`);
    if (!EXPORTS.includes(name)) {
      problems.push(`refused: export ${name}`);
    }
  }
}
for (const [, name] of text.matchAll(/^class\s+(\w+)/gm)) {
  lines.add(`class ${name}`);
}

// ---- imports ---------------------------------------------------------------
// The object that `__wbg_get_imports` gives the module: each import begins at
// eight spaces.
const table = /^function __wbg_get_imports\(.*?\) \{\n {4}const import0 = \{\n([\s\S]*?)^ {4}\};\n/m.exec(text)?.[1] ?? "";
const parts = table.replace(/^\s*\/\/.*\n/gm, "").split(/^ {8}(?=[^\s}])/m).slice(1);
// One table, of this module alone.
if ((text.match(/\bimport\d+ = \{/g) ?? []).length !== 1) {
  problems.push("cannot read the imports: there is more than one table of them");
}
const counts = new Map();
for (const part of parts) {
  const name = /^"?((?:__wbg_|__wbindgen_)\w+)"?: function/.exec(part)?.[1];
  if (name === undefined) {
    if (!part.startsWith("__proto__: null,")) {
      problems.push(`cannot read the import: ${part.split("\n")[0]}`);
    }
    continue;
  }
  const stem = name.replace(/^(?:__wbg_+)?(?:wbindgen_|__wbindgen_)?/, "").replace(/_[0-9a-f]{16}$/, "");
  // Without its first line, which is the function's head.
  const body = part.slice(part.indexOf("\n") + 1);
  const touches =
    /instanceof \w+|new [\w.]+\(|Reflect\.\w+\(|typeof\s*\(?\w+|(?:arg\d+|obj)\.(?:\w+\.)*\w+(?:\(| = )?|\barg\d+\s*\[[^\]]*\]|\b(?!handleError|getStringFromWasm0|getDataViewMemory0|isLikeNone|passStringToWasm0)[a-zA-Z_$][\w$]*(?:\.[\w$]+)*\(/.exec(body)?.[0]
    ?? body.trim().split("\n")[0];
  // A closure of ours, handed to the page: its name is long and has hashes.
  const touched = touches.replace(/^(?:make\w*Closure|wasm_bindgen_\w+)\($/, "a closure of the module");
  lines.add(`import ${stem}: ${touched}`);
  for (const [pattern, why] of REFUSED) {
    if (pattern.test(body)) {
      problems.push(`refused: import ${stem} (${why})`);
    }
  }
  for (const storage of ONE_EACH) {
    if (new RegExp(`\\b${storage}\\b`).test(body)) {
      counts.set(storage, (counts.get(storage) ?? 0) + 1);
    }
  }
}
if (lines.size === 0 || parts.length < 2) {
  problems.push("cannot read the imports of the glue");
}
for (const [storage, count] of counts) {
  if (count > 1) {
    problems.push(`refused: ${count} imports of ${storage}`);
  }
}

console.log([...lines].sort().join("\n"));
for (const problem of problems) {
  console.error(problem);
}
process.exitCode = problems.length === 0 ? 0 : 1;
