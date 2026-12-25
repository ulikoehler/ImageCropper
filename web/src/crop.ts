// ============================ crop mode ============================
// Web port of the native crop UI (src/app/mod.rs, src/app/canvas.rs,
// src/selection.rs, src/ui.rs): same keys, same selection/handle math,
// same status strings and end screens — over the /bulk channel instead
// of wgpu. Entered when the manifest's mode is "Crop" (crop --serve),
// or from the album via 'c'/double-click (single-image session that
// drops back to the grid when done).

import {
  BK_GET_FULL,
  CL_ACTION,
  frame,
  str,
  type BulkReply,
} from "./protocol";
import {
  S,
  canvas,
  ctx,
  statusEl,
  topEl,
  hudEl,
  fsBar,
  type CropBitmap,
  type CropState,
  type HistEntry,
  type Sel,
} from "./state";
import { bulkRequest, itemKey } from "./net";
import { scheduleDraw } from "./render";

const CROP_HELP =
  "Enter: Save | Space: Next | S: Skip | Backspace: Prev | Delete: Trash | R: Rotate | P: Preview | A: Select All | H/W: Full Height/Width | Esc: Clear/Quit";
const ROT_OPS = ["None", "Cw90", "Rot180", "Ccw90"] as const; // indexed by quarter turns

const cropFmtName = () => (S.manifest && S.manifest.format) || "Avif";
const cropFmtExt = () =>
  ({ Jpg: "jpg", Png: "png", Webp: "webp", Avif: "avif" } as Record<
    string,
    string
  >)[cropFmtName()] || cropFmtName().toLowerCase();
const cropQuality = () => ((S.manifest?.quality ?? 0) | 0) || 70;
const cropResaveOn = () => !!(S.manifest && S.manifest.resave);
const cropSkipUnloadable = () =>
  !S.manifest || S.manifest.skip_unloadable !== false;

const liveItems = () => {
  let n = 0;
  for (const it of S.items) if (it && !it.removed) n++;
  return n;
};

export const cropDirName = (i: number): string | null => {
  const it = S.items[i];
  return it && S.manifest
    ? `${S.manifest.dirs[it.dir_index]}|${it.name}`
    : null;
};
const cropPathOf = (i: number): string => {
  const it = S.items[i];
  if (!it) return "";
  const d = S.manifest ? S.manifest.dirs[it.dir_index] || "" : "";
  return d ? d + "/" + it.name : it.name;
};
// Rust Path::extension / with_extension semantics.
const cropExtOf = (name: string): string | null => {
  const i = name.lastIndexOf(".");
  return i > 0
    ? name.slice(i + 1).toLowerCase()
    : i === 0
      ? null
      : "";
};
function withExtName(name: string, ext: string): string {
  const i = name.lastIndexOf(".");
  if (i <= 0) return name + "." + ext; // ".hidden"/no ext → append
  if (i === name.length - 1) return name.slice(0, -1) + "." + ext; // "a." → "a.ext"
  return name.slice(0, i) + "." + ext;
}
// Scope bounds: single-image sessions (album 'c') confine navigation to
// exactly one manifest slot; "all" sessions roam the whole live list.
const cropLo = () => (S.crop!.all ? 0 : S.crop!.singleIdx);
const cropHi = () =>
  S.crop!.all ? S.items.length : S.crop!.singleIdx + 1;
function cropFirstLive(): number {
  const lo = cropLo(),
    hi = cropHi();
  for (let i = lo; i < hi; i++)
    if (S.items[i] && !S.items[i].removed) return i;
  return -1;
}
function cropNextLive(i: number): number {
  const hi = cropHi();
  for (let j = i + 1; j < hi; j++)
    if (S.items[j] && !S.items[j].removed) return j;
  return -1;
}
function cropPrevStrict(i: number): number {
  const lo = cropLo();
  for (let j = Math.min(i, cropHi()) - 1; j >= lo; j--)
    if (S.items[j] && !S.items[j].removed) return j;
  return -1;
}
function cropLastLive(): number {
  const hi = cropHi(),
    lo = cropLo();
  for (let j = hi - 1; j >= lo; j--)
    if (S.items[j] && !S.items[j].removed) return j;
  return -1;
}
function cropOrdinal(idx: number): { n: number; tot: number } {
  let n = 0,
    tot = 0,
    lo = cropLo(),
    hi = cropHi();
  for (let i = lo; i < hi; i++) {
    const it = S.items[i];
    if (!it || it.removed) continue;
    tot++;
    if (i <= idx) n++;
  }
  return { n: Math.max(n, 1), tot: Math.max(tot, 1) };
}

// ---- identity / sync ----
// The current image is tracked by content key (dir|name|sig), falling
// back to dir|name (sig churn), then to its manifest slot — needed
// because an in-place crop/resave rewrites name+sig under the same id.
function cropResolveIdx(): number {
  const c = S.crop;
  if (!c) return -1;
  if (c.key)
    for (let i = 0; i < S.items.length; i++)
      if (S.items[i] && !S.items[i].removed && itemKey(i) === c.key)
        return i;
  if (c.dirName)
    for (let i = 0; i < S.items.length; i++)
      if (
        S.items[i] &&
        !S.items[i].removed &&
        cropDirName(i) === c.dirName
      )
        return i;
  if (!S.manifestResynced && c.idx >= 0 && c.idx < S.items.length) {
    const it = S.items[c.idx];
    if (it && !it.removed) return c.idx;
  }
  return -1;
}

// Called after every manifest mutation: re-anchor the cursor, reload
// when the underlying file changed, or move on when it departed.
export function cropSync() {
  const c = S.crop;
  if (!c || S.view !== "crop") return;
  const r = cropResolveIdx();
  // Positional fallback stays disabled until a content-key resolve
  // succeeds — after a resync, c.idx may point at a different file.
  if (r >= 0) S.manifestResynced = false;
  if (r >= 0) {
    const it = S.items[r];
    const changed =
      itemKey(r) !== c.key || cropDirName(r) !== c.dirName;
    c.idx = r;
    if (changed || (c.state === "empty" && it && !it.removed))
      cropLoad(r, {});
    scheduleDraw();
    return;
  }
  cropItemGone();
}

function cropItemGone() {
  const c = S.crop;
  if (!c || S.view !== "crop") return;
  if (!c.all) {
    exitCrop();
    return;
  }
  const pos = c.idx;
  let nxt = pos >= 0 ? cropNextLive(pos) : cropFirstLive();
  if (nxt < 0) nxt = cropPrevStrict(pos >= 0 ? pos : S.items.length);
  if (nxt >= 0) {
    cropLoad(nxt, {});
    return;
  }
  statusEl.textContent = S.scanEnded
    ? "No images remaining"
    : "Waiting for directory scan…";
  scheduleDraw();
}

// ---- image fetch (GET_FULL fmt=1: ≤3840 JPEG + decoded dims) ----
const CROP_CACHE_MAX = 6;
const cropCache = new Map<
  string,
  { bmp0: ImageBitmap; nw: number; nh: number }
>(); // itemKey -> unrotated bitmap
function cropCacheGet(k: string | null) {
  if (!k) return undefined;
  const v = cropCache.get(k);
  if (v) {
    cropCache.delete(k);
    cropCache.set(k, v);
  }
  return v;
}
function cropCachePut(
  k: string | null,
  v: { bmp0: ImageBitmap; nw: number; nh: number },
) {
  if (!k) return;
  cropCache.delete(k);
  cropCache.set(k, v);
  while (cropCache.size > CROP_CACHE_MAX)
    cropCache.delete(cropCache.keys().next().value!);
}

function cropFetchFull(
  it: { id: number; sig: string },
  fmt: number,
  q: number,
): Promise<BulkReply> {
  const b = new Uint8Array(14),
    v = new DataView(b.buffer);
  v.setUint32(0, it.id, true);
  v.setBigUint64(4, BigInt(it.sig || "0"), true);
  v.setUint8(12, fmt);
  v.setUint8(13, q);
  return bulkRequest(BK_GET_FULL, b);
}

function cropFinishLoad(
  bmp0: ImageBitmap,
  nw: number,
  nh: number,
  seq: number,
  ck: string | null,
) {
  const c = S.crop;
  if (!c || S.view !== "crop" || seq !== c.fetchSeq) return;
  let bmp: CropBitmap = bmp0;
  for (let q = 0; q < c.quarters; q++) bmp = rotateBitmap90(bmp, true);
  c.bmp = bmp;
  c.state = "ready";
  const it = S.items[c.idx];
  // Natural decoded dims (pre-user-rotation) — head first (it reports
  // the decoded image), then manifest sniff, then the bitmap itself.
  c.natW = nw > 0 ? nw : it && it.w > 0 ? it.w : bmp0.width;
  c.natH = nh > 0 ? nh : it && it.h > 0 ? it.h : bmp0.height;
  cropCachePut(ck, { bmp0, nw: c.natW, nh: c.natH });
  const o = cropOrdinal(c.idx);
  statusEl.textContent = `Loaded ${cropPathOf(c.idx)} (${o.n}/${o.tot})`;
  scheduleDraw();
}

function cropFailLoad(seq: number, it: { id: number }, e: unknown) {
  const c = S.crop;
  if (!c || S.view !== "crop" || seq !== c.fetchSeq) return;
  c.state = "failed";
  c.failMsg = String((e as Error)?.message || e);
  const o = cropOrdinal(c.idx);
  statusEl.textContent = `Failed to load ${cropPathOf(c.idx)} (${o.n}/${o.tot})`;
  scheduleDraw();
  // Auto-skip unloadable images (desktop advance_inner(skip_resave=true)).
  if (cropSkipUnloadable()) cropAdvanceInner(true);
}

interface CropLoadOpts {
  quarters?: number;
  cacheKey?: string | null;
}

function cropLoad(idx: number, opts: CropLoadOpts = {}) {
  const c = S.crop;
  if (!c || S.view !== "crop") return;
  const it = S.items[idx];
  const seq = ++c.fetchSeq;
  c.idx = idx;
  c.drag = null;
  c.previewOn = false;
  c.previewBmp = null;
  c.escLeft = 0;
  c.sels = [];
  c.arrows = new Set();
  c.quarters = ((opts.quarters ?? 0) | 0) & 3;
  c.key = it ? itemKey(idx) : null;
  c.dirName = it ? cropDirName(idx) : null;
  c.natW = it ? it.w : 0;
  c.natH = it ? it.h : 0;
  c.bmp = null;
  c.state = it && !it.removed ? "loading" : "empty";
  if (it) {
    const o = cropOrdinal(idx);
    statusEl.textContent = `Loading ${cropPathOf(idx)} (${o.n}/${o.tot})`;
  }
  scheduleDraw();
  if (!it || it.removed) return;
  const ck = opts.cacheKey || c.key,
    hit = cropCacheGet(ck ?? null);
  if (hit) {
    cropFinishLoad(hit.bmp0, hit.nw, hit.nh, seq, ck ?? null);
    return;
  }
  cropFetchFull(it, 1, 90)
    .then(async (r) => {
      if (seq !== c.fetchSeq || S.view !== "crop") return;
      let body = r.body,
        head = r.head,
        nw = (head && head.w) || 0,
        nh = (head && head.h) || 0;
      if (!body.length || (head && head.w === 0)) {
        // Server-side produce failed — retry with the untouched original;
        // the browser decodes it (EXIF orientation applied natively).
        try {
          const r2 = await cropFetchFull(it, 0, 0);
          if (seq !== c.fetchSeq || S.view !== "crop") return;
          body = r2.body;
          head = r2.head;
          nw = (head && head.w) || nw;
          nh = (head && head.h) || nh;
          // FMT_ORIGINAL reports header-sniffed dims — 0 just means the
          // sniffer doesn't know the format; the bytes may still decode.
          if (!body.length)
            throw new Error((head && head.reason) || "unavailable");
          const bmp = await createImageBitmap(
            new Blob([body], { type: "application/octet-stream" }),
          );
          if (seq !== c.fetchSeq || S.view !== "crop") return;
          cropFinishLoad(
            bmp,
            nw || bmp.width,
            nh || bmp.height,
            seq,
            ck ?? null,
          );
        } catch (e2) {
          cropFailLoad(seq, it, e2);
        }
        return;
      }
      try {
        const bmp = await createImageBitmap(
          new Blob([body], { type: "image/jpeg" }),
        );
        if (seq !== c.fetchSeq || S.view !== "crop") return;
        cropFinishLoad(bmp, nw || bmp.width, nh || bmp.height, seq, ck ?? null);
      } catch (e) {
        cropFailLoad(seq, it, e);
      }
    })
    .catch((e) => {
      if (seq === c.fetchSeq) cropFailLoad(seq, it, e);
    });
}

function rotateBitmap90(src: CropBitmap, cw: boolean): HTMLCanvasElement {
  const w = src.width,
    h = src.height;
  const cv = document.createElement("canvas");
  cv.width = h;
  cv.height = w;
  const g = cv.getContext("2d")!;
  g.imageSmoothingEnabled = false;
  g.translate(cw ? h : 0, cw ? 0 : w);
  g.rotate(cw ? Math.PI / 2 : -Math.PI / 2);
  g.drawImage(src, 0, 0);
  return cv;
}

// ---- selections (src/selection.rs port; rects in displayed-bmp px) ----
const clamp = (v: number, a: number, b: number) => Math.min(Math.max(v, a), b);

interface SelF {
  x0: number;
  y0: number;
  x1: number;
  y1: number;
}

function selFromPoints(
  ax: number,
  ay: number,
  bx: number,
  by: number,
  bw: number,
  bh: number,
): SelF {
  let x0 = clamp(Math.min(ax, bx), 0, bw),
    x1 = clamp(Math.max(ax, bx), 0, bw);
  let y0 = clamp(Math.min(ay, by), 0, bh),
    y1 = clamp(Math.max(ay, by), 0, bh);
  if (x1 <= x0) {
    x1 = Math.min(x0 + 1, bw);
    x0 = Math.max(x1 - 1, 0);
  }
  if (y1 <= y0) {
    y1 = Math.min(y0 + 1, bh);
    y0 = Math.max(y1 - 1, 0);
  }
  return { x0, y0, x1, y1 };
}

function selClampInto(s: SelF, bw: number, bh: number) {
  s.x0 = clamp(s.x0, 0, bw);
  s.x1 = clamp(s.x1, 0, bw);
  s.y0 = clamp(s.y0, 0, bh);
  s.y1 = clamp(s.y1, 0, bh);
  if (s.x1 <= s.x0) {
    s.x1 = Math.min(s.x0 + 1, bw);
    s.x0 = Math.max(s.x1 - 1, 0);
  }
  if (s.y1 <= s.y0) {
    s.y1 = Math.min(s.y0 + 1, bh);
    s.y0 = Math.max(s.y1 - 1, 0);
  }
}

// SelectionHandle::ALL order: edges then corners (top,bottom,left,right,tl,tr,bl,br)
const H_TOP = 0,
  H_BOT = 1,
  H_LEFT = 2,
  H_RIGHT = 3,
  H_TL = 4,
  H_TR = 5,
  H_BL = 6,
  H_BR = 7;

function selAdjusted(
  r: Sel,
  h: number,
  dx: number,
  dy: number,
  bw: number,
  bh: number,
): SelF {
  const s: SelF = { x0: r.x0, y0: r.y0, x1: r.x1, y1: r.y1 };
  switch (h) {
    case H_TOP:
      s.y0 = clamp(s.y0 + dy, 0, s.y1 - 1);
      break;
    case H_BOT:
      s.y1 = clamp(s.y1 + dy, s.y0 + 1, bh);
      break;
    case H_LEFT:
      s.x0 = clamp(s.x0 + dx, 0, s.x1 - 1);
      break;
    case H_RIGHT:
      s.x1 = clamp(s.x1 + dx, s.x0 + 1, bw);
      break;
    case H_TL:
      s.x0 = clamp(s.x0 + dx, 0, s.x1 - 1);
      s.y0 = clamp(s.y0 + dy, 0, s.y1 - 1);
      break;
    case H_TR:
      s.x1 = clamp(s.x1 + dx, s.x0 + 1, bw);
      s.y0 = clamp(s.y0 + dy, 0, s.y1 - 1);
      break;
    case H_BL:
      s.x0 = clamp(s.x0 + dx, 0, s.x1 - 1);
      s.y1 = clamp(s.y1 + dy, s.y0 + 1, bh);
      break;
    case H_BR:
      s.x1 = clamp(s.x1 + dx, s.x0 + 1, bw);
      s.y1 = clamp(s.y1 + dy, s.y0 + 1, bh);
      break;
  }
  selClampInto(s, bw, bh);
  return s;
}

// to_u32_bounds on the displayed bitmap (preview path).
function selU32Bmp(r: Sel): number[] | null {
  const w = r.x1 - r.x0,
    h = r.y1 - r.y0;
  if (w < 1 || h < 1) return null;
  return [
    Math.max(0, Math.round(r.x0)),
    Math.max(0, Math.round(r.y0)),
    Math.round(w),
    Math.round(h),
  ];
}

// sels (displayed bmp px, user-rotated) → wire [x,y,w,h] in decoded
// natural coords, pre-rotation. Inverse of the server's forward transform
// (actions.rs rotates each rect into post-rotation space itself).
// Mirrors to_u32_bounds: reject <1 displayed px, round in displayed
// space, THEN unrotate and scale to decoded dims.
function selToWire(r: Sel, c: CropState): number[] | null {
  const b = selU32Bmp(r);
  if (!b) return null;
  const [bx, by, bw, bh] = b;
  const dw = c.bmp!.width,
    dh = c.bmp!.height,
    q = c.quarters;
  const unrot = (x: number, y: number): [number, number] => {
    switch (q) {
      case 1:
        return [y, dw - x];
      case 2:
        return [dw - x, dh - y];
      case 3:
        return [dh - y, x];
      default:
        return [x, y];
    }
  };
  const p0 = unrot(bx, by),
    p1 = unrot(bx + bw, by + bh);
  const uw = q % 2 ? dh : dw,
    uh = q % 2 ? dw : dh;
  const x0 = clamp(Math.min(p0[0], p1[0]), 0, uw),
    x1 = clamp(Math.max(p0[0], p1[0]), 0, uw);
  const y0 = clamp(Math.min(p0[1], p1[1]), 0, uh),
    y1 = clamp(Math.max(p0[1], p1[1]), 0, uh);
  const sx = c.natW / uw,
    sy = c.natH / uh;
  let X = x0 * sx,
    Y = y0 * sy,
    W = (x1 - x0) * sx,
    H = (y1 - y0) * sy;
  if (W < 1 || H < 1) return null;
  X = Math.max(0, X);
  Y = Math.max(0, Y);
  return [Math.round(X), Math.round(Y), Math.round(W), Math.round(H)];
}

// ---- geometry (src/ui.rs ImageMetrics port, device px) ----
interface Metrics {
  s: number;
  ox: number;
  oy: number;
  dw: number;
  dh: number;
}

function cropMetrics(bw: number, bh: number): Metrics {
  const W = canvas.width,
    H = canvas.height;
  const s = Math.max(
    Math.min(W / Math.max(bw, 1), H / Math.max(bh, 1)),
    0.01,
  );
  const dw = bw * s,
    dh = bh * s;
  return { s, ox: (W - dw) / 2, oy: (H - dh) / 2, dw, dh };
}

const selScreenRect = (r: Sel, m: Metrics) => ({
  x0: m.ox + r.x0 * m.s,
  y0: m.oy + r.y0 * m.s,
  x1: m.ox + r.x1 * m.s,
  y1: m.oy + r.y1 * m.s,
});

interface Rect {
  x: number;
  y: number;
  w: number;
  h: number;
}

// SelectionHandle::handle_rect in screen space.
function handleRectOf(sr: SelF, h: number): Rect {
  const T = 10 * devicePixelRatio,
    L20 = 20 * devicePixelRatio,
    L100 = 100 * devicePixelRatio;
  const w = sr.x1 - sr.x0,
    hh = sr.y1 - sr.y0,
    cx = (sr.x0 + sr.x1) / 2,
    cy = (sr.y0 + sr.y1) / 2;
  const ew = clamp(w, L20, L100),
    eh = clamp(hh, L20, L100);
  switch (h) {
    case H_TOP:
      return { x: cx - ew / 2, y: sr.y0 - T / 2, w: ew, h: T };
    case H_BOT:
      return { x: cx - ew / 2, y: sr.y1 - T / 2, w: ew, h: T };
    case H_LEFT:
      return { x: sr.x0 - T / 2, y: cy - eh / 2, w: T, h: eh };
    case H_RIGHT:
      return { x: sr.x1 - T / 2, y: cy - eh / 2, w: T, h: eh };
    case H_TL:
      return { x: sr.x0 - T / 2, y: sr.y0 - T / 2, w: T, h: T };
    case H_TR:
      return { x: sr.x1 - T / 2, y: sr.y0 - T / 2, w: T, h: T };
    case H_BL:
      return { x: sr.x0 - T / 2, y: sr.y1 - T / 2, w: T, h: T };
    case H_BR:
      return { x: sr.x1 - T / 2, y: sr.y1 - T / 2, w: T, h: T };
    default:
      return { x: 0, y: 0, w: 0, h: 0 };
  }
}

// selection_color: HSV hue = index*0.618034, s=.8 v=1
function selColor(i: number): string {
  const h = (i * 0.618034) % 1,
    f = h * 6,
    ff = f - Math.floor(f);
  const p = 1 - 0.8,
    q = 1 - ff * 0.8,
    t = 1 - (1 - ff) * 0.8;
  let r: number, g: number, b: number;
  switch (Math.floor(f) % 6) {
    case 0:
      r = 1;
      g = t;
      b = p;
      break;
    case 1:
      r = q;
      g = 1;
      b = p;
      break;
    case 2:
      r = p;
      g = 1;
      b = t;
      break;
    case 3:
      r = p;
      g = q;
      b = 1;
      break;
    case 4:
      r = t;
      g = p;
      b = 1;
      break;
    default:
      r = 1;
      g = p;
      b = q;
  }
  return `rgb(${Math.floor(r * 255)},${Math.floor(g * 255)},${Math.floor(b * 255)})`;
}
// egui::ecolor::Hsva→rgb uses the standard HSV model — the math above.

// ---- text (draw_text_with_bg port) ----
function cropRR(x: number, y: number, w: number, h: number, r: number) {
  ctx.beginPath();
  ctx.moveTo(x + r, y);
  ctx.arcTo(x + w, y, x + w, y + h, r);
  ctx.arcTo(x + w, y + h, x, y + h, r);
  ctx.arcTo(x, y + h, x, y, r);
  ctx.arcTo(x, y, x + w, y, r);
  ctx.closePath();
}

type HAlign = "left" | "center" | "right";
type VAlign = "top" | "middle" | "bottom";

function cropText(
  x: number,
  y: number,
  ha: HAlign,
  va: VAlign,
  text: string,
  px: number,
  fam: string,
  color: string,
) {
  const f = `${px * devicePixelRatio}px ${fam}`;
  ctx.font = f;
  const m = ctx.measureText(text);
  const tw = m.width,
    asc = m.actualBoundingBoxAscent || px * devicePixelRatio,
    desc = m.actualBoundingBoxDescent || px * devicePixelRatio * 0.25,
    th = asc + desc;
  let rx = x,
    ry = y;
  if (ha === "center") rx = x - tw / 2;
  else if (ha === "right") rx = x - tw;
  if (va === "middle") ry = y - th / 2;
  else if (va === "bottom") ry = y - th;
  const e = 4 * devicePixelRatio;
  ctx.fillStyle = "rgba(0,0,0,0.7)";
  cropRR(rx - e, ry - e, tw + 2 * e, th + 2 * e, 4 * devicePixelRatio);
  ctx.fill();
  ctx.fillStyle = color;
  ctx.textBaseline = "top";
  ctx.fillText(text, rx, ry);
}

// ---- summary strings (fs_utils port) ----
function fmtSize(b: number): string {
  if (b === 0) return "0 B";
  const KB = 1024,
    MB = KB * 1024,
    GB = MB * 1024;
  if (b < KB) return `${b} B`;
  if (b < MB) return `${(b / KB).toFixed(1)} KB`;
  if (b < GB) return `${(b / MB).toFixed(1)} MB`;
  return `${(b / GB).toFixed(2)} GB`;
}
const fmtSigned = (b: number) => (b < 0 ? "-" + fmtSize(-b) : fmtSize(b));

function cropConvSummary(): string {
  const s = S.crop!.stats.conv,
    files = s.files;
  // App::conversion_summary: no conversions yet → the short form.
  if (files === 0) return "Total conversion savings: 0 B";
  const avg = ((s.orig - s.neu) / files) | 0;
  const per = ` in ${files} file(s) (re)saved; per file min/avg/max: ${fmtSigned(s.min ?? 0)} / ${fmtSigned(avg)} / ${fmtSigned(s.max ?? 0)}`;
  if (s.orig >= s.neu)
    return `Total conversion savings: ${fmtSize(s.orig - s.neu)} (${fmtSize(s.orig)} -> ${fmtSize(s.neu)})${per}`;
  return `Total conversion size increase: ${fmtSize(s.neu - s.orig)} (${fmtSize(s.orig)} -> ${fmtSize(s.neu)})${per}`;
}

function cropDelSummary(): string {
  return `Total deleted: ${S.crop!.stats.delFiles} file(s) (${fmtSize(S.crop!.stats.delBytes)})`;
}

function cropPendingCount(): number {
  let n = 0;
  for (const a of S.pendingActions.values())
    if (a.kind === "crop" || a.kind === "delete") n++;
  return n;
}

// ---- preview (generate_preview + combine_crops port) ----
function cropRegion(
  src: CanvasImageSource,
  r: number[],
): HTMLCanvasElement {
  const cv = document.createElement("canvas");
  cv.width = Math.max(1, Math.round(r[2]));
  cv.height = Math.max(1, Math.round(r[3]));
  const g = cv.getContext("2d")!;
  g.drawImage(src, r[0], r[1], r[2], r[3], 0, 0, r[2], r[3]);
  return cv;
}

function combineCropsJS(crops: number[][]): HTMLCanvasElement {
  const cs = [...crops].sort((a, b) => b[3] - a[3]);
  const total = cs.reduce((s, c) => s + c[2] * c[3], 0);
  const maxW = Math.ceil(Math.sqrt(total)) * 2;
  const placed: { x: number; y: number; c: number[] }[] = [];
  let cx = 0,
    cy = 0,
    rowH = 0,
    W = 0,
    H = 0;
  for (const c of cs) {
    if (cx + c[2] > maxW && cx > 0) {
      cx = 0;
      cy += rowH;
      rowH = 0;
    }
    placed.push({ x: cx, y: cy, c });
    rowH = Math.max(rowH, c[3]);
    cx += c[2];
    W = Math.max(W, cx);
    H = Math.max(H, cy + rowH);
  }
  const cv = document.createElement("canvas");
  cv.width = W;
  cv.height = H;
  const g = cv.getContext("2d")!;
  for (const p of placed)
    g.drawImage(
      S.crop!._srcImg!,
      p.c[0],
      p.c[1],
      p.c[2],
      p.c[3],
      p.x,
      p.y,
      p.c[2],
      p.c[3],
    );
  return cv;
}

function cropMakePreview(): HTMLCanvasElement | null {
  const c = S.crop;
  if (!c || !c.bmp) return null;
  const bounds = c.sels.map(selU32Bmp).filter((b): b is number[] => !!b);
  if (!bounds.length) return null;
  c._srcImg = c.bmp;
  if (bounds.length === 1) return cropRegion(c.bmp, bounds[0]);
  return combineCropsJS(bounds);
}

// ---- actions ----
function cropSavePending(i: number): boolean {
  const k = itemKey(i);
  for (const a of S.pendingActions.values())
    if (a.kind === "crop" && a.key === k) return true;
  return false;
}

// Dispatch Action::Crop (sel=[] + rotate doubles as the resave path —
// the saver rotates the full decode then writes the whole frame).
function cropDispatch(
  i: number,
  fields: Record<string, unknown>,
  outName: string,
): number | null {
  const it = S.items[i];
  if (!it || it.removed || !S.dataWs || S.dataWs.readyState !== 1)
    return null;
  const tag = nextTag(),
    key = itemKey(i);
  const action: Record<string, unknown> = {
    kind: "crop",
    id: it.id,
    sig: it.sig,
    ...fields,
  };
  S.pendingActions.set(tag, {
    kind: "crop",
    at: Date.now(),
    queued: false,
    ids: [it.id],
    key,
    payload: action,
    outName,
    origBytes: it.bytes || 0,
    itemId: it.id,
  });
  S.dataWs.send(
    frame(
      CL_ACTION,
      0,
      str(JSON.stringify({ ...action, tag, path: cropPathOf(i) })),
    ),
  );
  return tag;
}

function cropAdvance() {
  cropAdvanceInner(false);
}

function cropAdvanceInner(skipResave: boolean) {
  const c = S.crop;
  if (!c || S.view !== "crop") return;
  const i = cropResolveIdx();
  const it = i >= 0 ? S.items[i] : null;
  let outDN: string | null = null;
  // --resave: convert on the way out when the file isn't in the target
  // format already (desktop advance_inner; skip_resave on S/auto-skip).
  if (cropResaveOn() && !skipResave && it && !it.removed) {
    const ext = cropExtOf(it.name);
    if (ext !== null && ext !== cropFmtExt() && !cropSavePending(i)) {
      const out = withExtName(it.name, cropFmtExt());
      const dir = S.manifest ? S.manifest.dirs[it.dir_index] || "" : "";
      outDN = `${dir}|${out}`;
      cropDispatch(
        i,
        {
          sel: [],
          rotate: ROT_OPS[c.quarters],
          format: cropFmtName(),
          quality: cropQuality(),
        },
        out,
      );
      statusEl.textContent = `Converting ${dir ? dir + "/" + out : out} to ${cropFmtExt().toUpperCase()}...`;
    }
  }
  // History caches the image being left — path = the (possibly just
  // dispatched) output name, pixels+rotation restored on the way back.
  // `rewritten` marks entries whose file the saver rewrote: rotation and
  // crops are baked into the new file, so going Back must fetch it fresh
  // (quarters=0, no stale pixel cache) rather than restore pre-save state.
  if (it && !it.removed && c.bmp) {
    const histEntry: HistEntry = {
      dirName:
        c.justSavedDN || outDN || (c.dirName || cropDirName(i)),
      quarters: c.quarters,
      key: c.key,
      rewritten: !!(c.justSavedDN || outDN),
    };
    c.hist.push(histEntry);
    c.justSavedDN = null;
    if (c.hist.length > 200) c.hist.shift();
  }
  const pos = i >= 0 ? i : c.idx;
  const nxt = c.all
    ? pos < 0
      ? cropFirstLive()
      : cropNextLive(pos)
    : -1;
  if (nxt < 0) {
    cropEndAdvance();
    return;
  }
  cropLoad(nxt, {});
}

function cropEndAdvance() {
  const c = S.crop;
  if (!c) return;
  if (!c.all) {
    exitCrop();
    return;
  }
  if (liveItems() === 0) {
    statusEl.textContent = S.scanEnded
      ? "No images remaining"
      : "Waiting for directory scan…";
    scheduleDraw();
    return;
  }
  if (!S.scanEnded) {
    statusEl.textContent = "Waiting for directory scan…";
    scheduleDraw();
    return;
  }
  c.done = true;
  statusEl.textContent = "All images processed";
  scheduleDraw();
}

function cropBack() {
  const c = S.crop;
  if (!c || S.view !== "crop") return;
  c.escLeft = 0;
  const cur = cropResolveIdx(),
    pos = cur >= 0 ? cur : c.idx;
  let prev = pos >= 0 ? cropPrevStrict(pos) : -1;
  if (prev < 0) prev = cropLastLive(); // wrap, like files[len-1] at index 0
  if (c.hist.length && c.all) {
    const e = c.hist.pop()!;
    if (prev >= 0 && cropDirName(prev) === e.dirName) {
      // Rewritten files reload fresh: the saver baked rotation+crop in.
      cropLoad(
        prev,
        e.rewritten ? { quarters: 0 } : { quarters: e.quarters, cacheKey: e.key },
      );
      return;
    }
    // Path mismatch (list changed) — entry discarded, fresh load below.
  }
  if (prev >= 0) {
    cropLoad(prev, {});
    return;
  }
}

function cropSave() {
  const c = S.crop;
  if (!c || S.view !== "crop") return;
  c.escLeft = 0;
  const i = cropResolveIdx();
  const it = i >= 0 ? S.items[i] : null;
  if (c.state !== "ready" || !c.bmp) {
    statusEl.textContent = "Image not loaded";
    return;
  }
  if (!it || it.removed) {
    statusEl.textContent = "No image selected";
    return;
  }
  const sels = c.sels
    .map((r) => selToWire(r, c))
    .filter((b): b is number[] => !!b);
  if (c.sels.length && !sels.length) {
    statusEl.textContent = "Selections too small";
    return;
  }
  const ext = cropFmtExt(),
    out = withExtName(it.name, ext);
  const dir = S.manifest ? S.manifest.dirs[it.dir_index] || "" : "";
  cropDispatch(
    i,
    {
      sel: sels,
      rotate: ROT_OPS[c.quarters],
      format: cropFmtName(),
      quality: cropQuality(),
    },
    out,
  );
  c.sels = [];
  c.drag = null;
  c.previewOn = false;
  c.previewBmp = null;
  // crop_selections rewrites files[current] to the output BEFORE
  // advancing — the history entry therefore names the output file.
  c.justSavedDN = `${dir}|${out}`;
  cropAdvanceInner(false); // resave-check sees the pending save and skips
  statusEl.textContent = `Saving ${dir ? dir + "/" + out : out} in background...`;
}

function cropDelete() {
  const c = S.crop;
  if (!c || S.view !== "crop") return;
  const i = cropResolveIdx();
  const it = i >= 0 ? S.items[i] : null;
  if (!it || it.removed) {
    statusEl.textContent = "No image selected";
    return;
  }
  c.escLeft = 0;
  const tag = nextTag(),
    key = itemKey(i);
  S.pendingActions.set(tag, {
    kind: "delete",
    at: Date.now(),
    queued: false,
    ids: [it.id],
    key,
  });
  it.removed = true;
  S.thumbs.delete(it.id);
  const p = cropPathOf(i);
  if (S.dataWs && S.dataWs.readyState === 1)
    S.dataWs.send(
      frame(
        CL_ACTION,
        0,
        str(
          JSON.stringify({
            tag,
            kind: "delete",
            id: it.id,
            sig: it.sig,
            path: p,
          }),
        ),
      ),
    );
  statusEl.textContent = S.manifest && S.manifest.force_delete
    ? `Deleting ${p} in background...`
    : `Moving ${p} to .imagecropper-trash in background...`;
  c.sels = [];
  c.drag = null;
  c.previewOn = false;
  c.previewBmp = null;
  cropSync();
}

function cropRotate(cw: boolean) {
  const c = S.crop;
  if (!c || S.view !== "crop" || c.state !== "ready" || !c.bmp) return;
  c.quarters = (c.quarters + (cw ? 1 : 3)) % 4;
  c.sels = [];
  c.drag = null;
  c.previewOn = false;
  c.previewBmp = null;
  c.bmp = rotateBitmap90(c.bmp, cw);
  scheduleDraw();
}

function cropSelectAll() {
  const c = S.crop;
  if (!c || S.view !== "crop" || c.state !== "ready" || !c.bmp) return;
  c.sels.push({ x0: 0, y0: 0, x1: c.bmp.width, y1: c.bmp.height });
  statusEl.textContent = "Selected entire image";
  scheduleDraw();
}

function cropFull(axis: "h" | "w") {
  const c = S.crop;
  if (
    !c ||
    S.view !== "crop" ||
    c.state !== "ready" ||
    !c.bmp ||
    !c.sels.length
  )
    return;
  const s = c.sels[c.sels.length - 1];
  if (axis === "h") {
    s.y0 = 0;
    s.y1 = c.bmp.height;
    statusEl.textContent = "Selection expanded to full height";
  } else {
    s.x0 = 0;
    s.x1 = c.bmp.width;
    statusEl.textContent = "Selection expanded to full width";
  }
  scheduleDraw();
}

// ---- session lifecycle ----
export function enterCrop(scope?: { idx?: number }) {
  if (!S.manifest || S.view === "crop") return;
  S.fsMode = false;
  const single = !!(scope && scope.idx != null && scope.idx >= 0);
  S.view = "crop";
  const crop: CropState = {
    all: !single,
    singleIdx: single ? scope!.idx! : -1,
    idx: -1,
    key: null,
    dirName: null,
    bmp: null,
    natW: 0,
    natH: 0,
    quarters: 0,
    sels: [],
    state: "empty",
    failMsg: "",
    hist: [],
    escLeft: 0,
    done: false,
    justSavedDN: null,
    previewOn: false,
    previewBmp: null,
    drag: null,
    arrows: new Set(),
    fetchSeq: 0,
    stats: {
      conv: { files: 0, orig: 0, neu: 0, min: null, max: null },
      delFiles: 0,
      delBytes: 0,
    },
    hitBtns: [],
  };
  S.crop = crop;
  topEl.style.display = "none";
  hudEl.style.display = "none";
  fsBar.style.display = "none";
  const start = single ? crop.singleIdx : cropFirstLive();
  if (start >= 0) cropLoad(start, {});
  startCropLoop();
  scheduleDraw();
}

export function exitCrop() {
  if (S.view !== "crop") return;
  S.view = "album";
  S.crop = null;
  statusEl.textContent = "";
  topEl.style.display = "";
  hudEl.style.display = "";
  fsBar.style.display = S.fsMode ? "flex" : "none";
  S.layoutDirty = true;
  scheduleDraw();
}

// ---- pointer ----
export function cropPointerDown(px: number, py: number, keepExisting: boolean) {
  const c = S.crop;
  if (!c || c.previewOn || c.state !== "ready" || !c.bmp) return;
  const m = cropMetrics(c.bmp.width, c.bmp.height);
  // Handles win over a new selection (desktop pointer_over_handle).
  // egui interact gives the last-painted widget priority — selections
  // and handles are both registered in order, so hit-test in reverse.
  for (let i = c.sels.length - 1; i >= 0; i--) {
    const sr = selScreenRect(c.sels[i], m);
    for (let h = 7; h >= 0; h--) {
      const hr = handleRectOf(sr, h);
      if (px >= hr.x && px < hr.x + hr.w && py >= hr.y && py < hr.y + hr.h) {
        c.drag = {
          type: "handle",
          h,
          si: i,
          orig: {
            x0: c.sels[i].x0,
            y0: c.sels[i].y0,
            x1: c.sels[i].x1,
            y1: c.sels[i].y1,
          },
          sx: clamp((px - m.ox) / m.s, 0, c.bmp.width),
          sy: clamp((py - m.oy) / m.s, 0, c.bmp.height),
        };
        return;
      }
    }
  }
  // New selection: the rect is created on first move — egui's
  // drag_started only fires once the pointer actually travels, so a
  // plain click must not leave a degenerate 1px selection behind.
  const ix = clamp((px - m.ox) / m.s, 0, c.bmp.width),
    iy = clamp((py - m.oy) / m.s, 0, c.bmp.height);
  c.drag = { type: "new", ax: ix, ay: iy, keep: keepExisting, started: false };
  scheduleDraw();
}

export function cropPointerMove(px: number, py: number) {
  const c = S.crop;
  if (!c || !c.drag || c.state !== "ready" || !c.bmp) return;
  const m = cropMetrics(c.bmp.width, c.bmp.height);
  const ix = clamp((px - m.ox) / m.s, 0, c.bmp.width),
    iy = clamp((py - m.oy) / m.s, 0, c.bmp.height);
  if (c.drag.type === "new") {
    const r = selFromPoints(
      c.drag.ax,
      c.drag.ay,
      ix,
      iy,
      c.bmp.width,
      c.bmp.height,
    );
    if (!c.drag.started) {
      c.drag.started = true;
      if (!c.drag.keep) c.sels = [];
      c.sels.push(r);
    } else {
      const s = c.sels[c.sels.length - 1];
      if (s) {
        s.x0 = r.x0;
        s.y0 = r.y0;
        s.x1 = r.x1;
        s.y1 = r.y1;
      }
    }
  } else {
    c.sels[c.drag.si] = selAdjusted(
      c.drag.orig,
      c.drag.h,
      ix - c.drag.sx,
      iy - c.drag.sy,
      c.bmp.width,
      c.bmp.height,
    );
  }
  scheduleDraw();
}

// ---- keyboard ----
export function cropKey(e: KeyboardEvent) {
  const c = S.crop;
  if (!c) return;
  const k = e.key,
    lk = k.toLowerCase();
  // Arrows are key_down in the desktop UI (held = continuous nudge);
  // everything else is key_pressed — auto-repeat must not re-fire.
  if (k.startsWith("Arrow")) {
    c.arrows.add(k);
    e.preventDefault();
    scheduleDraw();
    return;
  }
  if (e.repeat) return;
  if (k === "Escape") {
    e.preventDefault();
    if (c.sels.length) {
      c.sels = [];
      c.drag = null;
      c.previewOn = false;
      c.previewBmp = null;
      c.escLeft = 0;
      statusEl.textContent = "Selection cleared";
    } else {
      const pend = cropPendingCount();
      if (pend === 0) {
        exitCrop();
        return;
      }
      c.escLeft++;
      const rem = 3 - c.escLeft;
      if (rem <= 0) {
        exitCrop();
        return;
      }
      statusEl.textContent = `Saving in progress! Press ESC ${rem} more times to force exit.`;
    }
    scheduleDraw();
    return;
  }
  // Shift is allowed (R+shift = CCW); ctrl/meta/alt suppress the binding.
  const plain = !e.ctrlKey && !e.metaKey && !e.altKey;
  if (k === "Enter") {
    e.preventDefault();
    c.escLeft = 0;
    cropSave();
  } else if (k === " ") {
    e.preventDefault();
    c.escLeft = 0;
    cropAdvance();
  } else if (lk === "s" && plain) {
    e.preventDefault();
    c.escLeft = 0;
    const i = cropResolveIdx(),
      p = i >= 0 ? cropPathOf(i) : "";
    if (p) statusEl.textContent = `Skipped ${p}`;
    cropAdvanceInner(true);
  } else if (lk === "a" && plain) {
    e.preventDefault();
    c.escLeft = 0;
    cropSelectAll();
  } else if (lk === "h" && plain) {
    e.preventDefault();
    c.escLeft = 0;
    cropFull("h");
  } else if (lk === "w" && plain) {
    e.preventDefault();
    c.escLeft = 0;
    cropFull("w");
  } else if (k === "Backspace") {
    e.preventDefault();
    c.escLeft = 0;
    cropBack();
  } else if (k === "Delete") {
    e.preventDefault();
    c.escLeft = 0;
    cropDelete();
  } else if (lk === "r" && plain) {
    e.preventDefault();
    cropRotate(!e.shiftKey);
  } else if (lk === "p" && plain) {
    e.preventDefault();
    if (c.sels.length && !c.previewOn) {
      c.previewOn = true;
      c.previewBmp = cropMakePreview();
    }
  }
  scheduleDraw();
}

// ---- drawing ----
export function drawCrop() {
  const W = canvas.width,
    H = canvas.height,
    c = S.crop;
  ctx.fillStyle = "#000";
  ctx.fillRect(0, 0, W, H);
  if (!c) return;
  c.hitBtns = [];
  const live = liveItems();
  // Empty / completed screens replace the whole view (desktop early return).
  if (c.all && live === 0) {
    if (S.scanEnded) {
      cropText(W / 2, H / 2 - 60, "center", "middle", "No images found", 24, "sans-serif", "#fff");
      cropDrawButton(W / 2, H / 2 + 10, "Quit", () => exitCrop());
    } else {
      cropText(W / 2, H / 2, "center", "middle", "Scanning for images…", 24, "sans-serif", "#fff");
    }
    return;
  }
  if (c.all && c.done) {
    const pend = cropPendingCount();
    cropText(W / 2, H / 2 - 80, "center", "middle", "All images processed!", 24, "sans-serif", "#fff");
    let y = H / 2 - 30;
    if (pend > 0) {
      cropText(W / 2, y, "center", "top", `Processing ${pend} images...`, 14, "sans-serif", "#fff");
      y += 26;
    }
    cropText(W / 2, y, "center", "top", cropConvSummary(), 14, "sans-serif", "#fff");
    y += 24;
    cropText(W / 2, y, "center", "top", cropDelSummary(), 14, "sans-serif", "#fff");
    y += 48;
    cropDrawButton(W / 2, y, "Start Over", () => {
      c.done = false;
      c.hist = [];
      c.escLeft = 0;
      const f = cropFirstLive();
      if (f >= 0) cropLoad(f, {});
      scheduleDraw();
    });
    cropDrawButton(W / 2, y + 44, "Quit", () => exitCrop());
    return;
  }

  const cur = cropResolveIdx(),
    di = cur >= 0 ? cur : c.idx;
  const dit = di >= 0 ? S.items[di] : null;
  const showBmp =
    c.previewOn && c.previewBmp
      ? c.previewBmp
      : c.state === "ready"
        ? c.bmp
        : null;
  if (showBmp) {
    const m = cropMetrics(showBmp.width, showBmp.height);
    ctx.drawImage(showBmp, m.ox, m.oy, showBmp.width * m.s, showBmp.height * m.s);
    if (c.previewOn && c.previewBmp) {
      // response.rect.left_top + (10,10) — window corner, not image corner.
      cropText(10 * devicePixelRatio, 10 * devicePixelRatio, "left", "top", "PREVIEW MODE", 20, "sans-serif", "#ff0");
    } else if (c.state === "ready" && c.bmp) {
      // selections + handles (displayed space — same metrics as the image)
      c.sels.forEach((r, i) => {
        const sr = selScreenRect(r, m),
          col = selColor(i);
        ctx.fillStyle = `rgba(255,255,255,${24 / 255})`; // alpha 24/255
        ctx.fillRect(sr.x0, sr.y0, sr.x1 - sr.x0, sr.y1 - sr.y0);
        ctx.strokeStyle = col;
        ctx.lineWidth = 2 * devicePixelRatio;
        ctx.strokeRect(sr.x0, sr.y0, sr.x1 - sr.x0, sr.y1 - sr.y0);
        for (let h = 0; h < 8; h++) {
          const hr = handleRectOf(sr, h);
          ctx.fillStyle = col.replace("rgb", "rgba").replace(")", `,${160 / 255})`);
          cropRR(hr.x, hr.y, hr.w, hr.h, 2 * devicePixelRatio);
          ctx.fill();
        }
      });
    }
  } else {
    const failed = c.state === "failed";
    cropText(W / 2, H / 2, "center", "middle", failed ? "Failed to load" : "Loading...", 24, "sans-serif", failed ? "#ffaaaa" : "#fff");
  }

  // "Saving: names" — pending crop/resave saves (saver.pending_saves).
  const saves = [...S.pendingActions.values()].filter((a) => a.kind === "crop");
  if (saves.length) {
    const names = saves.map((a) => a.outName).filter(Boolean);
    const text =
      saves.length <= 3
        ? `Saving: ${names.join(", ") || saves.length + " image(s)"}`
        : `Saving ${saves.length} images...`;
    cropText(W - 12 * devicePixelRatio, H - 40 * devicePixelRatio, "right", "bottom", text, 16, "sans-serif", "#ff0");
  }
  cropText(12 * devicePixelRatio, H - 12 * devicePixelRatio, "left", "bottom", statusEl.textContent || "", 16, "monospace", "#fff");
  cropText(W - 12 * devicePixelRatio, H - 12 * devicePixelRatio, "right", "bottom", CROP_HELP, 16, "monospace", "#c8c8c8");
  // Top line: name (size) — Image i of n
  if (dit) {
    const o = cropOrdinal(di);
    const size = dit.bytes ? fmtSize(dit.bytes) : "?";
    cropText(12 * devicePixelRatio, 12 * devicePixelRatio, "left", "top", `${dit.name} (${size}) — Image ${o.n} of ${o.tot}`, 20, "sans-serif", "#fff");
  } else {
    cropText(12 * devicePixelRatio, 12 * devicePixelRatio, "left", "top", "No image", 20, "sans-serif", "#fff");
  }
}

// Centered button for the end screens: registers a hit rect in
// c.hitBtns (device px) and draws it.
function cropDrawButton(cx: number, top: number, label: string, fn: () => void) {
  const dpr2 = devicePixelRatio;
  ctx.font = `${14 * dpr2}px sans-serif`;
  const tw = ctx.measureText(label).width + 24 * dpr2,
    th = 30 * dpr2;
  const x = cx - tw / 2,
    y = top;
  if (S.crop) S.crop.hitBtns.push({ x, y, w: tw, h: th, fn });
  ctx.fillStyle = "rgba(60,60,60,0.9)";
  cropRR(x, y, tw, th, 4 * dpr2);
  ctx.fill();
  ctx.strokeStyle = "rgba(255,255,255,0.35)";
  ctx.lineWidth = dpr2;
  cropRR(x, y, tw, th, 4 * dpr2);
  ctx.stroke();
  ctx.fillStyle = "#fff";
  ctx.textBaseline = "middle";
  ctx.fillText(label, x + 12 * dpr2, y + th / 2);
}

export function cropClickDevice(px: number, py: number): boolean {
  const c = S.crop;
  if (!c) return false;
  for (const b of c.hitBtns)
    if (px >= b.x && px < b.x + b.w && py >= b.y && py < b.y + b.h) {
      b.fn();
      return true;
    }
  return false;
}

// Arrow-key selection nudge: 2 image px per frame while held
// (ARROW_MOVE_STEP, canvas.handle_arrow_movement).
let cropArrowRAF = false;
function cropArrowLoop() {
  if (S.view !== "crop") {
    cropArrowRAF = false;
    return;
  }
  const c = S.crop;
  if (c && c.state === "ready" && c.bmp && c.arrows.size && c.sels.length) {
    let dx = 0,
      dy = 0;
    if (c.arrows.has("ArrowLeft")) dx -= 2;
    if (c.arrows.has("ArrowRight")) dx += 2;
    if (c.arrows.has("ArrowUp")) dy -= 2;
    if (c.arrows.has("ArrowDown")) dy += 2;
    if (dx || dy)
      for (const s of c.sels) {
        // translate + clamp_within (Selection::translate)
        s.x0 = clamp(s.x0 + dx, 0, c.bmp.width);
        s.x1 = clamp(s.x1 + dx, 0, c.bmp.width);
        s.y0 = clamp(s.y0 + dy, 0, c.bmp.height);
        s.y1 = clamp(s.y1 + dy, 0, c.bmp.height);
        if (s.x1 <= s.x0) {
          s.x1 = Math.min(s.x0 + 1, c.bmp.width);
          s.x0 = Math.max(s.x1 - 1, 0);
        }
        if (s.y1 <= s.y0) {
          s.y1 = Math.min(s.y0 + 1, c.bmp.height);
          s.y0 = Math.max(s.y1 - 1, 0);
        }
      }
    scheduleDraw();
  }
  requestAnimationFrame(cropArrowLoop);
}

export function startCropLoop() {
  if (!cropArrowRAF) {
    cropArrowRAF = true;
    requestAnimationFrame(cropArrowLoop);
  }
}

// Tags carry a per-client random namespace in the high 12 bits — the
// action-done broadcast reaches every client, so foreign tags must not
// collide with ours. (Multiplication, not << — JS bitwise ops go int32
// and would turn high tags negative.)
export function nextTag(): number {
  return S.pendingTagBase + (S.pendingCtr++ & 0xfffff);
}
