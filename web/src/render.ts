// Rendering: justified album layout, the draw() dispatcher (album grid /
// fullscreen preview / crop view), thumbnail want-queueing and the
// fullscreen 1920-class fetch. Ports the middle of the original app.js.

import { BK_GET_FULL } from "./protocol";
import {
  S,
  canvas,
  ctx,
  fsBar,
  fsPathEl,
  topEl,
  type Row,
} from "./state";
import { bulkRequest, pumpWants } from "./net";
import { drawCrop } from "./crop";

// ---- justified layout (same math as the native album) ----
// `w`/`W` restrict the viewer: the grid lays out inside
// canvas.width*viewW and renders centered with margins.
const viewWpx = () => canvas.width * S.viewW;
const xOff = () => (canvas.width - viewWpx()) / 2;

export function layout() {
  // Rows only change when items/tombstones, zoom, viewW or the canvas
  // width change — not on every scroll. Skip the O(N) rebuild otherwise.
  if (!S.layoutDirty && canvas.width === S.layoutW) return;
  S.layoutDirty = false;
  S.layoutW = canvas.width;
  S.rows = [];
  const W = viewWpx();
  const target = S.tileH * S.zoom;
  let cur: number[] = [],
    curW = 0;
  for (let i = 0; i < S.items.length; i++) {
    const it = S.items[i];
    if (!it || it.removed) continue; // tombstones/holes keep id positions
    const w = aspect(i) * target;
    if (curW + w > W && cur.length) {
      S.rows.push({ ids: cur, w: curW });
      cur = [];
      curW = 0;
    }
    cur.push(i);
    curW += w;
  }
  if (cur.length) S.rows.push({ ids: cur, w: curW, last: true });
}

export function rowY(ri: number) {
  let y = 0;
  for (let r = 0; r < ri; r++) y += rowH(S.rows[r]);
  return y;
}

export function rowH(row: Row) {
  const target = S.tileH * S.zoom,
    W = viewWpx();
  if (row.last)
    return Math.min(
      target,
      W / row.ids.reduce((s, i) => s + aspect(i), 0),
    );
  return (target * (W / row.w)) / 1 || 0;
}

// Item dims are authoritative; when the manifest has none (0x0 — sniff
// failed or a stale entry), fall back to the decoded thumbnail's real
// aspect so tiles never render stretched into a wrong box.
export function aspect(i: number): number {
  const it = S.items[i];
  if (!it || it.removed) return 1;
  if (it.h > 0 && it.w > 0) return it.w / it.h;
  const b = S.thumbs.get(i);
  return b && b.height > 0 ? b.width / b.height : 1;
}

export interface TileRect {
  i: number;
  x: number;
  y: number;
  w: number;
  h: number;
}

export function tileRects(): TileRect[] {
  layout(); // no-op when clean — scrollToIndex may run before a draw
  const out: TileRect[] = [];
  let y = 0;
  for (const row of S.rows) {
    const h = rowH(row);
    let x = xOff();
    const scale = row.last ? h / (S.tileH * S.zoom) : viewWpx() / row.w;
    for (const i of row.ids) {
      const w = aspect(i) * S.tileH * S.zoom * scale;
      out.push({ i, x, y, w, h });
      x += w;
    }
    y += h;
  }
  return out;
}

// After a bulk remove, land on the first live tile at/after `i`
// (falls back to the last live tile — the "last non deleted image").
export function firstLiveAtOrAfter(i: number): number {
  for (let j = i; j < S.items.length; j++)
    if (S.items[j] && !S.items[j].removed) return j;
  for (let j = Math.min(i, S.items.length - 1); j >= 0; j--)
    if (S.items[j] && !S.items[j].removed) return j;
  return -1;
}

export function scrollToIndex(i: number) {
  const r = tileRects().find((t) => t.i === i);
  if (r) S.scrollY = Math.max(0, r.y - 8 * devicePixelRatio);
}

// ---- drag-select state (mode comes from the manifest) ----
export const tileAt = (x: number, y: number): number => {
  for (const t of tileRects())
    if (x >= t.x && x < t.x + t.w && y >= t.y && y < t.y + t.h) return t.i;
  return -1;
};
export const tileNearest = (x: number, y: number): number => {
  let b = -1,
    bd = Infinity;
  for (const t of tileRects()) {
    const dx = t.x + t.w / 2 - x,
      dy = t.y + t.h / 2 - y,
      d = dx * dx + dy * dy;
    if (d < bd) {
      bd = d;
      b = t.i;
    }
  }
  return b;
};

// ---- `f` fullscreen preview (1920-class JPEG from /bulk) ----
export const fsItemPath = (i: number): string => {
  const it = S.items[i];
  return it && S.manifest
    ? `${S.manifest.dirs[it.dir_index]}/${it.name}`
    : "";
};

// Last mouse position in client coords (-1 = outside). Consulted once
// when `f` mode is entered — the fullscreen preview does not follow
// the pointer; Left/Right arrows navigate instead.
export const formatSize = (b: number): string => {
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0,
    v = b;
  while (v >= 1024 && i < u.length - 1) {
    v /= 1024;
    i++;
  }
  return i ? `${v.toFixed(1)} ${u[i]}` : `${v} ${u[i]}`;
};

export const selBytes = () => {
  let s = 0;
  for (const i of S.selected) s += (S.items[i] && S.items[i].bytes) || 0;
  return s;
};

const screenFetching = S.screenFetching;
// Fullscreen produce failures reported by the server (empty/w=0 HEAD) or
// a dead bulk request — id -> {msg, next retry ms}. Same 60 s cap as the
// thumbnail backoff so a permanently bad file doesn't refetch per frame.
const screenFail = S.screenFail;

export async function fetchScreen(i: number) {
  const it = S.items[i];
  if (!it || it.removed || screenFetching.has(i)) return;
  const sf = screenFail.get(i);
  if (sf && sf.next > Date.now()) return;
  screenFetching.add(i);
  try {
    const b = new Uint8Array(14),
      v = new DataView(b.buffer);
    v.setUint32(0, it.id, true);
    v.setBigUint64(4, BigInt(it.sig), true);
    v.setUint8(12, 2);
    v.setUint8(13, 80); // fmt=2: ≤1920 screen preview
    const { body, head } = await bulkRequest(BK_GET_FULL, b);
    // w=0 head + empty body = server-side produce failure; the reason
    // rides after the fixed HEAD fields as UTF-8.
    if (!body.length || (head && head.w === 0)) {
      screenFail.set(i, {
        msg: (head && head.reason) || "preview unavailable",
        next: Date.now() + 60000,
      });
      if (S.fsMode) scheduleDraw();
      return;
    }
    const bmp = await createImageBitmap(
      new Blob([body], { type: "image/jpeg" }),
    );
    S.screenBmp = bmp;
    S.screenIdx = i;
    screenFail.delete(i);
    if (S.fsMode) scheduleDraw();
  } catch (e) {
    screenFail.set(i, {
      msg: String((e as Error)?.message || e),
      next: Date.now() + 60000,
    });
    if (S.fsMode) scheduleDraw();
  } finally {
    screenFetching.delete(i);
  }
}

// draw() is O(items) — during delete storms hundreds of patches and
// thumb pushes arrive per second, so calls are coalesced to one redraw
// per frame instead of one per event.
export function scheduleDraw() {
  if (S.drawQueued) return;
  S.drawQueued = true;
  requestAnimationFrame(() => {
    S.drawQueued = false;
    draw();
  });
}

// Rotating arc for a tile whose preview is still being generated. Driven
// by ensureSpin()'s rAF loop while any want is in flight — without it the
// spinner would only move when something else triggers a redraw.
function drawSpinner(cx: number, cy: number, r: number) {
  const ph = (performance.now() / 1000) * Math.PI * 2 * 0.7; // ~0.7 s per turn
  ctx.lineCap = "round";
  ctx.strokeStyle = "rgba(255,255,255,.14)";
  ctx.lineWidth = 3;
  ctx.beginPath();
  ctx.arc(cx, cy, r, 0, Math.PI * 2);
  ctx.stroke();
  ctx.strokeStyle = "rgba(255,255,255,.85)";
  ctx.beginPath();
  ctx.arc(cx, cy, r, ph, ph + Math.PI * 0.9);
  ctx.stroke();
  ctx.lineCap = "butt";
}

// Frames while previews are outstanding. draw() re-arms this as long as
// pending/wants remain, so it stops by itself when all thumbs arrived.
export function ensureSpin() {
  if (S.spinRAF) return;
  S.spinRAF = true;
  requestAnimationFrame(() => {
    S.spinRAF = false;
    draw();
  });
}

export function draw() {
  const W = (canvas.width = (innerWidth * devicePixelRatio) | 0),
    H = (canvas.height = (innerHeight * devicePixelRatio) | 0);
  // The canvas is sized here, so the layout (which uses canvas.width) must
  // be (re)computed inside draw() — boot calls draw() before canvas.width
  // is meaningful otherwise.
  layout();
  // Deletions and resyncs shrink the grid — clamp the scroll position so
  // the viewport can't strand past the new content end.
  S.scrollY = Math.min(S.scrollY, Math.max(0, rowY(S.rows.length) - H));
  canvas.style.width = innerWidth + "px";
  canvas.style.height = innerHeight + "px";
  if (S.view === "crop") {
    drawCrop();
    return;
  }
  ctx.fillStyle = "#111";
  ctx.fillRect(0, 0, W, H);
  fsBar.style.display = S.fsMode ? "flex" : "none";

  if (S.fsMode) {
    ctx.fillStyle = "#000";
    ctx.fillRect(0, 0, W, H);
    const fi = S.focus,
      it = S.items[fi];
    if (S.screenIdx === fi && S.screenBmp) {
      const s = Math.min(W / S.screenBmp.width, H / S.screenBmp.height),
        w = S.screenBmp.width * s,
        h = S.screenBmp.height * s;
      ctx.drawImage(S.screenBmp, (W - w) / 2, (H - h) / 2, w, h);
    } else {
      const sf = screenFail.get(fi);
      if (sf && sf.next > Date.now()) {
        ctx.fillStyle = "#888";
        ctx.font = `${16 * devicePixelRatio}px monospace`;
        ctx.fillText(
          `preview unavailable — ${sf.msg}`,
          W / 2 - 180 * devicePixelRatio,
          H / 2,
        );
      } else {
        if (it && !it.removed) fetchScreen(fi);
        ctx.fillStyle = "#888";
        ctx.font = `${16 * devicePixelRatio}px monospace`;
        ctx.fillText(
          "loading fullscreen preview…",
          W / 2 - 160 * devicePixelRatio,
          H / 2,
        );
      }
    }
    fsPathEl.textContent = fsItemPath(fi);
    fsPathEl.title = fsPathEl.textContent;
    let liveFs = 0;
    for (const it2 of S.items) if (it2 && !it2.removed) liveFs++;
    topEl.textContent = `${liveFs} images · fullscreen`;
    return;
  }
  // Missing tiles: everything on screen first, then the prefetch ring (one
  // screen ahead, a quarter behind). Rebuilt every frame so a scroll always
  // outranks whatever is still queued from the previous viewport — an
  // append-only queue lets offscreen ids starve the tiles you are looking at.
  const want: number[] = [],
    ahead: number[] = [],
    nowMs = Date.now();
  for (const t of tileRects()) {
    const y = t.y - S.scrollY;
    const rt = S.decRetry.get(t.i);
    const missing =
      !S.thumbs.has(t.i) &&
      !S.pending.has(t.i) &&
      (!rt || rt.next <= nowMs);
    if (y + t.h >= 0 && y <= H) {
      if (missing) {
        S.pending.set(t.i, Date.now());
        want.push(t.i);
      }
    } else if (missing && y + t.h >= -H / 4 && y <= H * 2) {
      S.pending.set(t.i, Date.now());
      ahead.push(t.i);
    }
    if (y + t.h < 0 || y > H) continue;
    const bmp = S.thumbs.get(t.i);
    if (bmp) ctx.drawImage(bmp, t.x, y, t.w, t.h);
    else {
      ctx.fillStyle = "#1c1c1c";
      ctx.fillRect(t.x, y, t.w, t.h);
      // No bitmap yet: a want is in flight → spinner (the server is
      // generating/serving it); a failed decode shows a static dim mark.
      if (S.pending.has(t.i))
        drawSpinner(t.x + t.w / 2, y + t.h / 2, Math.min(16, t.w / 6, t.h / 6));
      else if (S.decRetry.has(t.i)) {
        ctx.strokeStyle = "rgba(255,90,90,.6)";
        ctx.lineWidth = 2;
        ctx.lineCap = "round";
        const cx = t.x + t.w / 2,
          cy = y + t.h / 2,
          r = Math.min(10, t.w / 6, t.h / 6);
        ctx.beginPath();
        ctx.moveTo(cx - r, cy - r);
        ctx.lineTo(cx + r, cy + r);
        ctx.moveTo(cx + r, cy - r);
        ctx.lineTo(cx - r, cy + r);
        ctx.stroke();
        ctx.lineCap = "butt";
      }
    }
    if (S.selected.has(t.i)) {
      ctx.strokeStyle = "#4ea1ff";
      ctx.lineWidth = 4;
      ctx.strokeRect(t.x + 2, y + 2, t.w - 4, t.h - 4);
    }
    if (t.i === S.focus) {
      ctx.strokeStyle = "#fff";
      ctx.lineWidth = 2;
      ctx.strokeRect(t.x + 5, y + 5, t.w - 10, t.h - 10);
    }
  }
  if (S.drag && S.drag.rect) {
    const r = S.drag.rect,
      y = r.y - S.scrollY;
    ctx.fillStyle = "rgba(78,161,255,0.22)";
    ctx.fillRect(r.x, y, r.w, r.h);
    ctx.strokeStyle = "#4ea1ff";
    ctx.lineWidth = 2;
    ctx.strokeRect(r.x, y, r.w, r.h);
  }
  // Keep animating while the server still owes us previews.
  if (S.pending.size || S.wantQ.length || S.decJobs.size) ensureSpin();
  // Replace the queue with the current wish-list; release the `pending`
  // marker of anything dropped so a later frame can request it again.
  const wanted = new Set(want.concat(ahead));
  for (const id of S.wantQ) if (!wanted.has(id)) S.pending.delete(id);
  S.wantQ = want.concat(ahead);
  pumpWants();
  let delQ = 0,
    movQ = 0,
    live = 0;
  for (const a of S.pendingActions.values()) {
    if (a.kind === "delete") delQ++;
    else if (a.kind === "move") movQ++;
  }
  for (const it of S.items) if (it && !it.removed) live++;
  topEl.textContent =
    `${live} images · ${S.thumbs.size} cached · ${S.selected.size} selected` +
    `${S.selected.size ? ` (${formatSize(selBytes())})` : ""}` +
    `${delQ ? ` · deleting ${delQ}` : ""}` +
    `${movQ ? ` · moving ${movQ}` : ""}` +
    `${S.srvErrs.size ? ` · ${S.srvErrs.size} failed` : ""}` +
    `${S.scanning ? " · scanning…" : ""}`;
}
