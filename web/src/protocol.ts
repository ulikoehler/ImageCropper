// Wire protocol constants + frame codec + manifest/event types.
// Mirrors the /data and /bulk WebSocket channels in src/server/.

export const EV_EVENT = 0x01,
  EV_THUMB = 0x02,
  EV_THUMB_BATCH = 0x03,
  EV_PONG = 0x06;
export const CL_HELLO = 0x10,
  CL_WANT = 0x11,
  CL_VIEWPORT = 0x12,
  CL_FOCUS = 0x13,
  CL_ACTION = 0x14,
  CL_CREDIT = 0x15,
  CL_PAUSE = 0x16,
  CL_RESUME = 0x17,
  CL_PING = 0x18,
  CL_BAD_PREVIEW = 0x1a;
export const BK_MANIFEST = 0x20,
  BK_FULL_HEAD = 0x22,
  BK_FULL_CHUNK = 0x21,
  BK_GET_MANIFEST = 0x28,
  BK_GET_FULL = 0x29;

export interface Frame {
  type: number;
  reqId: number;
  flags: number;
  len: number;
  payload: Uint8Array<ArrayBuffer>;
}

export function frame(
  type: number,
  reqId: number,
  payload: Uint8Array,
  flags = 0,
): Uint8Array<ArrayBuffer> {
  const b = new Uint8Array(13 + payload.length),
    v = new DataView(b.buffer);
  b[0] = type;
  v.setUint32(1, reqId, true);
  v.setUint32(5, flags, true);
  v.setUint32(9, payload.length, true);
  b.set(payload, 13);
  return b;
}

export function unframe(buf: ArrayBuffer): Frame {
  const v = new DataView(buf),
    b = new Uint8Array(buf);
  return {
    type: b[0],
    reqId: v.getUint32(1, true),
    flags: v.getUint32(5, true),
    len: v.getUint32(9, true),
    payload: b.subarray(13),
  };
}

export const u32s = (...n: number[]) => {
  const b = new Uint8Array(4 * n.length),
    v = new DataView(b.buffer);
  n.forEach((x, i) => v.setUint32(4 * i, x, true));
  return b;
};

const textEncoder = new TextEncoder();
export const str = (s: string) => textEncoder.encode(s);

export const token =
  new URLSearchParams(location.search).get("token") || "";

// ---- manifest JSON shapes (src/server/manifest.rs) ----

export interface ManifestItem {
  id: number;
  name: string;
  dir_index: number;
  w: number;
  h: number;
  bytes: number;
  /** Content signature as decimal string (u64). */
  sig: string;
  removed?: boolean;
}

export interface Manifest {
  version: number;
  mode: string; // "Album" | "Crop"
  generated_ms: number;
  dirs: string[];
  roots: string[];
  mouse_select?: string;
  quality?: number;
  format?: string; // "Jpg" | "Png" | "Webp" | "Avif"
  resave?: boolean;
  skip_unloadable?: boolean;
  force_delete?: boolean;
  items: ManifestItem[];
}

export interface ManifestPatch {
  version: number;
  resync?: boolean;
  dirs_added?: string[];
  upsert?: ManifestItem[];
  remove?: number[];
}

// ---- /bulk replies ----

export interface BulkHead {
  w: number;
  h: number;
  fmt: number;
  /** Produce-failure reason appended after the fixed head fields. */
  reason: string;
}

export interface BulkReply {
  head: BulkHead | null;
  body: Uint8Array<ArrayBuffer>;
}
