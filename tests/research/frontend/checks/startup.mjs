// M9: the start of the page in Chromium, over 10 Mbit/s with 40 ms of latency
// and an empty cache.
//
//   node checks/startup.mjs --dir <an output of build.sh> [--pad <bytes>]
//     [--runs 10] [--compile-for <raw bytes>]
//
// A line for each run: milliseconds from the navigation to the first heading,
// from the arrival of the module's last byte to the first heading, and from the
// navigation to the list of spaces, through the exchange. `--pad` makes the
// module larger by bytes that do not compress; they are not compiled, so
// `--compile-for` measures the time to compile the real module, scales it to
// that size, and adds it to the medians.
import { statSync } from "node:fs";
import { join } from "node:path";
import { launch, options, serve } from "./browser.mjs";

const given = options({
  pad: { type: "string", default: "0" },
  runs: { type: "string", default: "10" },
  "compile-for": { type: "string", default: "0" },
});
if (given.browser !== "chromium") {
  throw new Error("only Chromium can be slowed down here");
}
const server = await serve("--dir", given.dir, "--pad", given.pad);
const browser = await launch("chromium");
const median = (all) => {
  const sorted = [...all].sort((a, b) => a - b);
  const half = sorted.length >> 1;
  return sorted.length % 2 === 1 ? sorted[half] : (sorted[half - 1] + sorted[half]) / 2;
};

async function slow(page) {
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Network.enable");
  await cdp.send("Network.emulateNetworkConditions", {
    offline: false, latency: 40, downloadThroughput: 10_000_000 / 8, uploadThroughput: 10_000_000 / 8,
  });
}

async function run() {
  // A context of its own has an empty cache.
  const context = await browser.newContext({ viewport: { width: 1280, height: 800 } });
  try {
    const page = await context.newPage();
    await slow(page);
    const seen = [];
    page.on("console", (message) => {
      if (message.text().startsWith("probe ")) {
        seen.push(JSON.parse(message.text().slice(6)));
      }
    });
    // Each page says when its headings came and when the module had arrived, on
    // its own clock, which starts at the navigation.
    await page.addInitScript(() => {
      const say = (what, at) => console.log(`probe ${JSON.stringify({ what, at, origin: performance.timeOrigin })}`);
      let last = "";
      new MutationObserver(() => {
        const heading = document.querySelector("h1")?.textContent ?? "";
        if (heading !== last) {
          last = heading;
          say(heading, performance.now());
        }
      }).observe(document, { childList: true, subtree: true });
      new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) {
          if (entry.name.endsWith(".wasm")) {
            say("module", entry.responseEnd);
          }
        }
      }).observe({ type: "resource", buffered: true });
    });
    await page.goto(`${server.dashboard}/`, { waitUntil: "commit" });
    await page.getByRole("heading", { name: "Spaces", level: 1 }).waitFor({ timeout: 60_000 });
    await page.waitForTimeout(50);
    const first = seen.find((s) => s.what === "OpenSeat dashboard");
    const module = seen.find((s) => s.what === "module" && s.origin === first.origin);
    const spaces = seen.find((s) => s.what === "Spaces");
    return { heading: first.at, after: first.at - module.at, spaces: spaces.origin + spaces.at - first.origin };
  } finally {
    await context.close();
  }
}

// The time to compile the whole module, without the network and the padding.
async function compile() {
  const plain = await serve("--dir", given.dir);
  const context = await browser.newContext();
  try {
    const page = await context.newPage();
    await page.route(`${plain.hub}/**`, (route) => route.fulfill({ status: 204 }));
    await page.goto(`${plain.dashboard}/`);
    return median(await page.evaluate(async () => {
      const address = document.querySelector('meta[name="openseat-wasm"]').content;
      const bytes = await (await fetch(address)).arrayBuffer();
      const times = [];
      for (let i = 0; i < 10; i++) {
        // One changed byte of a custom section, so that no compiled copy is used.
        const own = new Uint8Array(bytes.byteLength + 4);
        own.set(new Uint8Array(bytes));
        own.set([0, 2, 1, 97 + i], bytes.byteLength);
        const began = performance.now();
        await WebAssembly.compile(own);
        times.push(performance.now() - began);
      }
      return times;
    }));
  } finally {
    await context.close();
    plain.stop();
  }
}

const ms = (n) => `${Math.round(n)} ms`;
try {
  const runs = [];
  for (let i = 0; i < Number(given.runs); i++) {
    const one = await run();
    runs.push(one);
    console.log(`run ${i + 1}: first heading ${ms(one.heading)}, after the module ${ms(one.after)}, spaces ${ms(one.spaces)}`);
  }
  const heading = median(runs.map((r) => r.heading));
  const after = median(runs.map((r) => r.after));
  console.log(`median: first heading ${ms(heading)}, after the module ${ms(after)}, spaces ${ms(median(runs.map((r) => r.spaces)))}`);
  console.log(`slowest: first heading ${ms(Math.max(...runs.map((r) => r.heading)))}, after the module ${ms(Math.max(...runs.map((r) => r.after)))}`);
  const real = statSync(join(given.dir, "site/app.wasm")).size;
  const took = await compile();
  const more = took * Number(given["compile-for"]) / real;
  console.log(`compiling the real module of ${real} bytes takes ${took.toFixed(1)} ms; for ${given["compile-for"]} bytes, ${more.toFixed(1)} ms more`);
  const pass = heading + more <= 1000 && after + more <= 300;
  console.log(`decided on: first heading ${ms(heading + more)} (at most 1000), after the module ${ms(after + more)} (at most 300): ${pass ? "pass" : "FAIL"}`);
  process.exitCode = pass ? 0 : 1;
} finally {
  await browser.close();
  server.stop();
}
