// Run with node scripts/test-gallery.cjs after installing playwright-core as in README.md.
// Hold specific IPC responses so these races don't depend on drive or network speed.
"use strict";

const assert = require("node:assert/strict");
const { assets, chromium, routeAssets } = require("./bench-gallery.cjs");

function controlResponses() {
  const test = (window.test = { folder: "A", limit: 3, hold: "", release: null, error: false });
  let mock;
  Object.defineProperty(window, "__TAURI__", {
    get: () => mock,
    set(value) {
      mock = value;
      const invoke = mock.core.invoke;
      mock.core.invoke = async (cmd, ...args) => {
        let result = await invoke(cmd, ...args);
        if (cmd === "view") result.folder = test.folder;
        if (cmd === "clips") {
          if (test.error) throw new Error("drive unavailable");
          result = result.slice(0, test.limit);
          for (const clip of result) {
            clip.thumb = "tile.jpg";
            clip.path = test.folder + "/" + clip.path;
          }
        }
        if (cmd === "recent") {
          for (const clip of result.clips) clip.path = test.folder + "/" + clip.path;
        }
        if (cmd === test.hold) {
          test.hold = "";
          await new Promise((resolve) => {
            test.release = () => {
              test.release = null;
              resolve();
            };
          });
        }
        return result;
      };
    },
  });
}

// The live WebView test checks the decoder. Here we control the playhead and simulate
// a slow index read while the user steps, drags the seek bar or closes the player.
async function checkFrameKeys(page, tiles) {
  const time = () => page.locator("#player-video").evaluate((v) => v.currentTime);
  const press = (key) => page.keyboard.press(key);
  await tiles.first().click();
  await page.evaluate(() => {
    Object.defineProperties(document.querySelector("#player-video"), {
      readyState: { configurable: true, value: 4 },
      currentTime: { configurable: true, writable: true, value: 0 },
      duration: { configurable: true, value: 20 },
    });
    test.hold = "frame_times";
  });
  await press(".");
  await page.waitForFunction(() => !!test.release);
  await press(".");
  await page.evaluate(() => test.release());
  assert.ok(Math.abs(await time() - 2 / 30) < 1e-5);
  await press(",");
  assert.ok(Math.abs(await time() - 1 / 30) < 1e-5);
  assert.equal(await page.evaluate(() => __mock.calls.filter((cmd) => cmd === "frame_times").length), 1);
  for (const close of [false, true]) {
    await page.evaluate(() => {
      document.querySelector("#player-video").currentTime = 10;
      test.hold = "frame_times";
    });
    await press(".");
    await page.waitForFunction(() => !!test.release);
    if (close) {
      await page.evaluate(() => Gallery.stop());
      await tiles.nth(1).click();
    }
    // A different clip at exactly the same time must still reject the old response.
    const nextTime = close ? 10 : 12;
    await page.evaluate((t) => {
      document.querySelector("#player-video").currentTime = t;
      test.release();
    }, nextTime);
    assert.equal(await time(), nextTime);
    await page.evaluate(() => Gallery.stop());
    if (!close) await tiles.first().click();
  }
  await page.evaluate(() => {
    const v = document.querySelector("#player-video");
    for (const k of ["readyState", "currentTime", "duration"]) delete v[k];
  });
}

async function check(browser, overlay) {
  const file = overlay ? "overlay.html" : "index.html";
  const page = await browser.newPage({ viewport: { width: 1040, height: 720 } });
  const errors = [];
  page.on("pageerror", (error) => errors.push(error.message));
  page.setDefaultTimeout(8000);
  try {
    await routeAssets(page, assets(null, file).files);
    await page.addInitScript(controlResponses);
    await page.goto("https://tape.test/" + file);
    const tiles = page.locator(".tile");
    if (overlay) {
      await page.locator('[data-pane-name="clips"]').click();
    } else {
      // A click on Recent must not start playback after navigating away.
      await page.evaluate(() => { test.hold = "clips"; });
      await page.locator("[data-open]").first().click();
      await page.waitForFunction(() => !!test.release);
      await page.locator('[data-tab-name="settings"]').click();
      await page.evaluate(() => test.release());
      await page.waitForFunction(() => document.querySelector(".game-pick")?.options[0]?.textContent === "All games (3)");
      assert.equal(await page.evaluate(() => Gallery.isOpen()), false);
      await page.locator('.nav-tab[data-tab-name="gallery"]').click();
    }
    await tiles.first().waitFor();
    await checkFrameKeys(page, tiles);
    await tiles.first().click();
    await page.evaluate(() => { test.hold = "clip_info"; });
    await page.locator("#player-trim-btn").click();
    await page.waitForFunction(() => !!test.release);
    await page.evaluate(() => Gallery.stop());
    await tiles.first().click();
    await page.locator("#player-trim-btn").click();
    await page.locator("#player-trim").waitFor();
    await page.evaluate(() => test.release());
    assert.equal(await page.evaluate(() => __mock.calls.filter((cmd) => cmd === "clip_info").length), 2);

    // Another window removes a clip. The open player stays put until closed.
    await page.evaluate(() => {
      test.limit = 2;
      __mock.emit("library-changed");
    });
    assert.equal(await page.evaluate(() => Gallery.isOpen()), true);
    assert.equal(await tiles.count(), 3);
    await page.evaluate(() => Gallery.stop());
    await page.waitForFunction(() => document.querySelectorAll(".tile").length === 2);

    // Switch folders while A is loading. A late response cannot restore A's
    // player or tiles, even if B fails and C is already visible.
    await tiles.first().click();
    await page.evaluate(() => {
      test.hold = "clips";
      test.old = Gallery.load();
    });
    await page.waitForFunction(() => !!test.release);
    await page.evaluate(async () => {
      test.folder = "B";
      test.error = true;
      await refresh();
    });
    assert.equal(await tiles.count(), 0);
    assert.equal(await page.evaluate(() => Gallery.isOpen()), false);
    await page.evaluate(async () => {
      test.folder = "C";
      test.error = false;
      await refresh();
    });
    await tiles.first().waitFor();
    await page.evaluate(async () => {
      test.release();
      await test.old;
    });
    assert.match(await tiles.first().getAttribute("data-play"), /^C\//);
    assert.equal(await page.evaluate(() => Cloud.source({ key: "abc" }, { start: 1.5, end: 4.25 })), "abc@v2-1500-4250");
    assert.deepEqual(errors, []);
    console.log(file, "passed frame keys, delayed reads, playback refresh, folder changes and selection keys");
  } finally {
    await page.close();
  }
}

(async () => {
  const browser = await chromium.launch({ channel: "msedge", headless: true });
  try {
    await check(browser, false);
    await check(browser, true);
  } finally {
    await browser.close();
  }
})().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
