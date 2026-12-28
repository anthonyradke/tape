// Windows, with Edge installed. See "Testing" in README.md.
// Measure the real gallery JS and synchronous layout. Supply a synthetic library in memory
// so file reads, IPC and video decoding don't affect the comparison.
"use strict";

const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");
const root = path.resolve(__dirname, "..");
const { chromium } = require(require.resolve("playwright-core", { paths: [root, path.join(root, "target/qa")] }));
const count = Number(process.argv[3] || 10000);
const rounds = Number(process.argv[4] || 3);
assert.ok(Number.isSafeInteger(count) && count >= 3 && Number.isSafeInteger(rounds) && rounds > 0);

function git(...args) {
  return execFileSync("git", args, { cwd: root, encoding: "utf8" });
}

function assets(ref, page = "index.html") {
  const sha = ref && git("rev-parse", "--verify", "--end-of-options", ref + "^{commit}").trim();
  const read = (file) => sha ? git("show", sha + ":" + file) : fs.readFileSync(path.join(root, file), "utf8");
  const files = new Map([["mock.js", read("scripts/ui-mock.js")]]);
  const html = read("app/ui/" + page).replace('<script src="shared.js">', '<script src="mock.js"></script><script src="shared.js">');
  files.set(page, html);
  for (const [, name] of html.matchAll(/(?:src|href)="([\w.-]+\.(?:css|js))"/g)) {
    if (!files.has(name)) files.set(name, read("app/ui/" + name));
  }
  return { label: ref || "working tree", files, samples: [] };
}

function median(values) {
  const sorted = [...values].sort((a, b) => a - b);
  const i = Math.floor(sorted.length / 2);
  return (sorted[i] + sorted[sorted.length - 1 - i]) / 2;
}

async function routeAssets(page, files) {
  await page.route("**/*", (route) => {
    const file = new URL(route.request().url()).pathname.slice(1);
    if (!files.has(file)) return route.abort();
    const type = file.endsWith(".css") ? "text/css" : file.endsWith(".js") ? "text/javascript" : "text/html";
    return route.fulfill({ body: files.get(file), contentType: type + "; charset=utf-8" });
  });
}

async function measure(browser, { files }) {
  const page = await browser.newPage({ viewport: { width: 1040, height: 720 } });
  const errors = [];
  page.on("pageerror", (error) => errors.push(error.message));
  try {
    await routeAssets(page, files);
    await page.addInitScript((n) => {
      const library = Array.from({ length: n }, (_, i) => ({
        name: `Game ${i % 17} - ${i}${i % 3 ? ".DVR" : ""}.mp4`,
        game: "Game " + (i % 17), path: "v/" + i + ".mp4", kind: i % 3 ? "clip" : "recording",
        key: i.toString(16).padStart(16, "0"), modified: 1775000000000 - i * 60000,
        starred: i % 7 === 0, bytes: (i % 31 + 1) * 12345678, thumb: null, seconds: 10 + i % 600,
        unfinished: i % 3 ? false : null,
      }));
      let mock;
      Object.defineProperty(window, "__TAURI__", {
        get: () => mock,
        set(value) {
          mock = value;
          const invoke = mock.core.invoke;
          mock.core.invoke = async (cmd, ...args) => cmd === "clips" ? library : invoke(cmd, ...args);
        },
      });
    }, count);
    await page.goto("https://tape.test/index.html?cloud=off");
    await page.waitForFunction(() => typeof view !== "undefined" && view && typeof Gallery !== "undefined");
    const result = await page.evaluate(async () => {
      Gallery.sleep(true);
      const start = performance.now();
      document.body.dataset.tab = "gallery";
      await Gallery.load();
      let grid = document.querySelector(".grid");
      const full = grid.scrollHeight;
      const open = performance.now() - start;
      const tiles = grid.querySelectorAll(".tile").length;
      const filters = [];
      for (let i = 0; i < 6; i++) {
        const kind = i % 2 ? "all" : "clip";
        const button = document.querySelector(`[data-kind="${kind}"]`);
        const before = performance.now();
        button.click();
        // Older revisions replace the entire grid when a filter changes.
        grid = document.querySelector(".grid");
        const height = grid.scrollHeight;
        filters.push(performance.now() - before);
        const first = grid.querySelector(".tile").dataset.play;
        if (first !== (i % 2 ? "v/0.mp4" : "v/1.mp4") || (i % 2 && height !== full)) {
          throw new Error("Unexpected filter result for " + kind);
        }
        await new Promise(requestAnimationFrame);
      }
      return { open, tiles, filters };
    });
    assert.deepEqual(errors, []);
    if (files.has("clip-grid.js") && count > 100) {
      assert.ok(result.tiles > 0 && result.tiles < 100, "only rows near the viewport should be mounted");
    }
    return result;
  } finally {
    await page.close();
  }
}

async function main() {
  const revisions = [assets()];
  if (process.argv[2] && process.argv[2] !== "current") revisions.unshift(assets(process.argv[2]));
  const browser = await chromium.launch({ channel: "msedge", headless: true });
  try {
    console.log(`Edge ${browser.version()}, ${count} clips, 1040x720, ${rounds} rounds, medians in ms`);
    for (let i = 0; i < rounds; i++) {
      const order = i % 2 ? [...revisions].reverse() : revisions;
      for (const revision of order) revision.samples.push(await measure(browser, revision));
    }
    for (const { label, samples } of revisions) {
      const open = median(samples.map((s) => s.open));
      const filter = median(samples.flatMap((s) => s.filters));
      console.log(`${label}: open ${open.toFixed(2)}, filter ${filter.toFixed(2)}, ${samples[0].tiles} mounted tiles`);
    }
  } finally {
    await browser.close();
  }
}

module.exports = { assets, chromium, routeAssets };

if (require.main === module) main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
