// /data channel dispatch: thumbnail pushes (single + batched) and the
// JSON event stream (actions, scans, manifest patches, errors).

import {
  CL_ACTION,
  EV_EVENT,
  EV_THUMB,
  EV_THUMB_BATCH,
  frame,
  str,
  type Frame,
} from "./protocol";
import { S, statusEl, type PendingAction } from "./state";
import {
  applyPatch,
  itemKey,
  onThumb,
  pumpWants,
  refreshManifest,
} from "./net";
import { scheduleDraw } from "./render";
import { cropDirName } from "./crop";

const textDecoder = new TextDecoder();

export function onData(f: Frame) {
  S.icStats.frames[f.type] = (S.icStats.frames[f.type] || 0) + 1;
  S.icStats.lastFrameAt = Date.now();
  S.icStats.lastFrameType = f.type;
  if (f.type === EV_THUMB) {
    S.icStats.thumbRecv++;
    const v = new DataView(f.payload.buffer, f.payload.byteOffset);
    // Raw payload magic — no Blob involved, so this can't fail the way
    // createImageBitmap does. FF D8 = valid JPEG SOI; anything else means
    // the server pushed corrupt bytes (→ badMagic, CL_BAD_PREVIEW regen).
    const jb = f.payload.subarray(12, 20);
    S.icStats.lastThumbMagic = [...jb];
    if (jb.length < 2 || jb[0] !== 0xff || jb[1] !== 0xd8)
      S.icStats.badMagic = ((S.icStats.badMagic as number) || 0) + 1;
    onThumb(
      v.getUint32(0, true),
      v.getBigUint64(4, true).toString(),
      new Blob([f.payload.subarray(12)], { type: "image/jpeg" }),
      f.reqId,
    );
  } else if (f.type === EV_THUMB_BATCH) {
    // One WS message, N thumbnails: [u16 count][u32 id,u64 sig,u32 len,
    // jpeg]×N. One Blob backing the whole frame — each thumb decodes off
    // a lazy slice (zero copies) and all N createImageBitmap calls run in
    // parallel instead of trickling one-per-message.
    const buf = f.payload.buffer,
      base = f.payload.byteOffset;
    const v = new DataView(buf, base);
    const n = v.getUint16(0, true);
    S.icStats.thumbRecv += n;
    S.icStats.batchRecv++;
    const blob = new Blob([f.payload], { type: "application/octet-stream" });
    let off = 2;
    for (let i = 0; i < n; i++) {
      const id = v.getUint32(off, true),
        sig = v.getBigUint64(off + 4, true).toString();
      const len = v.getUint32(off + 12, true);
      off += 16;
      const jb = f.payload.subarray(off, off + Math.min(len, 8));
      S.icStats.lastThumbMagic = [...jb];
      if (jb.length < 2 || jb[0] !== 0xff || jb[1] !== 0xd8)
        S.icStats.badMagic = ((S.icStats.badMagic as number) || 0) + 1;
      const slice = blob.slice(off, off + len, "image/jpeg");
      off += len;
      onThumb(id, sig, slice, f.reqId);
    }
  } else if (f.type === EV_EVENT) {
    const ev = JSON.parse(textDecoder.decode(f.payload));
    S.icStats.lastEventAt = Date.now();
    S.icStats.lastEventEv = ev.ev;
    if (ev.ev === "action-queued") {
      const act = S.pendingActions.get(ev.tag) as PendingAction | undefined;
      // The op is in the server's queue — it will finish in its own time.
      if (act) act.queued = true;
    }
    if (ev.ev === "action-done") {
      const act = S.pendingActions.get(ev.tag) as PendingAction | undefined;
      if (act != null) {
        // A stale signature means the manifest entry predated a disk
        // change. The server re-syncs the entry and broadcasts the
        // refreshed item BEFORE this ack, so retry once with the new sig.
        if (
          !ev.ok &&
          /stale signature/.test(ev.error || "") &&
          !act.retried
        ) {
          // Crop entries re-anchor by content key (ids may have been
          // renumbered); other kinds keep the positional id.
          let ii = -1;
          if (act.kind === "crop" && act.key)
            for (let j = 0; j < S.items.length; j++)
              if (S.items[j] && !S.items[j].removed && itemKey(j) === act.key) {
                ii = j;
                break;
              }
          if (ii < 0 && act.ids && act.ids[0] != null) ii = act.ids[0];
          const it = ii >= 0 ? S.items[ii] : null;
          if (it && !it.removed && S.dataWs && S.dataWs.readyState === 1) {
            act.retried = true;
            act.queued = false;
            act.at = Date.now();
            // Crop/resave don't remove the source — only delete/move
            // tombstone optimistically.
            if (act.kind !== "crop") it.removed = true;
            S.thumbs.delete(it.id);
            const dir = S.manifest ? S.manifest.dirs[it.dir_index] || "" : "";
            const payload = act.payload
              ? { ...act.payload, sig: it.sig }
              : { kind: act.kind, id: it.id, sig: it.sig };
            S.dataWs.send(
              frame(
                CL_ACTION,
                0,
                str(
                  JSON.stringify({
                    tag: ev.tag,
                    ...payload,
                    path: dir ? dir + "/" + it.name : it.name,
                  }),
                ),
              ),
            );
            scheduleDraw();
            return;
          }
        }
        S.pendingActions.delete(ev.tag);
        // Tombstones and restores arrive as manifest patches (ordered
        // ahead of the ack) — the ack only runs the pending counter,
        // stats, and surfaces failures.
        if (ev.ok && S.crop) {
          if (act.kind === "crop") {
            // Conversion stats: original = bytes at dispatch; new = the
            // output item's post-patch size (found by predicted name).
            let nb = 0;
            for (let j = 0; j < S.items.length; j++) {
              const it3 = S.items[j];
              if (
                it3 &&
                !it3.removed &&
                (cropDirName(j) ===
                  `${S.manifest!.dirs[it3.dir_index]}|${act.outName}` ||
                  itemKey(j) === act.key)
              ) {
                nb = it3.bytes || 0;
                break;
              }
            }
            const st = S.crop.stats.conv,
              sv = (act.origBytes || 0) - nb;
            st.files++;
            st.orig += act.origBytes || 0;
            st.neu += nb;
            st.min = st.min == null ? sv : Math.min(st.min, sv);
            st.max = st.max == null ? sv : Math.max(st.max, sv);
          } else if (act.kind === "delete") {
            S.crop.stats.delFiles++;
            S.crop.stats.delBytes += ev.bytes || 0;
          }
        }
        if (!ev.ok)
          statusEl.textContent = `${act.kind} failed: ${ev.error || "?"}`;
        scheduleDraw();
      }
    }
    if (ev.ev === "thumb-ready") {
      // The produced preview knows the source's natural dims — if the
      // manifest entry has none (sniff failed / stale), fill them in.
      const it = S.items[ev.id];
      if (it && ev.w > 0 && ev.h > 0 && !(it.w > 0 && it.h > 0)) {
        it.w = ev.w;
        it.h = ev.h;
        S.layoutDirty = true;
        scheduleDraw();
      }
    }
    if (ev.ev === "thumb-error") {
      // Server-side produce failure for a wanted thumbnail: mark the
      // tile failed (red mark + timed re-want, same as a decode
      // failure) instead of letting it spin forever. A sig mismatch
      // means the file changed since — ignore the stale report.
      const it = S.items[ev.id];
      S.icStats.srvErr = ((S.icStats.srvErr as number) || 0) + 1;
      S.icStats.lastSrvErr = ev.err || ev.kind || "";
      if (it && !it.removed && !(ev.sig && ev.sig !== it.sig)) {
        S.pending.delete(ev.id);
        for (const [reqId, s] of S.wantSlots) {
          s.left.delete(ev.id);
          if (!s.left.size) S.wantSlots.delete(reqId);
        }
        pumpWants();
        const r = S.decRetry.get(ev.id) || { n: 0, next: 0 };
        r.n++;
        r.next = Date.now() + Math.min(60000, 250 * (1 << Math.min(r.n, 8)));
        S.decRetry.set(ev.id, r);
        S.srvErrs.set(ev.id, ev.err || ev.kind || "preview failed");
        statusEl.textContent = `preview failed: ${S.srvErrs.get(ev.id)}`;
      }
      scheduleDraw();
    }
    if (ev.ev === "scan-start") {
      S.scanning = true;
      S.scanEnded = false;
      scheduleDraw();
    }
    if (ev.ev === "scan-end") {
      S.scanning = false;
      S.scanEnded = true;
      if (ev.count === 0 && !S.scanErrs.length)
        statusEl.textContent =
          "no images found — check the path, extensions and filters (use -r for subdirs)";
      else if (S.scanErrs.length)
        statusEl.textContent = `scan done — ${ev.count} images, ${S.scanErrs.length} errors (last: ${S.scanErrs[S.scanErrs.length - 1]})`;
      scheduleDraw();
    }
    if (ev.ev === "scan-error") {
      S.scanErrs.push(ev.msg || "?");
      statusEl.textContent = `scan error: ${ev.msg}`;
      scheduleDraw();
    }
    if (ev.ev === "manifest-patch") applyPatch(ev.patch || {});
    if (ev.ev === "fs-changed") refreshManifest().catch(() => {});
    if (ev.ev === "progress")
      statusEl.textContent = `previews ${ev.done}/${ev.queued}`;
  }
}
