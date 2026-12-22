// Builds the dashboard: `tsc` over src/ makes out/app.js; that, the two style
// sheets (the theme's tokens and the dashboard's own) and the page are copied
// to crates/openseat-hub/dashboard/, where the Hub embeds them. `--check` builds to a temporary place and fails if the
// copies in the repository differ.
//
// The one tool is the pinned `typescript` of package-lock.json, installed
// with `npm ci --ignore-scripts` (see docs/dashboard-build.md).
import { execFileSync } from "node:child_process";
import { cpSync, existsSync, readFileSync, rmSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const target = join(here, "..", "crates", "openseat-hub", "dashboard");
const check = process.argv.includes("--check");
const tsc = join(here, "node_modules", "typescript", "bin", "tsc");
if (!existsSync(tsc)) {
  console.error("typescript is not installed: run `npm ci --ignore-scripts` in dashboard/");
  process.exit(2);
}
const pinned = JSON.parse(readFileSync(join(here, "package.json"), "utf8")).devDependencies.typescript;
const installed = JSON.parse(readFileSync(join(here, "node_modules", "typescript", "package.json"), "utf8")).version;
if (pinned !== installed) {
  console.error(`typescript ${installed} is installed, ${pinned} is pinned`);
  process.exit(2);
}
rmSync(join(here, "out"), { recursive: true, force: true });
execFileSync(process.execPath, [tsc, "-p", here], { stdio: "inherit" });
const files = [
  [join(here, "out", "app.js"), "app.js"],
  [join(here, "static", "tokens.css"), "tokens.css"],
  [join(here, "static", "app.css"), "app.css"],
  [join(here, "static", "index.html"), "index.html"],
];
if (check) {
  let differs = false;
  for (const [from, name] of files) {
    const a = readFileSync(from);
    const b = existsSync(join(target, name)) ? readFileSync(join(target, name)) : null;
    if (b === null || !a.equals(b)) {
      console.error(`${name} in crates/openseat-hub/dashboard/ is not what the build makes`);
      differs = true;
    }
  }
  process.exit(differs ? 1 : 0);
}
for (const [from, name] of files) {
  cpSync(from, join(target, name));
}
console.log("built " + files.map(([, name]) => name).join(", "));
