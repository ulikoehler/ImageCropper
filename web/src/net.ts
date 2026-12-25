// Network layer: the two WebSockets (/bulk chunked replies, /data push
// channel), the want-worker pump, decode-worker pool and thumbnail
// bookkeeping. Ports the top half of the original app.js.

import {
  BK_FULL_HEAD,
  BK_GET_MANIFEST,
  CL_BAD_PREVIEW,
  CL_WANT,
  frame,
  token,
  u32s,
  type BulkHead,
  type BulkReply,
  type Frame,
  type Manifest,
  type ManifestPatch,
} from "./protocol";
import { S, statusEl } from "./state";
import { scheduleDraw } from "./render";
import { cropSync } from "./crop";

export function connect(path: string): Promise<WebSocket> {
  return new Promise((res, rej) => {
    const ws = new WebSocket(
      `ws://${location.host}${path}?token=${encodeURIComponent(token)}`,
    );
    ws.binaryType = "arraybuffer";
    // A stalled upgrade (server mid-restart, proxy swallowing the
    // response) must surface as a failure, not hang boot() on a silent
    // "0 images" page.
    const to = setTimeout(() => rej(new Error("connect timeout")), 10000);
    ws.onopen = () => {
      clearTimeout(to);
      res(ws);
    };
    ws.onerror = () => {
      clearTimeout(to);
      rej(new Error("refused"));
    };
    ws.onclose = () => {
      clearTimeout(to);
      rej(new Error("closed during connect"));
    };
  });
}

// /bulk request router: GET_MANIFEST + GET_FULL replies share the socket,
// correlated by req_id.
interface BulkReq {
  parts: Uint8Array<ArrayBuffer>[];
  head: BulkHead | null;
  res: (r: BulkReply) => void;
  rej: (e: Error) => void;
  tries: number;
  to: ReturnType<typeof setTimeout>;
  arm: () => void;
}

const bulkReqs = new Map<number, BulkReq>();
let bulkReqId = 0x100;
const BULK_TIMEOUT = 120000,
  BULK_TRIES = 3;

export function bulkRequest(
  type: number,
  payload: Uint8Array,
): Promise<BulkReply> {
  const reqId = bulkReqId++;
  return new Promise((res, rej) => {
    // A lost/slow response must not hang boot()/refreshManifest forever —
    // but under load a reply can legitimately take a while, so the request
    // is retried before it is allowed to fail.
    const req = {
      parts: [] as Uint8Array<ArrayBuffer>[],
      head: null as BulkHead | null,
      res,
      rej,
      tries: 0,
      to: 0 as unknown as ReturnType<typeof setTimeout>,
      arm() {
        req.to = setTimeout(() => {
          if (++req.tries < BULK_TRIES) {
            // Drop any partial reply — a late first response must not mix
            // chunks with the retried one.
            req.parts = [];
            req.head = null;
            req.arm();
            if (S.bulkWs) S.bulkWs.send(frame(type, reqId, payload));
          } else if (bulkReqs.delete(reqId)) rej(new Error("bulk timeout"));
        }, BULK_TIMEOUT);
      },
    } as BulkReq;
    bulkReqs.set(reqId, req);
    req.arm();
    if (S.bulkWs) S.bulkWs.send(frame(type, reqId, payload));
  });
}

export function onBulk(f: Frame) {
  const req = bulkReqs.get(f.reqId);
  if (!req) return;
  if (f.type === BK_FULL_HEAD) {
    const v = new DataView(f.payload.buffer, f.payload.byteOffset);
    req.head = {
      w: v.getUint32(8, true),
      h: v.getUint32(12, true),
      fmt: v.getUint8(16),
      // Produce-failure replies append the reason after the 25-byte head.
      reason:
        f.payload.length > 25
          ? new TextDecoder().decode(f.payload.subarray(25))
          : "",
    };
    return;
  }
  req.parts.push(f.payload);
  if (f.flags & 1) {
    clearTimeout(req.to);
    bulkReqs.delete(f.reqId);
    const all = new Uint8Array(req.parts.reduce((s, p) => s + p.length, 0));
    let o = 0;
    for (const p of req.parts) {
      all.set(p, o);
      o += p.length;
    }
    req.res({ head: req.head, body: all });
  }
}

export function failBulkRequests(msg: string) {
  for (const r of bulkReqs.values()) r.rej(new Error(msg));
  bulkReqs.clear();
}

// Thumbs are keyed by positional id — a resync renumbers everything.
// Key them by content (dir+name+sig) so unchanged images survive a
// resync instead of being refetched.
export function snapshotThumbs() {
  const m = new Map<string, ImageBitmap>(),
    loose = new Map<string, ImageBitmap>();
  if (S.manifest && S.manifest.dirs)
    for (let i = 0; i < S.items.length; i++) {
      const it = S.items[i],
        b = S.thumbs.get(i);
      if (it && b) {
        m.set(`${S.manifest.dirs[it.dir_index]}|${it.name}|${it.sig}`, b);
        loose.set(`${S.manifest.dirs[it.dir_index]}|${it.name}`, b);
      }
    }
  return { m, loose };
}

export function restoreThumbs(snap: {
  m: Map<string, ImageBitmap>;
  loose: Map<string, ImageBitmap>;
}) {
  for (let i = 0; i < S.items.length; i++) {
    const it = S.items[i];
    if (!it || it.removed) continue;
    const dk = `${S.manifest!.dirs[it.dir_index]}|${it.name}`;
    const b = snap.m.get(`${dk}|${it.sig}`) || snap.loose.get(dk);
    if (b) {
      S.thumbs.set(i, b);
      // Loose (sig-changed) hit: keep the pixels, refresh the bytes.
      if (!snap.m.has(`${dk}|${it.sig}`)) S.pending.set(i, Date.now());
    }
  }
}

// Selection is user intent — it must survive every manifest update,
// including resyncs that renumber all ids. Track it by content key
// (dir+name+sig), the same identity that preserves thumbnails.
export function itemKey(i: number): string | null {
  const it = S.items[i];
  return it && S.manifest && S.manifest.dirs
    ? `${S.manifest.dirs[it.dir_index]}|${it.name}|${it.sig}`
    : null;
}

export function snapshotSelection() {
  const s = new Set<string>();
  for (const i of S.selected) {
    const k = itemKey(i);
    if (k) s.add(k);
  }
  return s;
}

export function restoreSelection(snap: Set<string>) {
  S.selected = new Set();
  if (!snap || !snap.size) return;
  for (let i = 0; i < S.items.length; i++) {
    const it = S.items[i];
    if (!it || it.removed) continue;
    const dk = `${S.manifest!.dirs[it.dir_index]}|${it.name}`;
    if (snap.has(itemKey(i)!) || snap.has(dk)) S.selected.add(i);
  }
}

// Focus/anchor follow their content across renumbering; fall back to the
// nearest live index when the item is gone.
export function restoreIndex(key: string | null, fallback: number): number {
  if (key)
    for (let i = 0; i < S.items.length; i++) {
      const it = S.items[i];
      if (!it || it.removed) continue;
      const dk = `${S.manifest!.dirs[it.dir_index]}|${it.name}`;
      if (itemKey(i) === key || dk === key) return i;
    }
  const f = Math.min(Math.max(fallback, 0), Math.max(S.items.length - 1, 0));
  for (let i = f; i < S.items.length; i++)
    if (S.items[i] && !S.items[i].removed) return i;
  for (let i = f - 1; i >= 0; i--)
    if (S.items[i] && !S.items[i].removed) return i;
  return 0;
}

export async function refreshManifest() {
  const snap = snapshotThumbs();
  const sel = snapshotSelection(),
    focKey = itemKey(S.focus),
    ancKey = itemKey(S.anchor),
    focIdx = S.focus,
    ancIdx = S.anchor;
  const { body } = await bulkRequest(BK_GET_MANIFEST, u32s(1, 0));
  const m = JSON.parse(new TextDecoder().decode(body)) as Manifest;
  S.manifest = m;
  S.mouseSelect = m.mouse_select || "sequence";
  S.items = m.items;
  S.thumbs.clear();
  S.pending.clear();
  S.icStats.thumbClears++;
  S.decRetry.clear();
  S.srvErrs.clear();
  S.screenFail.clear();
  restoreThumbs(snap);
  // Selection/focus survive the update: ids may have been renumbered.
  restoreSelection(sel);
  S.focus = restoreIndex(focKey, focIdx);
  S.anchor = restoreIndex(ancKey, ancIdx);
  S.scanning = false;
  // Completions may have been lost on the way — the re-pulled manifest is
  // now authoritative, so stale pending counters must not linger.
  S.pendingActions.clear();
  S.screenBmp = null;
  S.screenIdx = -1;
  S.manifestResynced = true;
  cropSync();
  S.layoutDirty = true;
  scheduleDraw();
}

// ids are positional (items[id]); tombstoned entries keep their slot.
// Patches arriving while the initial manifest is still in flight are
// queued — applying them against null throws and permanently loses items.
export function applyPatch(p: ManifestPatch) {
  if (!S.manifest) {
    S.pendingPatches.push(p);
    return;
  }
  if (p.resync) {
    S.icStats.resyncs++;
    S.icStats.lastResyncAt = Date.now();
    S.manifestResynced = true;
    const snap = snapshotThumbs();
    const sel = snapshotSelection(),
      focKey = itemKey(S.focus),
      ancKey = itemKey(S.anchor),
      focIdx = S.focus,
      ancIdx = S.anchor;
    S.items = [];
    S.manifest.dirs = [];
    S.thumbs.clear();
    S.pending.clear();
    S.icStats.thumbClears++;
    S.scanning = false;
    S.screenBmp = null;
    S.screenIdx = -1;
    S.decRetry.clear();
    S.srvErrs.clear();
    S.screenFail.clear();
    S.manifest.dirs = (p.dirs_added || []).slice();
    (p.upsert || []).forEach((it) => {
      S.items[it.id] = it;
    });
    (p.remove || []).forEach((id) => {
      if (S.items[id]) S.items[id].removed = true;
      S.thumbs.delete(id);
    });
    S.manifest.version = p.version;
    restoreThumbs(snap);
    S.icStats.restored = S.thumbs.size;
    // Every id was reassigned — selection/focus are re-anchored by content
    // so the user's chosen images stay chosen.
    restoreSelection(sel);
    S.focus = restoreIndex(focKey, focIdx);
    S.anchor = restoreIndex(ancKey, ancIdx);
    S.layoutDirty = true;
    cropSync();
    scheduleDraw();
    return;
  }
  (p.dirs_added || []).forEach((d) => S.manifest!.dirs.push(d));
  (p.upsert || []).forEach((it) => {
    S.items[it.id] = it;
  });
  (p.remove || []).forEach((id) => {
    if (S.items[id]) S.items[id].removed = true;
    S.thumbs.delete(id);
    // A tombstoned item cannot stay selected (ids are stable here, but a
    // removed image must leave the user's set).
    S.selected.delete(id);
  });
  S.manifest.version = p.version;
  S.layoutDirty = true;
  cropSync();
  scheduleDraw();
}

// ---- want-worker pump ----
// N virtual want-workers: keep up to WANT_WORKERS chunked CL_WANT requests
// in flight so thumb delivery never stalls on one round-trip. A worker slot
// is freed when its whole chunk arrived, or after WANT_TIMEOUT — a request
// the server could not serve (deleted/moved item) must not retire a slot
// permanently.
const WANT_WORKERS = 6,
  WANT_CHUNK = 8,
  WANT_TIMEOUT = 65000;
// A requested thumbnail that never arrives is retried: drop it from
// `pending` so the next draw() renews the request. Preview generation on
// a slow mount legitimately takes tens of seconds — the server answers
// within 60 s — so renew at 45 s, not sooner.
const PENDING_TIMEOUT = 45000;
// A dispatched action the server never acknowledges is retried by the user
// (the socket must be dead). Once the server acks the enqueue the op is in
// its queue and is finished even across a restart — so a queued delete is
// never timed out here, however slow the filesystem is.
const ACTION_ACK_TIMEOUT = 30000;

export function pumpWants() {
  while (
    S.wantSlots.size < WANT_WORKERS &&
    S.wantQ.length &&
    S.dataWs &&
    S.dataWs.readyState === 1
  ) {
    const chunk = S.wantQ.splice(0, WANT_CHUNK);
    S.icStats.wantSent += chunk.length;
    const reqId = ++S.wantCtr;
    const b = new Uint8Array(2 + 4 * chunk.length),
      v = new DataView(b.buffer);
    v.setUint16(0, chunk.length, true);
    chunk.forEach((id, i) => v.setUint32(2 + 4 * i, id, true));
    S.dataWs.send(frame(CL_WANT, reqId, b));
    S.wantSlots.set(reqId, { left: new Set(chunk), at: Date.now() });
  }
}

// Housekeeping: retire stalled want slots, retry lost thumbnails, and fail
// pending actions the server never acknowledged.
export function startHousekeeping() {
  setInterval(() => {
    const now = Date.now();
    let dirty = false;
    for (const [reqId, s] of S.wantSlots)
      if (now - s.at > WANT_TIMEOUT) {
        S.wantSlots.delete(reqId);
        dirty = true;
      }
    for (const [id, at] of S.pending)
      if (now - at > PENDING_TIMEOUT) {
        S.pending.delete(id);
        dirty = true;
      }
    for (const [tag, a] of S.pendingActions)
      if (!a.queued && now - a.at > ACTION_ACK_TIMEOUT) {
        S.pendingActions.delete(tag);
        // The dispatch never reached the server: bring its tiles back so the
        // user can retry instead of looking at holes.
        for (const i of a.ids || [])
          if (S.items[i] && S.items[i].removed) S.items[i].removed = false;
        statusEl.textContent = `${a.kind} was not acknowledged — try again`;
        dirty = true;
      }
    if (dirty) pumpWants();
    // Always redraw: draw() re-evaluates which visible tiles still lack a
    // thumbnail and re-queues them. This is the self-healing loop that keeps
    // a blank viewport from staying blank after lost/dropped pushes.
    scheduleDraw();
  }, 1000);
}

// ---- decode worker pool ----
// createImageBitmap on the main thread shares scheduling with draw()/events
// — under a batch flood that's the real thumb-rate cap. ImageBitmap
// transfers back at zero cost, so JPEGs decode off-thread and only finished
// bitmaps cross back.
const DEC_WORKERS = 4;
try {
  const decSrc =
    "onmessage=e=>{const{id,b}=e.data;createImageBitmap(b).then(bmp=>postMessage({id,bmp},[bmp]),err=>postMessage({id,bmp:null,err:String(err)}))}";
  const decUrl = URL.createObjectURL(
    new Blob([decSrc], { type: "text/javascript" }),
  );
  for (let i = 0; i < DEC_WORKERS; i++) {
    const w = new Worker(decUrl);
    w.onmessage = (e: MessageEvent) => {
      const { id, bmp, err } = e.data as {
        id: number;
        bmp: ImageBitmap | null;
        err?: string;
      };
      onDecoded(id, bmp, err);
    };
    w.onerror = () => {};
    S.decPool.push(w);
  }
} catch (e) {
  /* Worker/createImageBitmap unavailable → main-thread fallback */
}
let decRR = 0;

export function decodeThumb(id: number, jpeg: Blob) {
  if (S.decPool.length) {
    const wi = (decRR = (decRR + 1) % S.decPool.length),
      w = S.decPool[wi];
    S.decJobs.set(id, { w: wi, at: Date.now() });
    w.postMessage({ id, b: jpeg }); // Blob clones by reference — no copy
  } else {
    S.decJobs.set(id, { w: -1, at: Date.now() });
    createImageBitmap(jpeg).then(
      (bmp) => onDecoded(id, bmp),
      (err) => onDecoded(id, null, String(err)),
    );
  }
}

// Decode-failure backoff: without it a rejected createImageBitmap clears
// `pending`, the next draw() re-wants the id, and the whole visible set
// retries at frame rate — thousands of wasted server hits per second.
// Exponential, capped at 60 s; cleared on success/resync (new bytes may
// decode fine) and removed on the resync path entirely.
export function onDecoded(id: number, bmp: ImageBitmap | null, err?: string) {
  S.decJobs.delete(id);
  if (bmp) {
    S.icStats.thumbOk++;
    S.thumbs.set(id, bmp);
    S.decRetry.delete(id);
    S.srvErrs.delete(id);
    // With no manifest dims, the bitmap's aspect is the fallback — and the
    // layout was computed before this thumb existed. Without a re-layout
    // the tile keeps its square placeholder geometry and the image is
    // drawn stretched into it.
    const it = S.items[id];
    if (it && !(it.w > 0 && it.h > 0)) S.layoutDirty = true;
  } else {
    S.icStats.decFail++;
    S.icStats.decErr = String(err || "");
    S.pending.delete(id);
    const r = S.decRetry.get(id) || { n: 0, next: 0 };
    r.n++;
    r.next = Date.now() + Math.min(60000, 250 * (1 << Math.min(r.n, 8)));
    S.decRetry.set(id, r);
    // Tell the server the cached preview is presumed corrupt — it drops
    // the persisted file, regenerates, and pushes fresh bytes. The
    // server-side cooldown absorbs repeat reports for one file.
    const it = S.items[id];
    if (it && !it.removed && S.dataWs && S.dataWs.readyState === 1) {
      const b = new Uint8Array(12),
        v = new DataView(b.buffer);
      v.setUint32(0, id, true);
      v.setBigUint64(4, BigInt(it.sig || "0"), true);
      S.dataWs.send(frame(CL_BAD_PREVIEW, 0, b));
      S.icStats.badSent = ((S.icStats.badSent as number) || 0) + 1;
    }
  }
  scheduleDraw();
}

export function onThumb(
  id: number,
  sig: string,
  jpeg: Blob,
  reqId: number,
) {
  S.pending.delete(id);
  // Free the want-worker slot that asked for this id (sweep pushes carry
  // req_id 0 and free nothing).
  const slot = S.wantSlots.get(reqId);
  if (slot) {
    slot.left.delete(id);
    if (!slot.left.size) {
      S.wantSlots.delete(reqId);
      pumpWants();
    }
  }
  const it = S.items[id];
  // Drop pushes for a known item whose content no longer matches —
  // the id was reassigned mid-flight, tombstoned, or the file changed.
  // Unknown ids (manifest still loading) are kept: ids are positional
  // from that same manifest, and resyncs clear thumbs anyway.
  // A dropped frame must still trigger a redraw: the tile is missing and
  // `pending` was just cleared, so the next draw re-requests it. Without
  // this the page can go idle on a viewport full of blank tiles.
  if (it && it.removed) {
    S.icStats.thumbDrop++;
    scheduleDraw();
    return;
  }
  if (it && sig !== "0" && it.sig !== sig) {
    // Server and client disagree on this file's signature. The push comes
    // from the authoritative manifest, so adopt its sig and keep the
    // thumbnail. Dropping it instead leaves the tile permanently missing:
    // the client re-wants it forever while the server serves identical
    // bytes. (No manifest re-pull here — that clears thumbnails/screen
    // state and would make unrelated updates destructive.)
    S.icStats.thumbResig = ((S.icStats.thumbResig as number) || 0) + 1;
    it.sig = sig;
  }
  if (sig !== "0" && S.thumbs.has(id)) {
    S.icStats.thumbDup++;
    scheduleDraw();
    return; // exact duplicate
  }
  decodeThumb(id, jpeg);
}
