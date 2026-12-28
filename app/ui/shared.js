// What the main window and the overlay have in common: the app's view, setting controls, and the
// gallery with its player. Each page defines render(), called when the view changes.
"use strict";

const { invoke, convertFileSrc } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = (id) => document.getElementById(id);

const FPS = [30, 60, 120, 144, 165, 240];
const HEIGHTS = [[2160, "2160p (4K)"], [1440, "1440p (2K)"], [1080, "1080p"], [720, "720p"]];
const LENGTHS = [[30, "30 seconds"], [60, "1 minute"], [120, "2 minutes"], [300, "5 minutes"], [600, "10 minutes"], [900, "15 minutes"], [1200, "20 minutes"]];
const SHORT_LENGTHS = [[15, "15 seconds"], [30, "30 seconds"], [60, "1 minute"]];
// "30 s" under a minute, "1:30" from there, as the save buttons say it.
const span = (seconds) => (seconds < 60 ? `${Math.floor(seconds)} s` : clock(seconds));
const CODECS = [["h264", "H.264", "plays everywhere"], ["hevc", "HEVC", "smaller files, less widely playable"], ["av1", "AV1", "smallest files, newest GPUs only"]];
const PRESETS = [["fast", "Fast"], ["balanced", "Balanced"], ["quality", "Quality"]];
const METHODS = [["auto", "Automatic"], ["duplication", "Desktop Duplication"], ["graphics", "Windows Graphics Capture"]];
const KEYS = [["saveClip", "Save clip"], ["shortClip", "Save short clip"], ["shareClip", "Save and copy link"], ["toggleRecording", "Record"], ["marker", "Add marker"], ["toggleReplay", "Instant replay"], ["overlay", "Overlay"]];

let view = null;
let toastTimer = 0;

function esc(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
}

function clock(seconds) {
  const s = Math.floor(seconds);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const pad = (n) => String(n).padStart(2, "0");
  return h ? `${h}:${pad(m)}:${pad(s % 60)}` : `${m}:${pad(s % 60)}`;
}

// What went wrong in the last few minutes, or nothing when nothing did: a dropped frame an hour ago
// isn't worth a line. Never a popup, just this under the status.
function qualityText(s) {
  const q = s.quality;
  if (!q || !(s.replayOn || s.recording)) return "";
  const r = q.recent;
  const count = (n, one, many) => (n ? `${n} ${n === 1 ? one : many}` : "");
  const parts = [
    count(r.droppedFrames, "dropped frame", "dropped frames"),
    count(r.lateFrames, "slow frame", "slow frames"),
    count(r.systemGlitches, "game audio glitch", "game audio glitches"),
    count(r.micGlitches, "mic glitch", "mic glitches"),
    count(r.slowDisk, "time the disk fell behind", "times the disk fell behind"),
  ].filter(Boolean);
  if (!parts.length) return "";
  return `${parts.join(", ")} in the last ${Math.max(1, Math.round(q.recentSeconds / 60))} min`;
}

function bytes(n) {
  if (n >= 1e12) return `${(n / 1e12).toFixed(1)} TB`;
  if (n >= 1e9) return `${(n / 1e9).toFixed(1)} GB`;
  if (n >= 1e6) return `${Math.round(n / 1e6)} MB`;
  return `${Math.round(n / 1e3)} KB`;
}

const localTime = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
const localDay = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" });
function when(ms) {
  const d = new Date(ms);
  const today = new Date().toDateString() === d.toDateString();
  return `${today ? "Today" : localDay.format(d)}, ${localTime.format(d)}`;
}

function toast(text, bad) {
  const t = $("toast");
  t.textContent = text;
  t.className = bad ? "toast show bad" : "toast show";
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => (t.className = "toast"), bad ? 6000 : 2500);
}

// ---------- settings ----------

const select = (key, options, value, disabled) =>
  `<select data-key="${key}" ${disabled ? "disabled" : ""}>${options
    .map(([v, label, off]) => `<option value="${esc(v)}" ${String(v) === String(value) ? "selected" : ""} ${off ? "disabled" : ""}>${esc(label)}</option>`)
    .join("")}</select>`;

const seg = (key, options, value, disabled) =>
  `<div class="seg">${options
    .map(([v, label]) => `<button data-seg="${key}" data-value="${v}" class="${v === value ? "on" : ""}" ${disabled ? "disabled" : ""}>${label}</button>`)
    .join("")}</div>`;

const toggle = (key, on, label) =>
  `<button class="toggle ${on ? "on" : ""}" data-toggle="${key}" role="switch" aria-checked="${!!on}" aria-label="${esc(label)}"></button>`;

const row = (label, control) => `<div class="row"><div class="label">${label}</div><div class="control">${control}</div></div>`;

const range = (key, min, max, step, unit, label) =>
  `<input type="range" data-range="${key}" min="${min}" max="${max}" step="${step}" value="${view.settings[key]}" aria-label="${label}"><span class="num" id="n-${key}">${view.settings[key]}${unit}</span>`;

function deviceOptions(devices, value, offLabel) {
  const options = [["default", "Windows default"], ...devices.map((d) => [d.id, d.name]), ["", offLabel]];
  // Keep a saved device on the list while it's unplugged, so opening this doesn't change it.
  if (value && value !== "default" && !devices.some((d) => d.id === value)) options.splice(1, 0, [value, "Saved device (not connected)"]);
  return options;
}

const currentMonitor = () => {
  const { settings: s, probe: p } = view;
  return p.monitors.find((m) => m.id === s.monitor) || p.monitors.find((m) => m.primary) || p.monitors[0];
};

// Every monitor whose replay is kept, the main one first, as `kept_monitors` in settings.rs has
// it. `live` is the engine's report on it, once there is one.
function keptMonitors() {
  const { settings: s, probe: p } = view;
  const main = currentMonitor();
  if (!main) return [];
  const live = new Map((view.status.monitors || []).map((m) => [m.id, m]));
  const ids = [main.id, ...s.replayMonitors.filter((id) => id !== main.id)];
  return ids.map((id, i) => ({ id, name: p.monitors.find((m) => m.id === id)?.name || "Monitor (not connected)", main: i === 0, live: live.get(id) }));
}

// The monitors Save clip takes a clip from, as `save_from` in settings.rs has it.
function saveFrom() {
  const kept = keptMonitors().map((m) => m.id);
  const chosen = view.settings.saveMonitors.filter((id) => kept.includes(id));
  return chosen.length ? chosen : kept.slice(0, 1);
}

// How long a clip saved now would be: the longest of the monitors picked.
function clipSecondsPicked(status) {
  const picked = saveFrom();
  const from = (status.monitors || []).filter((m) => picked.includes(m.id)).map((m) => m.clipSeconds);
  return from.length ? Math.max(...from) : status.clipSeconds;
}

// The "Save from" buttons, one per monitor kept, for when there's more than one to pick from.
// `monitorPickerUpdate` keeps their lengths current without rebuilding them under a click.
function monitorPicker() {
  const kept = keptMonitors();
  if (kept.length < 2) return "";
  const picked = saveFrom();
  return `<div class="mon-pick" role="group" aria-label="Save from">${kept
    .map((m) => {
      const on = picked.includes(m.id);
      return `<button class="mon ${on ? "on" : ""}" data-save-from="${esc(m.id)}" aria-pressed="${on}">${esc(m.name)}<small data-mon-len="${esc(m.id)}"></small></button>`;
    })
    .join("")}</div>`;
}

function monitorPickerUpdate(status) {
  for (const el of document.querySelectorAll("[data-mon-len]")) {
    const m = (status.monitors || []).find((x) => x.id === el.dataset.monLen);
    const trouble = !status.replayOn ? "" : !m ? "Starting" : m.problem || (!m.running ? "Starting" : "");
    el.textContent = !status.replayOn ? "" : trouble ? "!" : span(Math.min(m.clipSeconds, status.replayTarget));
    el.className = trouble ? "warn" : "";
    el.parentElement.title = trouble || (m ? `A clip from ${m.name} now would be ${span(Math.min(m.clipSeconds, status.replayTarget))}` : "");
  }
}

// Picking a monitor to save from, or unpicking one. At least one stays picked.
document.addEventListener("click", (e) => {
  const button = e.target.closest("[data-save-from]");
  if (!button) return;
  const id = button.dataset.saveFrom;
  const picked = saveFrom();
  const next = picked.includes(id) ? picked.filter((x) => x !== id) : [...picked, id];
  if (!next.length) return;
  const order = keptMonitors().map((m) => m.id);
  save((s) => (s.saveMonitors = next.sort((a, b) => order.indexOf(a) - order.indexOf(b))));
});

// The largest frame the GPU's encoder takes for the chosen format, from the probe, if it said.
const codecLimit = () => view.probe.limits?.find((l) => l.codec === view.settings.codec);

// The frame a resolution setting asks for on the current monitor, before any encoder limit: the
// same sum as `output_size` in settings.rs.
function wantedSize(resolution) {
  const m = currentMonitor();
  if (!m) return null;
  if (!resolution) return [m.width, m.height];
  const short = Math.max(1, Math.min(m.width, m.height));
  return [Math.floor((m.width * resolution) / short), Math.floor((m.height * resolution) / short)];
}

const tooLarge = (resolution) => {
  const limit = codecLimit();
  const size = wantedSize(resolution);
  return !!(limit && size && (size[0] > limit.maxWidth || size[1] > limit.maxHeight));
};

const codecName = () => (CODECS.find(([v]) => v === view.settings.codec) || [])[1] || view.settings.codec;

// Sizes go by the monitor's short edge, so these mean the same on one turned on its side. Sizes the
// chosen format can't encode here are greyed out, except the one already set.
function heightOptions() {
  const s = view.settings;
  const current = currentMonitor();
  const short = current ? Math.min(current.width, current.height) : 0;
  const native = current ? `Monitor, ${current.width}×${current.height}` : "Monitor";
  const heights = [[0, native], ...HEIGHTS.filter(([h]) => h !== short)];
  if (s.resolution && !heights.some(([h]) => h === s.resolution)) heights.push([s.resolution, `${s.resolution}p`]);
  return heights.map(([h, label]) => (tooLarge(h) ? [h, `${label}, too large for ${codecName()}`, h !== s.resolution] : [h, label]));
}

// Said wherever the resolution can be changed, since more pixels here isn't more picture. Also says
// when the encoder can't take the size set, which the engine then scales down to fit.
function upscaleNote() {
  const s = view.settings;
  const current = currentMonitor();
  const limit = codecLimit();
  if (limit && tooLarge(s.resolution)) {
    const [w, h] = wantedSize(s.resolution);
    const scale = Math.min(limit.maxWidth / w, limit.maxHeight / h);
    const fit = [Math.floor(w * scale) & ~1, Math.floor(h * scale) & ~1];
    return `<p class="note warn">${esc(codecName())} on this GPU goes up to ${limit.maxWidth}×${limit.maxHeight}, so this is recorded at ${fit[0]}×${fit[1]}. Pick a smaller size or another format.</p>`;
  }
  if (!current || s.resolution <= Math.min(current.width, current.height)) return "";
  return `<p class="note">Upscaled from ${current.width}×${current.height}. Files get larger and the picture gains no detail, but sites like YouTube keep higher resolutions at better quality. Raise the bitrate to match.</p>`;
}

function renderReplaySwitch() {
  const on = view.settings.replay;
  const key = view.settings.hotkeys.toggleReplay;
  const el = $("t-replay");
  el.classList.toggle("on", on);
  el.setAttribute("aria-checked", on);
  el.title = `Turn instant replay ${on ? "off" : "on"}${key ? ` (${key})` : ""}`;
}

let confirmed = null; // the settings as the app last gave them
const unsaved = []; // changes it hasn't confirmed yet, oldest first
let saving = Promise.resolve();
let answered = 0; // saves it has answered
let viewsAsked = 0; // refreshes, numbered
let viewsShown = 0; // the newest one shown

function withChanges(settings, changes) {
  const next = structuredClone(settings);
  for (const change of changes) change(next);
  return next;
}

function adopt(next) {
  const moved = view && view.folder !== next.folder;
  view = next;
  confirmed = next.settings;
  view.settings = withChanges(confirmed, unsaved); // a change still waiting stays shown
  if (moved) Gallery.changeFolder();
  Cloud.follow(confirmed);
  render();
}

async function refresh() {
  const mine = ++viewsAsked;
  for (;;) {
    const before = answered;
    const next = await invoke("view");
    if (mine < viewsShown) return; // a newer one got here first
    if (!unsaved.length && before === answered) {
      viewsShown = mine;
      return adopt(next);
    }
    await saving; // this may be from before a save, so ask again once they're all in
  }
}

// Shown right away and sent in turn, each change on top of what the app last confirmed, so two made
// quickly can't undo each other. `change` runs more than once: it can only depend on the settings.
function save(change) {
  unsaved.push(change);
  view.settings = withChanges(view.settings, [change]);
  const saved = saving.then(async () => {
    let next;
    try {
      next = await invoke("save_settings", { settings: withChanges(confirmed, [change]) });
    } catch (err) {
      toast(String(err), true);
      next = { ...view, settings: confirmed };
    }
    answered++;
    unsaved.shift();
    adopt(next);
  });
  saving = saved.catch(() => {}); // or one that goes wrong would stop all the ones after it
  return saved;
}

// Whether the settings in `box` can be redrawn now. Not while someone's using them: that would close
// an open list, retype a field or lose a click halfway. `draw` then runs once they're done.
// `held` is for anything else that has to finish first.
function settingsGuard(box, draw, held = () => false) {
  let skipped = false;
  let pressing = false;
  const busy = () => pressing || held() || (box.contains(document.activeElement) && document.activeElement.matches("select, input[type=range], input.text"));
  // After the event at hand, so the change or click that ended it counts first.
  const flush = () => setTimeout(() => skipped && draw());
  const released = () => {
    pressing = false;
    flush();
  };
  box.addEventListener("focusout", flush);
  // A list keeps the focus once something's picked, and what's picked can change the rest.
  box.addEventListener("change", (e) => e.target.matches("select") && e.target.blur());
  // An open list can swallow the release, and has the focus anyway.
  box.addEventListener("pointerdown", (e) => (pressing = !e.target.closest("select")));
  for (const type of ["pointerup", "pointercancel", "blur"]) window.addEventListener(type, released);
  return () => {
    skipped = busy();
    return !skipped;
  };
}

document.addEventListener("change", (e) => {
  const key = e.target.dataset.key;
  if (!key) return;
  const numeric = typeof view.settings[key] === "number";
  const value = numeric ? Number(e.target.value) : e.target.value;
  save((s) => (s[key] = value));
});

document.addEventListener("input", (e) => {
  const key = e.target.dataset.range;
  if (!key) return;
  const unit = key === "bitrateMbps" ? " Mbps" : key === "micDelayMs" ? " ms" : "%";
  $(`n-${key}`).textContent = e.target.value + unit;
});

// Applied on release: a bitrate change restarts the encoder, so not on every step of a drag.
document.addEventListener("change", (e) => {
  const key = e.target.dataset.range;
  if (!key) return;
  const value = Number(e.target.value);
  e.target.blur();
  save((s) => (s[key] = value));
});

// ---------- shared links ----------

// The share server's storage against R2's free allowance, the links on it, and clips on their way
// up. Warns once on crossing each level, so a nearly full bucket is never a surprise.
const Cloud = (() => {
  const WARN = 0.8;
  const FULL = 0.95;
  let usage = null; // null until known, or while sharing isn't set up
  const jobs = new Map(); // path -> { stage, progress }
  const listeners = new Set();
  // Only the open player's button depends on progress. Links, badges and storage
  // change when the server reports new usage.
  function changed(progressPath) {
    for (const listener of listeners) listener(progressPath);
  }

  const level = (u) => (u ? u.used / u.free : 0);
  const tone = (u) => (level(u) >= FULL ? "bad" : level(u) >= WARN ? "warn" : "");

  function left(ms) {
    const hours = Math.max(0, Math.round((ms - Date.now()) / 3600000));
    if (hours < 1) return "under an hour";
    if (hours < 48) return `${hours} h`;
    return `${Math.round(hours / 24)} days`;
  }

  // Apple Watch style: a thick round-capped arc on a dim track, the number in the middle.
  function ring(u, size, label = true) {
    const stroke = Math.max(3, Math.round(size / 9));
    const r = (size - stroke) / 2;
    const round = 2 * Math.PI * r;
    const f = Math.min(1, level(u));
    const arc = f > 0 ? `<circle class="ring-arc" cx="${size / 2}" cy="${size / 2}" r="${r}" stroke-width="${stroke}" stroke-dasharray="${Math.max(0.01, f * round)} ${round}" transform="rotate(-90 ${size / 2} ${size / 2})"/>` : "";
    const middle = label && u ? `<span class="ring-mid"><b>${Math.round(f * 100)}%</b><small>used</small></span>` : "";
    return `<span class="ring ${tone(u)}" style="width:${size}px;height:${size}px"><svg viewBox="0 0 ${size} ${size}" style="width:${size}px;height:${size}px"><circle class="ring-track" cx="${size / 2}" cy="${size / 2}" r="${r}" stroke-width="${stroke}"/>${arc}</svg>${middle}</span>`;
  }

  // T3-style limit rows: what's used, a thin bar, and when it next eases off.
  function bars(u) {
    const f = Math.min(1, level(u));
    const next = [...u.clips].sort((a, b) => a.expires - b.expires)[0];
    const capNote = `Uploads stop at ${bytes(u.cap)}, so the free plan is never exceeded.`;
    return `<div class="limit">
        <div class="limit-head"><span>Storage</span><span>${bytes(u.used)} of ${bytes(u.free)}</span></div>
        <div class="limit-bar ${tone(u)}"><i style="width:${(f * 100).toFixed(1)}%"></i><b style="left:${((u.cap / u.free) * 100).toFixed(1)}%"></b></div>
        <div class="limit-sub">${u.clips.length ? `${u.clips.length} link${u.clips.length === 1 ? "" : "s"} live. Next expires in ${left(next.expires)}, freeing ${bytes(next.bytes)}.` : "No live links."} ${capNote}</div>
      </div>`;
  }

  function linkRows(u) {
    if (!u.clips.length) return `<div class="empty">Nothing shared right now. Links last ${u.linkDays} days.</div>`;
    return u.clips
      .map((l) => `<div class="link-row">
          <div class="link-info"><div class="link-name" title="${esc(l.name)}">${esc(l.name.replace(/\.(DVR\.)?mp4$/i, ""))}</div>
          <div class="link-meta">${bytes(l.bytes)} · expires in ${left(l.expires)}</div></div>
          <button class="btn sm press" data-link-copy="${esc(l.url)}">Copy link</button>
          <button class="btn sm ghost danger press" data-link-delete="${esc(l.id)}">Delete</button>
        </div>`)
      .join("");
  }

  // Crossing up into a level says so once; dropping back resets it.
  function warn(u) {
    const now = level(u) >= FULL ? 2 : level(u) >= WARN ? 1 : 0;
    const before = Number(localStorage.getItem("cloudWarned") || 0);
    localStorage.setItem("cloudWarned", now);
    if (now > before) {
      toast(now === 2 ? `Cloud storage is ${Math.round(level(u) * 100)}% full. New links are refused near the limit; delete some or let them expire.` : `Cloud storage is ${Math.round(level(u) * 100)}% full.`, now === 2);
    }
  }

  function set(u) {
    usage = u;
    if (u) warn(u);
    changed();
  }

  let asked = 0;

  // Only the newest answer counts, so one from a server just switched away from can't land last.
  async function load(fresh) {
    const mine = ++asked;
    try {
      const u = await invoke("share_usage", { fresh: !!fresh });
      if (mine === asked) set(u);
    } catch (err) {
      if (fresh && mine === asked) toast(String(err), true);
    }
  }

  // A different share server or key makes the usage and links shown so far someone else's. The app
  // drops its copy on saving; this drops the page's and asks again. Either window may have changed it.
  let server;
  function follow(settings) {
    const now = `${settings.shareServer}\n${settings.shareKey}`;
    if (server !== undefined && now !== server) {
      usage = null;
      changed();
      load(false);
    }
    server = now;
  }

  const linkFor = (key) => usage?.clips.find((l) => l.source === key && l.expires > Date.now());

  // A share of part of a clip is a link of its own, named by the range in milliseconds as the app
  // names it.
  const source = (clip, range) => (range ? `${clip.key}@v2-${Math.round(range.start * 1000)}-${Math.round(range.end * 1000)}` : clip.key);

  // Converts, uploads and copies, or copies the live link it already has. `range` ({start, end} in
  // seconds) shares only that part.
  async function share(clip, range) {
    if (jobs.has(clip.path)) return invoke("cancel_share");
    jobs.set(clip.path, { stage: "converting", progress: 0 });
    changed(clip.path);
    try {
      const url = await invoke("share_clip", { path: clip.path, start: range?.start ?? null, end: range?.end ?? null });
      toast(`Link copied: ${url}`);
    } catch (err) {
      if (String(err) !== "Cancelled.") toast(String(err), true);
    } finally {
      jobs.delete(clip.path);
      changed(clip.path);
    }
  }

  // What the player's button says for a clip, or for part of it.
  function label(clip, range) {
    const job = jobs.get(clip.path);
    if (job) return `${job.stage === "uploading" ? "Uploading" : "Converting"} ${Math.round(job.progress * 100)}% · Cancel`;
    return linkFor(source(clip, range)) ? "Copy link again" : "Copy link";
  }

  function onChange(f) {
    listeners.add(f);
  }

  document.addEventListener("click", async (e) => {
    const copy = e.target.closest("[data-link-copy]");
    if (copy) {
      try {
        await invoke("copy_text", { text: copy.dataset.linkCopy });
        return toast("Link copied");
      } catch (err) {
        return toast(String(err), true);
      }
    }
    const del = e.target.closest("[data-link-delete]");
    if (del) {
      del.disabled = true;
      try {
        const mine = ++asked;
        const u = await invoke("unshare", { id: del.dataset.linkDelete });
        if (mine === asked) set(u);
        toast("Link deleted");
      } catch (err) {
        del.disabled = false;
        toast(String(err), true);
      }
    }
  });

  const active = (job) => job.stage === "converting" || job.stage === "uploading";

  // Every window hears these, not only the one that started the share, so each drops the job once
  // it's done or failed (a cancel ends as "failed" too).
  listen("share", (e) => {
    const job = e.payload;
    if (active(job)) jobs.set(job.path, job);
    else jobs.delete(job.path);
    changed(job.path);
  });
  listen("share-usage", (e) => set(e.payload));
  // A link from the save and copy link key or button, which no page asked for itself.
  listen("link-copied", (e) => toast(`Link copied: ${e.payload}`));
  invoke("share_jobs").then((list) => {
    for (const j of list.filter(active)) {
      if (!jobs.has(j.path)) jobs.set(j.path, j);
      changed(j.path);
    }
  });

  return { load, follow, ring, bars, linkRows, linkFor, source, share, label, onChange, left, usage: () => usage, tone };
})();

// ---------- gallery ----------

const Gallery = (() => {
  const THUMB_WIDTH = 320;
  const THUMB_HEIGHT = 180;
  const GIVE_UP_MS = 8000;
  const KINDS = [["all", "All"], ["clip", "Clips"], ["recording", "Recordings"], ["starred", "Starred"]];

  const STAR = `<svg viewBox="0 0 16 16"><path d="M8 1.8l1.85 3.86 4.2.53-3.08 2.92.78 4.17L8 11.25l-3.75 2.03.78-4.17L1.95 6.19l4.2-.53z"/></svg>`;

  let box = null;
  // rename: the rename field needs a keyboard, which the overlay doesn't have over a game.
  // browse: N/P and Up/Down move between clips.
  let options = { rename: true, browse: true };
  let playerChanged = () => {};
  let clips = [];
  let byPath = new Map();
  let results = [];
  let grid;
  let game = "";
  let kind = "all";
  let order = "newest";
  let query = "";
  const byName = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });
  // The clip in the player, by path: the list reloads under it (a save puts a new clip on top), so
  // an index would end up pointing at a neighbour.
  let currentPath = null;
  let making = false;
  let asleep = true; // inactive until the Clips tab or pane opens
  const unreadable = new Set(); // no point retrying these until the next run

  // Navigation, deletion and playback use exactly the same order as the visible results.
  function filterClips() {
    const words = query.toLowerCase().trim().split(/\s+/).filter(Boolean);
    const list = clips.filter((c) => {
      if (game && c.game !== game) return false;
      if (kind === "starred" ? !c.starred : kind === "unfinished" ? !c.unfinished : kind !== "all" && c.kind !== kind) return false;
      if (!words.length) return true;
      c.searchText ??= `${c.game} ${c.name}`.toLowerCase();
      return words.every((word) => c.searchText.includes(word));
    });
    if (order === "oldest") list.reverse();
    if (order === "largest") list.sort((a, b) => b.bytes - a.bytes);
    if (order === "smallest") list.sort((a, b) => a.bytes - b.bytes);
    if (order === "name") list.sort((a, b) => byName.compare(a.name, b.name));
    return list;
  }

  function gameOptions() {
    const counts = new Map();
    for (const c of clips) counts.set(c.game, (counts.get(c.game) || 0) + 1);
    const names = [...counts.keys()].sort((a, b) => a.localeCompare(b));
    return [["", `All games (${clips.length})`], ...names.map((n) => [n, `${n} (${counts.get(n)})`])];
  }

  function linkBadge(c) {
    const link = Cloud.linkFor(c.key);
    return link ? `<span class="shared" title="Shared. The link works for ${Cloud.left(link.expires)} more.">Link · ${Cloud.left(link.expires)}</span>` : "";
  }

  // A name the user gave it, or null for the automatic "<game> <date> - <time>", with the monitor
  // it's from when that isn't the main one (and its trims).
  const AUTO_NAME = /\d{4}\.\d\d\.\d\d - \d\d\.\d\d\.\d\d\.\d\d( (Monitor \d+))?( trim( \d+)?)?( \(\d+\))?$/;
  const stem = (c) => c.name.replace(/(\.DVR)?\.mp4$/i, "");
  const customName = (c) => (AUTO_NAME.test(stem(c)) ? null : stem(c));
  const monitorOf = (c) => stem(c).match(AUTO_NAME)?.[2] || null;

  const picture = (c) => `${c.thumb ? `<img src="${esc(convertFileSrc(c.thumb))}" alt="" loading="lazy">` : ""}
        ${c.seconds != null ? `<span class="length">${clock(c.seconds)}</span>` : ""}
        ${c.unfinished ? `<span class="kind unfinished" title="Never finished, probably cut off by a crash. Open it to repair.">Unfinished</span>` : c.kind === "recording" ? `<span class="kind">Recording</span>` : ""}
        ${c.starred ? `<span class="star-badge" title="Starred">${STAR}</span>` : ""}
        ${linkBadge(c)}`;

  const card = (c) => `<button class="tile" data-play="${esc(c.path)}" title="${esc(c.name)}">
      <span class="thumb">${picture(c)}</span>
      <span class="title">${esc(customName(c) || c.game)}</span>
      <span class="meta">${customName(c) ? `${esc(c.game)} · ` : ""}${monitorOf(c) ? `${esc(monitorOf(c))} · ` : ""}${when(c.modified)} · ${bytes(c.bytes)}</span>
    </button>`;

  function cloudChip() {
    const u = Cloud.usage();
    if (!u) return "";
    return `<button class="cloud-chip ${Cloud.tone(u)}" data-act="links" title="Cloud storage for shared links: ${bytes(u.used)} of the free ${bytes(u.free)}">${Cloud.ring(u, 18, false)}<span>${bytes(u.used)} / ${bytes(u.free)}</span></button>`;
  }

  function mountList() {
    const search = `<label class="clip-search">
        <svg viewBox="0 0 16 16"><circle cx="6.7" cy="6.7" r="4.6"/><path d="m10.3 10.3 3.6 3.6"/></svg>
        <input type="search" class="text" id="clip-search" aria-label="Search clips" spellcheck="false" placeholder="Search names or games" title="Search names or games (Ctrl+F)">
      </label>`;
    const filters = `<select class="game-pick" aria-label="Game"></select>
      <div class="seg">${KINDS.map(([v, label]) => `<button data-kind="${v}">${label}</button>`).join("")}
        ${options.browse ? '<button data-kind="unfinished" title="Recordings you can repair" hidden>Unfinished</button>' : ""}
      </div>`;
    box.innerHTML = `<header class="top gallery-bar" data-tauri-drag-region>
        <h1 data-tauri-drag-region>Clips<span class="count" role="status"></span></h1>
        <div class="sp" data-tauri-drag-region></div>
        <div class="gallery-cloud">${cloudChip()}</div>
        ${options.browse ? search : filters}
      </header>
      ${options.browse ? `<div class="clip-filters">${filters}<div class="sp"></div>
        <select id="clip-order" aria-label="Sort clips">
          <option value="newest">Newest first</option><option value="oldest">Oldest first</option>
          <option value="largest">Largest first</option><option value="smallest">Smallest first</option>
          <option value="name">File name</option>
        </select>
      </div>` : ""}
      <div class="grid"></div>`;
    grid = new ClipGrid(box.querySelector(".grid"), card, fillThumbs);
    const input = $("clip-search");
    input?.addEventListener("input", () => {
      query = input.value;
      renderList(true);
    });
    input?.addEventListener("keydown", (e) => {
      if (e.isComposing) return;
      if (e.key === "ArrowDown" && results.length) {
        e.preventDefault();
        grid.focus(0);
      }
      if (e.key === "Enter" && results.length) {
        input.blur();
        show(0);
      }
      if (e.key === "Escape") {
        e.stopPropagation();
        e.preventDefault();
        if (!query) return input.blur();
        input.value = query = "";
        renderList(true);
      }
    });
    $("clip-order")?.addEventListener("change", (e) => {
      order = e.target.value;
      renderList(true);
      resync();
    });
  }

  function resetFilters() {
    game = query = "";
    kind = "all";
    if ($("clip-search")) $("clip-search").value = "";
    renderList(true);
  }

  function renderList(reset = false) {
    if (!box) return;
    results = filterClips();
    const count = results.length === clips.length ? clips.length : `${results.length} of ${clips.length}`;
    const size = results.reduce((sum, c) => sum + c.bytes, 0);
    box.querySelector(".count").textContent = clips.length ? `${count} · ${bytes(size)}` : "";
    box.querySelector(".game-pick").value = game;
    for (const button of box.querySelectorAll("[data-kind]")) {
      const on = button.dataset.kind === kind;
      button.classList.toggle("on", on);
      button.setAttribute("aria-pressed", on);
    }
    const empty = !clips.length
      ? "Nothing saved yet. Clips show up here as soon as you save them."
      : kind === "starred" && !clips.some((c) => c.starred)
        ? "Nothing starred yet. Star a clip in the player to keep it handy here."
        : "Nothing here matches.";
    const clear = clips.length ? ' <button class="link" data-kind="reset">Clear filters</button>' : "";
    grid.set(results, `<div class="empty">${empty}${clear}</div>`, reset);
  }

  // Only the one tile, since redrawing them all for each thumbnail would restart the others loading.
  function renderThumb(clip) {
    const tile = [...(box?.querySelectorAll(".tile") || [])].find((el) => el.dataset.play === clip.path);
    if (tile) tile.querySelector(".thumb").innerHTML = picture(clip);
  }

  function once(video, event) {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => done(reject, new Error("timed out")), GIVE_UP_MS);
      const failed = () => done(reject, new Error(video.error?.message || "can't read this video"));
      const ok = () => done(resolve);
      function done(settle, value) {
        clearTimeout(timer);
        video.removeEventListener(event, ok);
        video.removeEventListener("error", failed);
        settle(value);
      }
      video.addEventListener(event, ok);
      video.addEventListener("error", failed);
    });
  }

  // WebView2 can signal "seeked" before a decoded frame reaches the canvas, leaving a
  // black thumbnail in the cache. Subscribe during the seek so we don't miss a paused
  // video's only frame. A hidden webview can stop delivering presentation callbacks.
  async function seekThumbnail(video, time) {
    const seeked = once(video, "seeked");
    video.currentTime = time;
    if (!video.requestVideoFrameCallback) return seeked;
    let ticket, timer;
    const frame = new Promise((resolve) => (ticket = video.requestVideoFrameCallback(resolve)));
    try {
      await seeked;
      await Promise.race([frame, new Promise((resolve) => (timer = setTimeout(resolve, 200)))]);
    } finally {
      video.cancelVideoFrameCallback(ticket);
      clearTimeout(timer);
    }
  }

  // Thumbnails are grabbed from the video itself and kept on disk, so each is only made once.
  // Returns what was saved. Throws if the webview can't decode the file.
  async function makeThumb(clip) {
    const video = document.createElement("video");
    video.muted = true;
    video.preload = "auto";
    video.crossOrigin = "anonymous"; // or the canvas below can't be read back
    const ready = once(video, "loadedmetadata");
    video.src = convertFileSrc(clip.path);
    try {
      await ready;
      const seconds = Number.isFinite(video.duration) ? video.duration : 0;
      await seekThumbnail(video, Math.min(1.5, seconds / 2));
      const canvas = document.createElement("canvas");
      canvas.width = THUMB_WIDTH;
      canvas.height = THUMB_HEIGHT;
      const scale = Math.min(THUMB_WIDTH / video.videoWidth, THUMB_HEIGHT / video.videoHeight);
      const [w, h] = [video.videoWidth * scale, video.videoHeight * scale];
      canvas.getContext("2d").drawImage(video, (THUMB_WIDTH - w) / 2, (THUMB_HEIGHT - h) / 2, w, h);
      const blob = await new Promise((resolve) => canvas.toBlob(resolve, "image/jpeg", 0.72));
      // Send the JPEG as bytes so the WebView needn't serialize every pixel byte as a JSON number.
      const headers = { "x-tape-key": clip.key, "x-tape-ms": String(Math.floor(seconds * 1000)) };
      const thumb = await invoke("save_thumb", await blob.arrayBuffer(), { headers });
      return { thumb, seconds };
    } finally {
      video.removeAttribute("src");
      video.load();
    }
  }

  // One at a time. Check the current viewport again after every seek so a scroll or search
  // doesn't leave hundreds of offscreen videos queued in front of the one now in view.
  async function fillThumbs() {
    if (making || !grid) return;
    making = true;
    while (!isOpen() && !asleep && !document.hidden) {
      const next = grid.nextMissing(unreadable);
      if (!next) break;
      try {
        const made = await makeThumb(next);
        if (!made.thumb) unreadable.add(next.key); // couldn't be kept, so don't go round again
        const clip = byPath.get(next.path); // the list may have reloaded meanwhile
        if (clip?.key === next.key) renderThumb(Object.assign(clip, made));
      } catch {
        unreadable.add(next.key);
      }
    }
    making = false;
  }

  document.addEventListener("visibilitychange", fillThumbs);

  // A folder switch must release the old player and tiles immediately. Invalidate
  // the old scan even if the new folder can't be read, or we switch back again.
  let loading = null;
  let dirty = false;
  function changeFolder() {
    loading = null;
    dirty = false;
    clips = [];
    byPath.clear();
    unreadable.clear();
    box.querySelector(".game-pick").innerHTML = '<option value="">All games (0)</option>';
    const unfinished = box.querySelector('[data-kind="unfinished"]');
    if (unfinished) unfinished.hidden = true;
    resetFilters();
    stop();
    if (!asleep) load();
  }

  // Changes in the other window shouldn't interrupt playback. Local edits
  // explicitly reload when they finish, which also satisfies this request.
  listen("library-changed", () => {
    if (asleep) return;
    if (isOpen()) dirty = true;
    else load();
  });

  // Coalesce saves from multiple monitors. All callers wait for the final list.
  function load() {
    dirty = false;
    if (loading) {
      loading.again = true;
      return loading.done;
    }
    const request = (loading = { again: true });
    request.done = readClips(request).finally(() => {
      if (loading === request) loading = null;
    });
    return request.done;
  }

  async function readClips(request) {
    while (loading === request && request.again) {
      request.again = false;
      let next;
      try {
        next = await invoke("clips");
      } catch (err) {
        if (loading === request && !request.again) toast(`Couldn't load clips. ${err}`, true);
        continue;
      }
      if (loading !== request || request.again) continue;
      clips = next;
      byPath = new Map(clips.map((c) => [c.path, c]));
      if (game && !clips.some((c) => c.game === game)) game = "";
      const unfinished = box.querySelector('[data-kind="unfinished"]');
      if (unfinished) {
        unfinished.hidden = !clips.some((c) => c.unfinished);
        if (unfinished.hidden && kind === "unfinished") kind = "all";
      }
      box.querySelector(".game-pick").innerHTML = gameOptions().map(([v, label]) => `<option value="${esc(v)}">${esc(label)}</option>`).join("");
      renderList();
      resync();
      checkRecordings(clips);
    }
  }

  // Show the list before opening any videos to look for interrupted recordings.
  // Small batches make the newest results available first and let a reload take over.
  async function checkRecordings(source) {
    const pending = source.filter((c) => c.unfinished === null);
    for (let i = 0; i < pending.length; i += 128) {
      if (asleep) return;
      const batch = pending.slice(i, i + 128);
      let found;
      try {
        found = new Set(await invoke("check_recordings", { keys: batch.map((c) => c.key) }));
      } catch (err) {
        if (clips === source) toast(`Couldn't check recordings. ${err}`, true);
        return;
      }
      if (clips !== source || loading?.again) return;
      for (const c of batch) {
        c.unfinished = found.has(c.key);
        if (!c.unfinished) continue;
        if (c === playing()) renderRepair(c);
        if (kind !== "unfinished") renderThumb(c);
      }
      if (found.size) {
        const button = box.querySelector('[data-kind="unfinished"]');
        if (button) button.hidden = false;
        if (kind === "unfinished") {
          renderList();
          resync();
        }
      }
    }
  }

  // After the list or the filter changes: the player keeps its clip, or closes if the file's gone.
  function resync() {
    if (!isOpen()) return;
    if (!playing()) return stop();
    // Redrawing the bar would drop a rename being typed, so then only the parts around it.
    if ($("player-rename")) {
      renderNav();
      renderShare();
    } else {
      renderBar();
    }
  }

  // ---------- player ----------

  const player = () => $("player");
  const video = () => $("player-video");
  // Out of every clip, not just those the filter shows: unstarring one under Starred leaves it playing.
  const playing = () => byPath.get(currentPath);
  const index = () => results.indexOf(playing());

  function show(at, time) {
    const clip = results[at];
    if (!clip) return;
    if (box.contains(document.activeElement)) document.activeElement.blur();
    if (!isOpen()) playerChanged(true);
    closeTrim();
    closeMenu();
    details = null;
    opening = null;
    frames = null;
    currentPath = clip.path;
    const v = video();
    $("player-note").hidden = true;
    v.hidden = false;
    v.src = convertFileSrc(clip.path);
    if (time) v.currentTime = time;
    v.play().catch(() => {});
    renderBar();
    player().hidden = false;
    $("player-scrim").hidden = false;
    document.body.classList.add("playing");
  }

  function renderBar() {
    const clip = playing();
    if (!clip) return;
    const custom = customName(clip);
    $("player-info").innerHTML = `<div class="player-title" title="${esc(clip.name)}">${esc(custom || clip.game)}<span class="player-name">${esc(custom ? clip.game : stem(clip).replace(clip.game, "").trim())}</span></div>
      <div class="player-meta">${when(clip.modified)} · ${bytes(clip.bytes)}${clip.seconds != null ? ` · ${clock(clip.seconds)}` : ""}</div>`;
    renderStar(clip);
    renderRepair(clip);
    renderNav();
    renderShare();
  }

  function renderStar(clip) {
    const star = $("player-star");
    star.classList.toggle("on", !!clip.starred);
    star.title = clip.starred ? "Starred. Click to unstar." : "Star: keeps it under Starred";
    star.setAttribute("aria-pressed", !!clip.starred);
  }

  function renderRepair(clip) {
    // An unfinished recording can't be trimmed until it's repaired.
    $("player-trim-btn").hidden = !!clip.unfinished;
    $("player-repair").hidden = !clip.unfinished;
  }

  function renderNav() {
    const i = index();
    $("player-prev").disabled = i <= 0;
    $("player-next").disabled = i < 0 || i === results.length - 1;
  }

  function renderShare() {
    const clip = playing();
    const button = $("player-share");
    if (!clip || !button) return;
    button.textContent = Cloud.label(clip);
    button.title = Cloud.linkFor(clip.key) ? "Already shared: copies the same link" : "Uploads a smaller copy and copies a link that works for a few days";
    renderTrimShare();
  }

  // The trim bar's own Copy link, for just the selected part.
  function renderTrimShare() {
    const clip = playing();
    const button = $("trim-share");
    if (!clip || !trim || !button) return;
    const range = { start: trim.start, end: trim.end };
    button.textContent = Cloud.label(clip, range);
    button.disabled = trim.end - trim.start < 0.5;
    button.title = Cloud.linkFor(Cloud.source(clip, range)) ? "This part is already shared: copies the same link" : "Uploads just this part, with the mic mixed in, and copies a link. Nothing is saved here.";
  }

  Cloud.onChange((progressPath) => {
    if (progressPath) {
      if (progressPath === currentPath) renderShare();
      return;
    }
    renderShare();
    if (box) box.querySelector(".gallery-cloud").innerHTML = cloudChip();
    // Badges only; a full redraw would restart thumbnails that are loading.
    if (box) for (const el of box.querySelectorAll(".tile")) {
      const c = byPath.get(el.dataset.play);
      const thumb = el.querySelector(".thumb");
      thumb?.querySelector(".shared")?.remove();
      if (c && thumb) thumb.insertAdjacentHTML("beforeend", linkBadge(c));
    }
  });

  // Lets go of the file, which Windows won't rename or delete while it's being read.
  function release() {
    const v = video();
    v.pause();
    v.removeAttribute("src");
    v.load();
  }

  function stop() {
    if (!isOpen()) return;
    closeTrim();
    closeMenu();
    details = null;
    opening = null;
    frames = null;
    currentPath = null;
    player().hidden = true;
    $("player-scrim").hidden = true;
    document.body.classList.remove("playing");
    release();
    playerChanged(false);
    if (dirty && !asleep) load();
    else fillThumbs();
  }

  function play(path, time) {
    // A filter that leaves it out gives way.
    const clip = byPath.get(path);
    if (!clip) return;
    if (!results.includes(clip)) resetFilters();
    show(results.indexOf(clip), time);
  }

  const isOpen = () => currentPath != null;

  // Esc closes the innermost thing open. False if there was nothing to close.
  function escape() {
    if ($("player-rename")) return cancelRename(), true;
    if (!$("player-menu").hidden) return closeMenu(), true;
    if (trim) return closeTrim(), true;
    if (isOpen()) {
      const at = index();
      stop();
      if (options.browse) grid.focus(at);
      return true;
    }
    return false;
  }

  // ---------- star, rename, delete ----------

  // Both windows see the change. Only the Starred filter needs a new result list.
  function setStar(path, on) {
    const clip = byPath.get(path);
    if (!clip || clip.starred === on) return;
    clip.starred = on;
    if (clip === playing()) renderStar(clip);
    if (kind === "starred") {
      renderList();
      if (isOpen()) renderNav();
    } else {
      renderThumb(clip);
    }
  }

  listen("clip-star", ({ payload: [path, on] }) => {
    if (asleep) return;
    if (loading) loading.again = true;
    setStar(path, on);
  });

  async function toggleStar() {
    const clip = playing();
    if (!clip) return;
    const on = !clip.starred;
    try {
      await invoke("star_clip", { path: clip.path, on });
      if (byPath.get(clip.path)?.key === clip.key) setStar(clip.path, on);
    } catch (err) {
      toast(String(err), true);
    }
  }

  function openMenu() {
    const menu = $("player-menu");
    if (!menu.hidden) return closeMenu();
    const clip = playing();
    if (!clip) return;
    const rates = [0.25, 0.5, 0.75, 1, 1.25, 1.5, 2];
    menu.innerHTML = `<label class="menu-speed">Speed<select id="player-rate" aria-label="Playback speed">
        ${rates.map((rate) => `<option value="${rate}" ${video().playbackRate === rate ? "selected" : ""}>${rate === 1 ? "Normal" : `${rate}×`}</option>`).join("")}
      </select></label>
      ${clip.kind === "recording" && !clip.unfinished ? `
        <button class="menu-item" data-player="prev-marker">Previous marker<kbd>[</kbd></button>
        <button class="menu-item" data-player="next-marker">Next marker<kbd>]</kbd></button>` : ""}
      <div class="menu-sep"></div>
      ${options.rename ? `<button class="menu-item" data-player="rename">Rename</button>` : ""}
      <button class="menu-item" data-player="reveal">Show in folder</button>
      <button class="menu-item" data-player="external">Open with default app</button>
      <div class="menu-sep"></div>
      <button class="menu-item danger" data-player="delete" id="player-delete">Delete</button>`;
    menu.hidden = false;
    $("player-rate").onchange = (event) => {
      const rate = Number(event.target.value);
      video().defaultPlaybackRate = video().playbackRate = rate;
      closeMenu();
    };
  }

  function closeMenu() {
    const menu = $("player-menu");
    if (menu) menu.hidden = true;
    deleteArmed = 0; // the question goes with it
  }

  function startRename() {
    const clip = playing();
    if (!clip) return;
    closeMenu();
    const title = $("player-info").querySelector(".player-title");
    const current = stem(clip);
    title.innerHTML = `<input class="text rename" id="player-rename" value="${esc(current)}" spellcheck="false" aria-label="New name">`;
    const input = $("player-rename");
    input.focus();
    input.select();
    input.addEventListener("keydown", (e) => {
      e.stopPropagation(); // Esc here cancels the rename, not the player
      if (e.key === "Enter") finishRename(input.value);
      if (e.key === "Escape") cancelRename();
    });
    input.addEventListener("blur", () => $("player-rename") && finishRename(input.value));
  }

  function cancelRename() {
    const input = $("player-rename");
    if (input) input.dataset.done = "1"; // removing it fires blur, which would save the name
    renderBar();
  }

  async function finishRename(name) {
    const clip = playing();
    const input = $("player-rename");
    if (!clip || !input || input.dataset.done) return;
    input.dataset.done = "1"; // removing it fires blur, which would come back here
    input.remove();
    if (!name.trim() || name.trim() === stem(clip)) return renderBar();
    const v = video();
    const at = v.currentTime;
    const paused = v.paused;
    release();
    try {
      const path = await invoke("rename_clip", { path: clip.path, name });
      if (currentPath === clip.path) currentPath = path; // so the reload below keeps the player on it
      await load();
      toast("Renamed");
      if (currentPath !== path) return; // closed or moved on to another clip meanwhile
      play(path, at);
      if (paused) video().pause();
    } catch (err) {
      toast(String(err), true);
      if (currentPath === clip.path) play(clip.path, at);
    }
  }

  let deleteArmed = 0;
  let removing = false;

  // Asks once by changing the button, so it works without a keyboard over a game too.
  async function remove() {
    const clip = playing();
    const button = $("player-delete");
    if (!clip || !button || removing) return;
    if (Date.now() - deleteArmed > 4000) {
      deleteArmed = Date.now();
      button.textContent = "Move to Recycle Bin?";
      button.classList.add("armed");
      return;
    }
    deleteArmed = 0;
    removing = true;
    // The next one takes its place, or the previous one if it was the last. None does if the
    // filter left this one out.
    const list = results;
    const i = list.indexOf(clip);
    const next = i < 0 ? undefined : list[i + 1] || list[i - 1];
    release();
    try {
      await invoke("delete_clip", { path: clip.path });
      toast("Moved to the Recycle Bin");
      if (currentPath !== clip.path) return await load(); // closed or moved on to another clip meanwhile
      if (!next) {
        stop();
        return await load();
      }
      currentPath = next.path;
      await load();
      if (currentPath === next.path) show(index());
    } catch (err) {
      toast(String(err), true);
      if (currentPath === clip.path) play(clip.path);
    } finally {
      removing = false;
    }
  }

  // ---------- repair ----------

  let repairing = false;

  // Finishes a recording a crash left in fragments. The file is rewritten in place, so the player
  // lets go of it first and picks up where it was afterwards.
  async function repair() {
    const clip = playing();
    const button = $("player-repair");
    if (!clip?.unfinished || repairing) return;
    repairing = true;
    button.disabled = true;
    button.textContent = "Repairing…";
    const v = video();
    const at = v.currentTime;
    release();
    try {
      await invoke("repair_clip", { path: clip.path });
      await load();
      if (currentPath === clip.path) play(clip.path, at); // unless it was closed or left meanwhile
      toast("Repaired. It can be trimmed and shared like any other recording now.");
    } catch (err) {
      toast(String(err), true);
      if (currentPath === clip.path) play(clip.path, at);
    } finally {
      repairing = false;
      button.disabled = false;
      button.textContent = "Repair";
    }
  }

  // ---------- trim ----------

  // While open: { path, keyframes, markers, duration, start, end, saving }.
  let trim = null;
  let frame = 0;

  // To a tenth of a second, which is as close as anyone drags.
  const fine = (t) => `${clock(t)}.${Math.floor((t % 1) * 10)}`;

  // Marker navigation and trim share a single read, including when both keys are pressed
  // while a long file is opening. Keep only the current video's index.
  let details = null;
  async function clipDetails(clip) {
    if (details?.key !== clip.key) {
      details = { key: clip.key, done: invoke("clip_info", { path: clip.path }).then((info) => {
        info.keyframes.sort((a, b) => a - b);
        info.markers = (info.markers || []).sort((a, b) => a - b);
        return info;
      }) };
    }
    const mine = details;
    try {
      const info = await mine.done;
      if (mine === details && playing()?.key === clip.key) return info;
    } catch (err) {
      if (mine === details) {
        details = null;
        toast(String(err), true);
      }
    }
  }

  // First timestamp after t. A long recording can have thousands of keyframes.
  function after(times, t) {
    let lo = 0, hi = times.length;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (times[mid] <= t) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  }

  async function jumpMarker(direction) {
    closeMenu();
    const clip = playing();
    if (!clip || clip.unfinished) return;
    const info = await clipDetails(clip);
    if (!info) return;
    const markers = info.markers;
    if (!markers.length) return toast("No markers in this recording.");
    const at = video().currentTime;
    const i = direction > 0 ? after(markers, at + 0.001) : after(markers, at - 0.001) - 1;
    if (i < 0 || i >= markers.length) return toast(direction > 0 ? "No later marker." : "No earlier marker.");
    video().pause();
    video().currentTime = markers[i];
    toast(`Marker ${i + 1} of ${markers.length} · ${fine(markers[i])}`);
  }

  // A cut can only start where a keyframe is, so the start handle jumps between them.
  const snap = (t) => trim.keyframes[Math.max(0, after(trim.keyframes, t + 0.001) - 1)] || 0;

  // Chapter marks (from the marker key) pull a dragged handle onto them from this close.
  const MARKER_PULL = 0.5;
  const toMarker = (t) => {
    const i = after(trim.markers, t);
    const prev = trim.markers[i - 1] ?? -Infinity, next = trim.markers[i] ?? Infinity;
    const near = t - prev <= next - t ? prev : next;
    return Math.abs(near - t) <= MARKER_PULL ? near : t;
  };

  let opening = null; // { path, done } while a clip's keyframes are being read

  // Asked again before it's up, the same opening answers both.
  async function openTrim() {
    const clip = playing();
    if (!clip) return;
    if (trim) return closeTrim();
    closeMenu();
    if (opening?.path === clip.path) return opening.done;
    const mine = (opening = { path: clip.path, done: loadTrim(clip) });
    try {
      await mine.done;
    } finally {
      if (opening === mine) opening = null;
    }
  }

  async function loadTrim(clip) {
    const info = await clipDetails(clip);
    if (!info || trim || playing()?.key !== clip.key) return;
    const markers = info.markers;
    trim = { path: clip.path, keyframes: info.keyframes, markers, duration: info.duration, start: 0, end: info.duration, saving: false };
    const ticks = info.keyframes.length <= 400 ? info.keyframes.map((k) => `<i style="left:${(k / info.duration) * 100}%"></i>`).join("") : "";
    const marks = markers.map((m) => `<b style="left:${(m / info.duration) * 100}%" title="Marker at ${fine(m)}"></b>`).join("");
    $("player-trim").innerHTML = `<div class="trim-track" id="trim-track">
        <div class="trim-keys">${ticks}${marks}</div>
        <div class="trim-sel" id="trim-sel"></div>
        <div class="trim-head" id="trim-head"></div>
        <div class="trim-handle" id="trim-start" data-edge="start" role="slider" aria-label="Start" title="Start. Arrow keys move it a keyframe at a time." tabindex="0"></div>
        <div class="trim-handle" id="trim-end" data-edge="end" role="slider" aria-label="End" title="End. Arrow keys move it a tenth of a second, Shift for a whole second." tabindex="0"></div>
      </div>
      <div class="trim-row">
        <button class="btn sm press" data-player="trim-start" title="Start at the keyframe nearest before the playhead">Start here</button>
        <button class="btn sm press" data-player="trim-end">End here</button>
        <div class="trim-times" id="trim-times"></div>
        <div class="sp"></div>
        <button class="btn sm ghost press" data-player="trim-cancel">Cancel</button>
        <button class="btn sm press" id="trim-share" data-player="trim-share">Copy link</button>
        <button class="btn sm pri press" id="trim-save" data-player="trim-save">Save trimmed copy</button>
      </div>`;
    $("player-trim").hidden = false;
    $("player-trim-btn").classList.add("on");
    renderTrim();
    followPlayhead();
  }

  function closeTrim() {
    if (!trim) return;
    trim = null;
    dragging = null;
    cancelAnimationFrame(frame);
    frame = 0;
    $("player-trim").hidden = true;
    $("player-trim").innerHTML = "";
    $("player-trim-btn").classList.remove("on");
  }

  function renderTrim() {
    if (!trim) return;
    const pct = (t) => `${(t / trim.duration) * 100}%`;
    $("trim-start").style.left = pct(trim.start);
    $("trim-end").style.left = pct(trim.end);
    // Screen readers hear the handles as sliders over the clip's length, in seconds.
    for (const [id, value] of [["trim-start", trim.start], ["trim-end", trim.end]]) {
      const handle = $(id);
      handle.setAttribute("aria-valuemin", 0);
      handle.setAttribute("aria-valuemax", trim.duration.toFixed(1));
      handle.setAttribute("aria-valuenow", value.toFixed(1));
      handle.setAttribute("aria-valuetext", fine(value));
    }
    $("trim-sel").style.left = pct(trim.start);
    $("trim-sel").style.width = `${((trim.end - trim.start) / trim.duration) * 100}%`;
    const length = trim.end - trim.start;
    $("trim-times").innerHTML = `<b>${fine(trim.start)}</b> to <b>${fine(trim.end)}</b> · ${fine(length)} of ${clock(trim.duration)}`;
    const save = $("trim-save");
    save.disabled = trim.saving || length < 0.5 || (trim.start <= 0.001 && trim.end >= trim.duration - 0.05);
    save.textContent = trim.saving ? "Saving…" : "Save trimmed copy";
    renderTrimShare();
  }

  // Keeps the playhead marker in place and playback inside the cut.
  function followPlayhead() {
    if (!trim) return;
    const v = video();
    const head = $("trim-head");
    if (!head) return;
    head.style.left = `${(v.currentTime / trim.duration) * 100}%`;
    if (!dragging && !v.paused && (v.currentTime >= trim.end || v.currentTime < trim.start - 0.25)) v.currentTime = trim.start;
    if (!v.paused && !frame) frame = requestAnimationFrame(() => {
      frame = 0;
      followPlayhead();
    });
  }

  // `exact` is for the arrow keys, which step past a marker rather than sticking to it.
  function setEdge(edge, t, exact) {
    t = Math.max(0, Math.min(trim.duration, exact ? t : toMarker(t)));
    if (edge === "start") trim.start = Math.min(snap(t), snap(Math.max(0, trim.end - 0.5)));
    else trim.end = Math.max(t, trim.start + 0.5);
    trim.end = Math.min(trim.end, trim.duration);
    renderTrim();
    // Show the frame the cut lands on.
    video().currentTime = edge === "start" ? trim.start : Math.max(trim.start, trim.end - 0.05);
  }

  let dragging = null;

  function timeAt(e) {
    const r = $("trim-track").getBoundingClientRect();
    return ((e.clientX - r.left) / r.width) * trim.duration;
  }

  document.addEventListener("pointerdown", (e) => {
    if (!trim || !e.target.closest("#trim-track")) return;
    const handle = e.target.closest(".trim-handle");
    video().pause();
    if (handle) {
      dragging = handle.dataset.edge;
      handle.setPointerCapture(e.pointerId);
    } else {
      video().currentTime = Math.max(trim.start, Math.min(trim.end, timeAt(e)));
    }
    e.preventDefault();
  });
  document.addEventListener("pointermove", (e) => dragging && trim && setEdge(dragging, timeAt(e)));
  for (const type of ["pointerup", "pointercancel", "lostpointercapture"]) document.addEventListener(type, () => (dragging = null));
  document.addEventListener("keydown", (e) => {
    const handle = e.target.closest?.(".trim-handle");
    const steps = { ArrowLeft: -1, ArrowDown: -1, ArrowRight: 1, ArrowUp: 1 };
    if (!trim || !handle || !(e.key in steps || e.key === "Home" || e.key === "End")) return;
    e.preventDefault();
    const edge = handle.dataset.edge;
    if (e.key === "Home" || e.key === "End") return setEdge(edge, e.key === "Home" ? 0 : trim.duration, true);
    const back = steps[e.key] < 0;
    if (edge === "start") {
      // Keyframe by keyframe.
      const keys = trim.keyframes;
      const i = back ? after(keys, trim.start - 0.001) - 1 : after(keys, trim.start + 0.001);
      const next = keys[Math.max(0, Math.min(keys.length - 1, i))];
      if (next != null) setEdge("start", next, true);
    } else {
      setEdge("end", trim.end + (back ? -1 : 1) * (e.shiftKey ? 1 : 0.1), true);
    }
  });

  async function saveTrim() {
    if (!trim || trim.saving) return;
    const mine = trim;
    mine.saving = true;
    renderTrim();
    const { path, start, end } = mine;
    try {
      const made = await invoke("trim_clip", { path, start, end });
      await load();
      if (currentPath === path) play(made); // unless the player was closed or moved on meanwhile
      toast("Saved a trimmed copy. The original is unchanged.");
    } catch (err) {
      mine.saving = false;
      if (trim === mine) renderTrim();
      toast(String(err), true);
    }
  }

  // ---------- keys ----------

  const KEY_HELP = "Keys: Space play/pause · J/L back/forward 10 s · K pause · ←/→ 5 s · , and . one frame · [ and ] previous/next marker · I/O trim start/end · Delete (twice) moves to the Recycle Bin";

  function seek(by) {
    const v = video();
    const end = Number.isFinite(v.duration) ? v.duration : Infinity;
    const t = Math.max(0, Math.min(end, v.currentTime + by));
    // While trimming, playback loops inside the cut; a seek outside it pauses there instead of
    // jumping back, so the next I or O can land on it.
    if (trim && (t < trim.start || t >= trim.end)) v.pause();
    v.currentTime = t;
  }

  // Hold a small window of presentation times. The capture rate can change between
  // clips and a static frame can last for many ticks. Only frame stepping needs this read.
  let frames = null;
  async function stepFrame(by) {
    const clip = playing();
    const v = video();
    if (!clip || clip.unfinished || !v.readyState) return;
    v.pause();
    const at = v.currentTime;
    const indexAt = (times) => at >= v.duration ? times.length : after(times, at + 1e-6) - 1;
    // Chromium truncates seeks to microseconds, but rounds decoded timestamps.
    // Land just inside the frame or an exact 2/30 s seek can still display 1/30 s.
    const land = (t) => { v.currentTime = t === 0 ? 0 : t + 0.000002; };
    if (frames?.key === clip.key) {
      if (!frames.times && frames.at === at) {
        frames.by += by;
        return;
      }
      const times = frames.times;
      if (times && at >= times[0] - 1e-6 && at <= times.at(-1) + 3e-6) {
        const next = times[indexAt(times) + by];
        if (next != null) {
          land(next);
          return;
        }
      }
    }
    const mine = (frames = { key: clip.key, at, by });
    try {
      mine.times = await invoke("frame_times", { path: clip.path, at });
    } catch (err) {
      if (frames === mine) {
        frames = null;
        toast(String(err), true);
      }
      return;
    }
    // A drag on the seek bar, pressing Play or opening another clip wins over a slow disk.
    if (frames !== mine || playing()?.key !== clip.key || !v.paused || Math.abs(v.currentTime - at) > 1e-6) return;
    if (!mine.by || !mine.times.length) return;
    const target = indexAt(mine.times) + mine.by;
    land(mine.times[Math.max(0, Math.min(target, mine.times.length - 1))]);
  }

  async function trimEdge(edge) {
    const path = currentPath;
    const at = video().currentTime; // when the key was pressed, not once the trim bar is up
    if (!trim) await openTrim();
    if (trim?.path === path) setEdge(edge, at);
  }

  function deleteKey() {
    if ($("player-menu").hidden) openMenu();
    remove();
  }

  // Only while the player is up, and never while typing or with a modifier held, which is
  // someone else's shortcut. A focused trim handle keeps its arrow keys.
  document.addEventListener("keydown", (e) => {
    if (!isOpen() && options.browse && document.body.dataset.tab === "gallery" &&
        !e.altKey && !e.metaKey && !e.defaultPrevented && !document.querySelector(".modal:not([hidden])") &&
        ((e.ctrlKey && e.key.toLowerCase() === "f") || (!e.ctrlKey && e.key === "/" && e.target !== $("clip-search")))) {
      e.preventDefault();
      $("clip-search").select();
      return;
    }
    if (!isOpen() || e.ctrlKey || e.altKey || e.metaKey || e.defaultPrevented) return;
    if (e.target.closest?.("input, textarea, select, [contenteditable]")) return;
    if (e.target.closest?.(".trim-handle") && e.key.startsWith("Arrow")) return;
    const v = video();
    const key = e.key.length === 1 ? e.key.toLowerCase() : e.key;
    const browse = options.browse && ["n", "p", "ArrowDown", "ArrowUp"].includes(key) && index() >= 0;
    const actions = {
      " ": () => (v.paused ? v.play().catch(() => {}) : v.pause()),
      k: () => v.pause(),
      j: () => seek(-10),
      l: () => seek(10),
      ArrowLeft: () => seek(-5),
      ArrowRight: () => seek(5),
      ",": () => stepFrame(-1),
      ".": () => stepFrame(1),
      i: () => trimEdge("start"),
      o: () => trimEdge("end"),
      "[": () => jumpMarker(-1),
      "]": () => jumpMarker(1),
      Delete: deleteKey,
      ...(browse ? { n: () => show(index() + 1), ArrowDown: () => show(index() + 1), p: () => show(index() - 1), ArrowUp: () => show(index() - 1) } : {}),
    };
    if (!(key in actions)) return;
    e.preventDefault(); // or a focused button or the video's own controls act on it too
    if (e.repeat && key === "Delete") return; // held down isn't pressed twice
    if (key !== "Delete") deleteArmed = 0;
    actions[key]();
  });
  // A focused button clicks on Space's release.
  document.addEventListener("keyup", (e) => {
    if (isOpen() && e.key === " " && !e.target.closest?.("input, textarea, select")) e.preventDefault();
  });

  function mount(element, onPlayer, opts) {
    box = element;
    if (onPlayer) playerChanged = onPlayer;
    options = { ...options, ...opts };
    mountList();
    // A popup over the dimmed page. Clicking the dimmed part closes it.
    document.body.insertAdjacentHTML("beforeend", `<div class="scrim" id="player-scrim" hidden data-player="close"></div>
    <div class="player" id="player" hidden role="dialog" aria-modal="true" aria-label="Player">
      <div class="player-bar">
        <div class="player-info" id="player-info"></div>
        <button class="btn sm press" id="player-prev" data-player="prev" ${options.browse ? `title="Previous clip (P)"` : ""}>Previous</button>
        <button class="btn sm press" id="player-next" data-player="next" ${options.browse ? `title="Next clip (N)"` : ""}>Next</button>
        <button class="btn sm ghost icon press star-btn" id="player-star" data-player="star" aria-label="Star">${STAR}</button>
        <button class="btn sm press" id="player-trim-btn" data-player="trim" title="Cut it down and save the result as a new clip (I and O set the start and end)"><svg viewBox="0 0 16 16"><circle cx="4" cy="4.5" r="2"/><circle cx="4" cy="11.5" r="2"/><path d="M5.6 5.6L13 12M5.6 10.4L13 4"/></svg>Trim</button>
        <button class="btn sm press" id="player-repair" data-player="repair" hidden title="This recording was never finished, probably because tape or Windows stopped while it was recording. Repair finishes it in place, keeping everything that reached the disk.">Repair</button>
        <button class="btn sm pri press" id="player-share" data-player="share">Copy link</button>
        <div class="menu-wrap">
          <button class="btn sm ghost icon press" data-player="menu" title="More" aria-label="More"><svg viewBox="0 0 16 16"><circle cx="3.5" cy="8" r=".6"/><circle cx="8" cy="8" r=".6"/><circle cx="12.5" cy="8" r=".6"/></svg></button>
          <div class="menu" id="player-menu" hidden></div>
        </div>
        <span class="keys-help" tabindex="0" role="note" title="${KEY_HELP}${options.browse ? " · N/P or ↓/↑ next/previous clip" : ""} · Esc closes" aria-label="Keyboard keys">?</span>
        <button class="btn sm ghost icon press" data-player="close" title="Close (Esc)" aria-label="Close"><svg viewBox="0 0 16 16"><path d="M4 4l8 8M12 4l-8 8"/></svg></button>
      </div>
      <video id="player-video" controls></video>
      <div class="player-note" id="player-note" hidden>This video can't play here, usually because Windows is missing the format's codec. It should still open in your default app or in a browser.</div>
      <div class="trim" id="player-trim" hidden></div>
    </div>`);
    const v = video();
    for (const type of ["play", "pause", "seeking", "seeked"]) v.addEventListener(type, followPlayhead);
    v.volume = Number(localStorage.getItem("volume") ?? 1);
    v.addEventListener("volumechange", () => localStorage.setItem("volume", v.volume));
    v.addEventListener("error", () => {
      if (!isOpen() || !v.getAttribute("src")) return;
      v.hidden = true;
      $("player-note").hidden = false;
    });
  }

  document.addEventListener("change", (e) => {
    if (!e.target.matches(".game-pick")) return;
    game = e.target.value;
    renderList(true);
    resync();
  });

  document.addEventListener("click", (e) => {
    if (!e.target.closest(".menu-wrap")) closeMenu();
    const target = e.target.closest("[data-play],[data-kind],[data-player]");
    if (!target) return;
    const { play: path, kind: wanted, player: action } = target.dataset;
    if (path) return play(path);
    if (wanted) {
      if (wanted === "reset") return resetFilters();
      kind = wanted;
      renderList(true);
      return resync();
    }
    const clip = playing();
    if (action !== "delete") deleteArmed = 0;
    switch (action) {
      case "prev": return show(index() - 1);
      case "next": return show(index() + 1);
      case "prev-marker": return jumpMarker(-1);
      case "next-marker": return jumpMarker(1);
      case "close": return stop();
      case "star": return toggleStar();
      case "menu": return openMenu();
      case "rename": return startRename();
      case "delete": return remove();
      case "trim": return openTrim();
      case "repair": return repair();
      case "trim-start": return trim && setEdge("start", video().currentTime);
      case "trim-end": return trim && setEdge("end", video().currentTime);
      case "trim-cancel": return closeTrim();
      case "trim-save": return saveTrim();
      case "trim-share": return clip && trim && Cloud.share(clip, { start: trim.start, end: trim.end });
      case "reveal": closeMenu(); return clip && invoke("reveal_file", { path: clip.path });
      case "external": closeMenu(); return clip && invoke("open_file", { path: clip.path });
      case "share": return clip && Cloud.share(clip);
    }
  });

  // While its window is hidden. Loading the list afterwards picks the thumbnails up again.
  const sleep = (on) => (asleep = on);

  return { mount, load, changeFolder, play, stop, sleep, isOpen, escape, makeThumb };
})();
