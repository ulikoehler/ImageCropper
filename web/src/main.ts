// ImageCropper web client — Canvas2D implementation over the WS
// protocol (TypeScript/Vite port of the original app.js). The WebGPU/wasm
// client replaces this; the protocol is the same.

import {
  BK_FULL_CHUNK,
  BK_FULL_HEAD,
  BK_GET_FULL,
  BK_GET_MANIFEST,
  BK_MANIFEST,
  CL_ACTION,
  CL_BAD_PREVIEW,
  CL_CREDIT,
  CL_FOCUS,
  CL_HELLO,
  CL_PAUSE,
  CL_PING,
  CL_RESUME,
  CL_VIEWPORT,
  CL_WANT,
  EV_EVENT,
  EV_PONG,
  EV_THUMB,
  EV_THUMB_BATCH,
  frame,
  str,
  token,
  u32s,
  unframe,
  type Frame,
  type Manifest,
} from "./protocol";
import {
  S,
  canvas,
  ctx,
  fsBar,
  fsCopyEl,
  fsPathEl,
  helpEl,
  hudEl,
  statusEl,
  topEl,
  type DragState,
} from "./state";
import {
  applyPatch,
  bulkRequest,
  connect,
  decodeThumb,
  failBulkRequests,
  itemKey,
  onBulk,
  onDecoded,
  onThumb,
  pumpWants,
  refreshManifest,
  restoreIndex,
  restoreSelection,
  restoreThumbs,
  snapshotSelection,
  snapshotThumbs,
  startHousekeeping,
} from "./net";
import { onData } from "./events";
import {
  aspect,
  draw,
  ensureSpin,
  fetchScreen,
  firstLiveAtOrAfter,
  formatSize,
  fsItemPath,
  layout,
  rowH,
  rowY,
  scrollToIndex,
  scheduleDraw,
  selBytes,
  tileAt,
  tileNearest,
  tileRects,
} from "./render";
import {
  cropClickDevice,
  cropDirName,
  cropKey,
  cropPointerDown,
  cropPointerMove,
  cropSync,
  drawCrop,
  enterCrop,
  exitCrop,
  nextTag,
  startCropLoop,
} from "./crop";

// ---- e2e/debug surface ----
// The Playwright specs drive the UI through page.evaluate() on the same
// globals the vanilla app.js exposed as top-level bindings. Module scope
// hides them, so re-publish them on window: live getter+setter pairs for
// mutable state (specs assign e.g. `focus = i`, `tileH = 600`), plain
// writable properties for functions/constants, and the WS dispatch goes
// through window.onData/onBulk so specs can wrap them.

// Mutable S fields → live accessors.
for (const k of [
  "view", "crop", "items", "manifest", "selected", "thumbs", "pending",
  "pendingActions", "pendingPatches", "fsMode", "screenBmp", "screenIdx",
  "screenFetching", "screenFail", "focus", "anchor", "scrollY", "tileH",
  "zoom", "viewW", "rows", "layoutDirty", "layoutW", "drag",
  "suppressClick", "mouseX", "mouseY", "scanEnded", "manifestResynced",
  "reloading", "scanning", "scanErrs", "mouseSelect", "creditBudget",
  "wantQ", "wantCtr", "wantSlots", "decPool", "decJobs", "decRetry",
  "srvErrs", "bulkWs", "dataWs", "icStats",
] as const) {
  Object.defineProperty(window, k, {
    get: () => (S as unknown as Record<string, unknown>)[k],
    set: (v: unknown) => {
      (S as unknown as Record<string, unknown>)[k] = v;
    },
    configurable: true,
  });
}

// Stable DOM refs.
for (const [k, el] of [
  ["canvas", canvas],
  ["statusEl", statusEl],
  ["topEl", topEl],
  ["helpEl", helpEl],
  ["hudEl", hudEl],
  ["fsBar", fsBar],
  ["fsPathEl", fsPathEl],
  ["fsCopyEl", fsCopyEl],
] as const) {
  (window as unknown as Record<string, unknown>)[k] = el;
}

// ctx is stable too.
(window as unknown as Record<string, unknown>).ctx = ctx;

// Protocol constants.
for (const [k, v] of Object.entries({
  EV_EVENT, EV_THUMB, EV_THUMB_BATCH, EV_PONG,
  CL_HELLO, CL_WANT, CL_VIEWPORT, CL_FOCUS, CL_ACTION, CL_CREDIT,
  CL_PAUSE, CL_RESUME, CL_PING, CL_BAD_PREVIEW,
  BK_MANIFEST, BK_FULL_HEAD, BK_FULL_CHUNK, BK_GET_MANIFEST, BK_GET_FULL,
})) {
  (window as unknown as Record<string, unknown>)[k] = v;
}
(window as unknown as Record<string, unknown>).token = token;

// Functions — writable so specs can wrap/replace them (onData especially).
const win = window as unknown as Record<string, unknown>;
for (const [k, fn] of Object.entries({
  // protocol
  frame, unframe, u32s, str,
  // net
  connect, bulkRequest, onBulk, failBulkRequests, snapshotThumbs,
  restoreThumbs, itemKey, snapshotSelection, restoreSelection,
  restoreIndex, refreshManifest, applyPatch, pumpWants, decodeThumb,
  onDecoded, onThumb, startHousekeeping,
  // render
  layout, rowY, rowH, aspect, tileRects, firstLiveAtOrAfter,
  scrollToIndex, tileAt, tileNearest, fsItemPath, formatSize, selBytes,
  scheduleDraw, ensureSpin, draw, fetchScreen,
  // crop
  enterCrop, exitCrop, cropSync, cropDirName, cropKey, cropPointerDown,
  cropPointerMove, cropClickDevice, drawCrop, startCropLoop, nextTag,
  // events
  onData,
})) {
  win[k] = fn;
}

// ---- input ----
// Tags carry a per-client random namespace in the high 12 bits — the
// action-done broadcast reaches every client, so foreign tags must not
// collide with ours. (Multiplication, not << — JS bitwise ops go int32
// and would turn high tags negative.)

const dpr = () => devicePixelRatio;

addEventListener("wheel", (e) => {
  if (S.fsMode || S.view === "crop") return;
  S.scrollY = Math.max(0, S.scrollY + e.deltaY * dpr());
  scheduleDraw();
});

addEventListener("keydown", (e) => {
  if (S.view === "crop") {
    cropKey(e);
    return;
  }
  const cols = () =>
    Math.max(1, Math.floor(canvas.width / (S.tileH * S.zoom)));
  if (e.key === "+" || e.key === "=") {
    S.zoom *= 1.1;
    S.layoutDirty = true;
    scheduleDraw();
  } else if (e.key === "-") {
    S.zoom /= 1.1;
    S.layoutDirty = true;
    scheduleDraw();
  } else if (
    e.key.toLowerCase() === "w" &&
    !e.ctrlKey &&
    !e.metaKey
  ) {
    S.viewW = e.shiftKey
      ? Math.min(1, S.viewW * 1.25)
      : Math.max(0.05, S.viewW / 1.25);
    S.layoutDirty = true;
    scheduleDraw();
  } else if (
    e.key === "Delete" ||
    (e.key.toLowerCase() === "m" && !e.ctrlKey && !e.metaKey)
  ) {
    const kind = e.key === "Delete" ? "delete" : "move";
    // No selection → the focused tile is the target (native parity).
    const targets = S.selected.size
      ? [...S.selected]
      : S.items[S.focus] && !S.items[S.focus].removed
        ? [S.focus]
        : [];
    const at = targets.length ? Math.min(...targets) : S.focus;
    for (const i of targets) {
      const it = S.items[i];
      if (!it || it.removed) continue;
      const tag = nextTag();
      S.pendingActions.set(tag, {
        kind,
        at: Date.now(),
        queued: false,
        ids: [it.id],
      });
      // Optimistic: the tile vanishes now, the FS op lands async.
      it.removed = true;
      S.thumbs.delete(it.id);
      // `path` is the resync-proof target: ids are positional and get
      // reassigned by manifest rebuilds, the path does not.
      const dir = S.manifest ? S.manifest.dirs[it.dir_index] || "" : "";
      if (S.dataWs && S.dataWs.readyState === 1)
        S.dataWs.send(
          frame(
            CL_ACTION,
            0,
            str(
              JSON.stringify({
                tag,
                kind,
                id: it.id,
                sig: it.sig,
                path: dir ? dir + "/" + it.name : it.name,
              }),
            ),
          ),
        );
    }
    S.selected.clear();
    S.layoutDirty = true;
    // Scroll to the survivor at the deletion point (or the last
    // remaining image when the deleted block ran to the end) — but
    // only when it isn't already on screen: deleting visible tiles
    // reflows the next rows into view on their own.
    const f = firstLiveAtOrAfter(at);
    if (f >= 0) {
      S.focus = f;
      S.anchor = f;
      const r = tileRects().find((t) => t.i === f);
      if (
        !(
          r &&
          r.y + r.h > S.scrollY &&
          r.y < S.scrollY + canvas.height
        )
      )
        scrollToIndex(f);
    }
    scheduleDraw();
  } else if (
    (e.key === "f" || e.key === "F") &&
    !e.ctrlKey &&
    !e.metaKey &&
    !e.repeat
  ) {
    // Toggle fullscreen preview. Hover picks the entry image once;
    // from then on only Left/Right move the viewed image.
    if (S.fsMode) S.fsMode = false;
    else {
      S.fsMode = true;
      const h = tileAt(S.mouseX * dpr(), S.mouseY * dpr() + S.scrollY);
      if (h >= 0) {
        S.focus = h;
        S.anchor = h;
      }
    }
    scheduleDraw();
  } else if (e.key === "Escape" && S.fsMode) {
    S.fsMode = false;
    scheduleDraw();
  } else if (
    e.key === "c" &&
    !e.ctrlKey &&
    !e.metaKey &&
    !e.altKey
  ) {
    // Crop the focused tile — single-image session, Esc/save returns here.
    if (S.items[S.focus] && !S.items[S.focus].removed)
      enterCrop({ idx: S.focus });
  } else if (e.key === "Escape") {
    // no-op
  } else if (e.key.startsWith("Arrow")) {
    if (S.fsMode) {
      // Fullscreen mode: Left/Right step through live images, skipping
      // tombstones; Up/Down do nothing.
      if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
        const dir = e.key === "ArrowLeft" ? -1 : 1;
        for (let j = S.focus + dir; j >= 0 && j < S.items.length; j += dir)
          if (S.items[j] && !S.items[j].removed) {
            S.focus = j;
            S.anchor = j;
            break;
          }
        scheduleDraw();
      }
      e.preventDefault();
      return;
    }
    const n = S.items.length;
    let nf = S.focus;
    if (e.key === "ArrowRight") nf = Math.min(n - 1, S.focus + 1);
    if (e.key === "ArrowLeft") nf = Math.max(0, S.focus - 1);
    if (e.key === "ArrowDown") nf = Math.min(n - 1, S.focus + cols());
    if (e.key === "ArrowUp") nf = Math.max(0, S.focus - cols());
    if (e.ctrlKey) {
      S.focus = nf;
    } else if (e.shiftKey) {
      const [a, b] = [Math.min(S.anchor, nf), Math.max(S.anchor, nf)];
      for (let i = a; i <= b; i++)
        if (S.items[i] && !S.items[i].removed) S.selected.add(i);
      S.focus = nf;
    } else {
      S.focus = nf;
      S.anchor = nf;
      S.selected = new Set([nf]);
    }
    scheduleDraw();
  } else if (e.key === "Home" || e.key === "End") {
    // Jump to the first/last live image — the selection is never reset:
    // plain Home/End only moves focus (anchor stays put so a later
    // Shift+Arrow still extends from where the user anchored), and
    // Shift+Home/End extends the selection from the anchor to the edge.
    const t = S.items.length
      ? e.key === "Home"
        ? firstLiveAtOrAfter(0)
        : firstLiveAtOrAfter(S.items.length - 1)
      : -1;
    if (t >= 0) {
      if (e.shiftKey) {
        const [a, b] = [Math.min(S.anchor, t), Math.max(S.anchor, t)];
        for (let i = a; i <= b; i++)
          if (S.items[i] && !S.items[i].removed) S.selected.add(i);
      }
      S.focus = t;
      const r = tileRects().find((t2) => t2.i === t),
        H = canvas.height,
        m = 8 * dpr();
      if (r) {
        if (r.y < S.scrollY) S.scrollY = Math.max(0, r.y - m); // above → top-align
        else if (r.y + r.h > S.scrollY + H)
          S.scrollY = r.y + r.h + m - H; // below → bottom-align
      }
    }
    scheduleDraw();
    e.preventDefault();
  } else if (e.key === "d" || e.key === "D") {
    // Download the untouched original file of the focused tile.
    const it = S.items[S.focus];
    if (it && !it.removed) {
      const a = document.createElement("a");
      a.href = `/orig?id=${it.id}&token=${encodeURIComponent(token)}`;
      a.download = it.name;
      document.body.appendChild(a);
      a.click();
      a.remove();
    }
    e.preventDefault();
  } else if (e.key === " ") {
    S.selected.has(S.focus)
      ? S.selected.delete(S.focus)
      : S.selected.add(S.focus);
    scheduleDraw();
    e.preventDefault();
  } else if (e.key === "a" && e.ctrlKey) {
    for (let i = 0; i < S.items.length; i++)
      if (S.items[i] && !S.items[i].removed) S.selected.add(i);
    scheduleDraw();
    e.preventDefault();
  }
});

canvas.addEventListener("mousedown", (e) => {
  if (S.view === "crop") {
    if (e.button !== 0) return;
    cropPointerDown(
      e.clientX * dpr(),
      e.clientY * dpr(),
      e.ctrlKey || e.metaKey,
    );
    e.preventDefault();
    return;
  }
  if (S.fsMode || e.button !== 0) return;
  const x = e.clientX * dpr(),
    y = e.clientY * dpr() + S.scrollY;
  const a = tileAt(x, y);
  const drag: DragState = {
    x0: x,
    y0: y,
    anchor: a >= 0 ? a : tileNearest(x, y),
    mode: e.ctrlKey || e.metaKey ? 2 : e.shiftKey ? 1 : 0,
    base: new Set(S.selected),
    rect: null,
  };
  S.drag = drag;
  e.preventDefault();
});

addEventListener("mousemove", (e) => {
  S.mouseX = e.clientX;
  S.mouseY = e.clientY;
  if (S.view === "crop") {
    cropPointerMove(e.clientX * dpr(), e.clientY * dpr());
    return;
  }
  if (S.fsMode) return; // fullscreen view does not follow the pointer
  const drag = S.drag;
  if (!drag) return;
  const x = e.clientX * dpr(),
    y = e.clientY * dpr() + S.scrollY;
  const dx = x - drag.x0,
    dy = y - drag.y0;
  if (!drag.rect && dx * dx + dy * dy < 36) return; // <6px = still a click
  drag.rect = {
    x: Math.min(drag.x0, x),
    y: Math.min(drag.y0, y),
    w: Math.abs(dx),
    h: Math.abs(dy),
  };
  let hits: Set<number>;
  if (S.mouseSelect === "rubber-band") {
    hits = new Set();
    for (const t of tileRects())
      if (
        t.x < drag.rect!.x + drag.rect!.w &&
        t.x + t.w > drag.rect!.x &&
        t.y < drag.rect!.y + drag.rect!.h &&
        t.y + t.h > drag.rect!.y
      )
        hits.add(t.i);
  } else {
    // sequence: contiguous index run anchor..cursor-tile
    hits = new Set();
    const c0 = tileAt(x, y),
      cur = c0 >= 0 ? c0 : tileNearest(x, y);
    if (drag.anchor < 0) drag.anchor = cur;
    if (drag.anchor >= 0 && cur >= 0)
      for (let i = Math.min(drag.anchor, cur); i <= Math.max(drag.anchor, cur); i++)
        if (S.items[i] && !S.items[i].removed) hits.add(i);
  }
  const b = drag.base;
  S.selected =
    drag.mode === 1
      ? new Set([...b, ...hits])
      : drag.mode === 2
        ? new Set(
            [...b].filter((i) => !hits.has(i)).concat(
              [...hits].filter((i) => !b.has(i)),
            ),
          )
        : hits;
  scheduleDraw();
});

addEventListener("mouseup", (e) => {
  if (e.button !== 0) return;
  if (S.view === "crop") {
    if (S.crop) S.crop.drag = null;
    scheduleDraw();
    return;
  }
  if (S.drag && S.drag.rect) S.suppressClick = true;
  S.drag = null;
  scheduleDraw();
});

addEventListener("keyup", (e) => {
  if (S.view !== "crop" || !S.crop) return;
  if (S.crop.arrows.has(e.key)) {
    S.crop.arrows.delete(e.key);
    scheduleDraw();
  }
  if (e.key.toLowerCase() === "p" && S.crop.previewOn) {
    S.crop.previewOn = false;
    S.crop.previewBmp = null;
    scheduleDraw();
  }
});

addEventListener("blur", () => {
  if (S.crop) {
    S.crop.arrows.clear();
    S.crop.drag = null;
    if (S.crop.previewOn) {
      S.crop.previewOn = false;
      S.crop.previewBmp = null;
      scheduleDraw();
    }
  }
});

document.addEventListener("mouseleave", () => {
  S.mouseX = S.mouseY = -1;
});

canvas.addEventListener("click", (e) => {
  if (S.view === "crop") {
    cropClickDevice(e.clientX * dpr(), e.clientY * dpr());
    return;
  }
  if (S.fsMode) return;
  if (S.suppressClick) {
    S.suppressClick = false;
    return;
  }
  const mx = e.clientX * dpr(),
    my = e.clientY * dpr() + S.scrollY;
  for (const t of tileRects()) {
    if (mx >= t.x && mx < t.x + t.w && my >= t.y && my < t.y + t.h) {
      if (e.shiftKey) {
        const [a, b] = [Math.min(S.anchor, t.i), Math.max(S.anchor, t.i)];
        for (let i = a; i <= b; i++)
          if (S.items[i] && !S.items[i].removed) S.selected.add(i);
      } else if (e.ctrlKey || e.metaKey) {
        S.selected.has(t.i) ? S.selected.delete(t.i) : S.selected.add(t.i);
        S.anchor = t.i;
      } else {
        S.selected = new Set([t.i]);
        S.anchor = t.i;
      }
      S.focus = t.i;
      scheduleDraw();
      break;
    }
  }
});

// Double-click a tile: crop it as a single-image session (Esc returns
// here). The first click already focused/selected it.
canvas.addEventListener("dblclick", (e) => {
  if (S.view === "crop" || S.fsMode) return;
  const mx = e.clientX * dpr(),
    my = e.clientY * dpr() + S.scrollY;
  for (const t of tileRects()) {
    if (mx >= t.x && mx < t.x + t.w && my >= t.y && my < t.y + t.h) {
      if (S.items[t.i] && !S.items[t.i].removed) enterCrop({ idx: t.i });
      return;
    }
  }
});

addEventListener("resize", () => {
  S.layoutDirty = true;
  scheduleDraw();
});

fsCopyEl.onclick = () => {
  const p = fsItemPath(S.focus);
  if (!p) return;
  const done = () => {
    fsCopyEl.textContent = "copied";
    setTimeout(() => (fsCopyEl.textContent = "copy"), 1200);
  };
  const legacy = () => {
    // clipboard API needs a secure context
    const ta = document.createElement("textarea");
    ta.value = p;
    document.body.appendChild(ta);
    ta.select();
    try {
      document.execCommand("copy");
      done();
    } catch (e) {
      /* noop */
    }
    ta.remove();
  };
  if (navigator.clipboard)
    navigator.clipboard.writeText(p).then(done, legacy);
  else legacy();
};

// ---- debug instrumentation (ic() / icServer() in the JS console) ----
const icStats = S.icStats;
window.addEventListener("error", (e) => {
  icStats.errs.push(`${Date.now()}: ${e.message} @${e.lineno}`);
  if (icStats.errs.length > 50) icStats.errs.shift();
});
window.addEventListener("unhandledrejection", (e) => {
  icStats.errs.push(`${Date.now()}: rejection ${e.reason}`);
  if (icStats.errs.length > 50) icStats.errs.shift();
});

// Snapshot of everything that can stall the thumbnail pipeline.
(window as unknown as Record<string, unknown>).ic = function () {
  const now = Date.now(),
    s = {
      items: S.items.length,
      live: S.items.reduce((n, i) => n + (i && !i.removed ? 1 : 0), 0),
      manifestVersion: S.manifest && S.manifest.version,
      dirs: S.manifest ? S.manifest.dirs.length : 0,
      thumbs: S.thumbs.size,
      pending: S.pending.size,
      pendingOldestMs: S.pending.size
        ? Math.max(...[...S.pending.values()].map((at) => now - at))
        : 0,
      pendingIds: [...S.pending.keys()],
      wantQ: S.wantQ.length,
      wantSlots: [...S.wantSlots].map(([id, sl]) => ({
        req: id,
        left: sl.left.size,
        ids: [...sl.left],
        ageMs: now - sl.at,
      })),
      scanning: S.scanning,
      scanErrs: S.scanErrs,
      reloading: S.reloading,
      ws: {
        data: S.dataWs && S.dataWs.readyState,
        bulk: S.bulkWs && S.bulkWs.readyState,
      },
      stats: icStats,
      decJobs: [...S.decJobs].map(([id, j]) => ({
        id,
        w: j.w,
        ageMs: now - j.at,
      })),
      decRetry: [...S.decRetry].map(([id, r]) => ({
        id,
        n: r.n,
        nextInMs: r.next - now,
      })),
      decWorkers: S.decPool.length,
      fsMode: S.fsMode,
      focus: S.focus,
      screenIdx: S.screenIdx,
      screenFetching: [...S.screenFetching],
      pendingActions: [...S.pendingActions].map(([t, a]) => ({
        tag: t,
        kind: a.kind,
        queued: a.queued,
        ids: a.ids,
        ageMs: now - a.at,
      })),
      layout: {
        rows: S.rows.length,
        scrollY: S.scrollY,
        tileH: S.tileH,
        zoom: S.zoom,
      },
      // Manifest entry sanity: 0x0 dims here = aspect falls back to 1 and
      // tiles render square/stretched; a sig that doesn't match the file on
      // disk = every action fails "stale signature".
      sample: (function () {
        const out = [];
        for (let i = 0; i < S.items.length && out.length < 6; i++) {
          const it = S.items[i];
          if (!it) continue;
          const b = S.thumbs.get(i);
          out.push({
            id: i,
            name: it.name,
            w: it.w,
            h: it.h,
            sig: String(it.sig),
            dir: S.manifest ? S.manifest.dirs[it.dir_index] : undefined,
            thumb: b ? `${b.width}x${b.height}` : null,
          });
        }
        return out;
      })(),
    };
  console.log(s);
  return s;
};

// Server-side counters (/debugz) — resolves "is the server still pushing?".
(window as unknown as Record<string, unknown>).icServer = function () {
  return fetch("/debugz")
    .then((r) => r.json())
    .then((j) => {
      console.log(j);
      return j;
    });
};

// ---- boot ----
async function boot() {
  statusEl.textContent = "connecting…";
  const bulk = await connect("/bulk"),
    data = await connect("/data");
  S.bulkWs = bulk;
  S.dataWs = data;
  // Dispatch through window so specs/debug can wrap onData/onBulk.
  bulk.onmessage = (e) =>
    (window as unknown as Record<string, (f: Frame) => void>).onBulk(
      unframe(e.data as ArrayBuffer),
    );
  bulk.onclose = () => {
    // Dead socket → pending bulkRequests would hang forever otherwise.
    failBulkRequests("bulk socket closed");
    S.reloading = true;
    statusEl.textContent = "bulk connection closed — reloading…";
    setTimeout(() => location.reload(), 1500);
  };

  // /data: hello then handle thumbs+events. onclose must be armed before
  // the first await below — a mid-boot death is otherwise invisible.
  data.onmessage = (e) =>
    (window as unknown as Record<string, (f: Frame) => void>).onData(
      unframe(e.data as ArrayBuffer),
    );
  data.onclose = () => {
    S.reloading = true;
    statusEl.textContent = "connection closed — reloading…";
    setTimeout(() => location.reload(), 1500);
  };
  data.send(
    frame(CL_HELLO, 0, str(JSON.stringify({ token, manifest_version: 0 }))),
  );

  // /bulk: manifest (chunked)
  statusEl.textContent = "loading manifest…";
  const { body } = await bulkRequest(BK_GET_MANIFEST, u32s(1, 0));
  const m = JSON.parse(new TextDecoder().decode(body)) as Manifest;
  S.manifest = m;
  S.mouseSelect = m.mouse_select || "sequence";
  S.items = m.items;
  // Patches that raced the manifest pull apply now, in order.
  S.pendingPatches.forEach(applyPatch);
  S.pendingPatches = [];
  statusEl.textContent = "";
  if (m.mode === "Crop") enterCrop({});
  else {
    S.layoutDirty = true;
    draw();
  }

  // credits: keep the push pipeline fed
  const grant = () => {
    if (data.readyState === 1) {
      data.send(
        frame(
          CL_CREDIT,
          0,
          (() => {
            const b = new Uint8Array(8),
              v = new DataView(b.buffer);
            v.setBigUint64(0, BigInt(S.creditBudget), true);
            return b;
          })(),
        ),
      );
    }
  };
  grant();
  setInterval(grant, 500);
}

startHousekeeping();

boot().catch((e) => {
  // A socket-close already scheduled a reload — don't prompt on top of it.
  if (S.reloading) return;
  // WS upgrade refused — most likely auth (--auth=token / -p password).
  statusEl.textContent = "connect failed — " + e;
  const t = prompt(
    "Connection refused — enter the server token/password to retry:",
  );
  if (t != null && t !== "") {
    const u = new URL(location.href);
    u.searchParams.set("token", t);
    location.href = u.href;
  }
});
