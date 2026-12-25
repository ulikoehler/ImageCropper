// Shared mutable client state + DOM refs. Everything the modules touch
// lives on `S` so cross-module imports stay one-directional and the e2e
// debug getters (window.view, window.crop, …) can read live values.

import type { Manifest, ManifestItem, ManifestPatch } from "./protocol";

export const canvas = document.getElementById("c") as HTMLCanvasElement;
export const ctx = canvas.getContext("2d")!;
export const topEl = document.getElementById("top") as HTMLElement;
export const statusEl = document.getElementById("status") as HTMLElement;
export const helpEl = document.getElementById("help") as HTMLElement;
export const hudEl = document.getElementById("hud") as HTMLElement;
export const fsBar = document.getElementById("fsbar") as HTMLElement;
export const fsPathEl = document.getElementById("fspath") as HTMLElement;
export const fsCopyEl = document.getElementById("fscopy") as HTMLElement;

export interface PendingAction {
  kind: string;
  at: number;
  queued: boolean;
  ids?: number[];
  key?: string | null;
  payload?: Record<string, unknown>;
  outName?: string;
  origBytes?: number;
  itemId?: number;
  retried?: boolean;
}

export interface IcStats {
  wantSent: number;
  thumbRecv: number;
  thumbDrop: number;
  thumbDup: number;
  batchRecv: number;
  thumbOk: number;
  decFail: number;
  resyncs: number;
  restored: number;
  thumbClears: number;
  lastFrameAt: number;
  lastFrameType: number;
  lastEventAt: number;
  lastEventEv: string;
  lastThumbMagic: number[] | null;
  frames: Record<number, number>;
  errs: string[];
  [k: string]: unknown;
}

export interface Row {
  ids: number[];
  w: number;
  last?: boolean;
}

export interface DragState {
  x0: number;
  y0: number;
  anchor: number;
  mode: number; // 0 replace, 1 add, 2 toggle
  base: Set<number>;
  rect: { x: number; y: number; w: number; h: number } | null;
}

// ---- crop mode state ----

export interface Sel {
  x0: number;
  y0: number;
  x1: number;
  y1: number;
}

export type CropViewState = "empty" | "loading" | "ready" | "failed";

/** Anything drawImage() accepts that also exposes pixel dims. */
export type CropBitmap = ImageBitmap | HTMLCanvasElement;

export interface CropDragNew {
  type: "new";
  ax: number;
  ay: number;
  keep: boolean;
  started: boolean;
}

export interface CropDragHandle {
  type: "handle";
  h: number;
  si: number;
  orig: Sel;
  sx: number;
  sy: number;
}

export type CropDrag = CropDragNew | CropDragHandle;

export interface HistEntry {
  dirName: string | null;
  quarters: number;
  key: string | null;
  rewritten: boolean;
}

export interface HitBtn {
  x: number;
  y: number;
  w: number;
  h: number;
  fn: () => void;
}

export interface CropStats {
  conv: { files: number; orig: number; neu: number; min: number | null; max: number | null };
  delFiles: number;
  delBytes: number;
}

export interface CropState {
  all: boolean;
  singleIdx: number;
  idx: number;
  key: string | null;
  dirName: string | null;
  bmp: CropBitmap | null;
  natW: number;
  natH: number;
  quarters: number;
  sels: Sel[];
  state: CropViewState;
  failMsg: string;
  hist: HistEntry[];
  escLeft: number;
  done: boolean;
  justSavedDN: string | null;
  previewOn: boolean;
  previewBmp: HTMLCanvasElement | null;
  drag: CropDrag | null;
  arrows: Set<string>;
  fetchSeq: number;
  stats: CropStats;
  hitBtns: HitBtn[];
  /** Scratch field used by the preview combiner (src canvas). */
  _srcImg?: CanvasImageSource;
}

export const S = {
  // ---- manifest / items ----
  manifest: null as Manifest | null,
  items: [] as ManifestItem[],
  thumbs: new Map<number, ImageBitmap>(),
  pending: new Map<number, number>(),
  scanning: false,
  scanErrs: [] as string[],
  scanEnded: false,
  reloading: false,
  manifestResynced: false,
  pendingPatches: [] as ManifestPatch[],

  // ---- view / layout ----
  view: "album" as "album" | "crop",
  crop: null as CropState | null,
  tileH: 180,
  zoom: 1.0,
  viewW: 1.0,
  scrollY: 0,
  rows: [] as Row[],
  layoutDirty: true,
  layoutW: 0,
  selected: new Set<number>(),
  focus: 0,
  anchor: 0,
  mouseSelect: "sequence",
  drag: null as DragState | null,
  suppressClick: false,
  mouseX: -1,
  mouseY: -1,
  creditBudget: 8 * 1024 * 1024,

  // ---- sockets ----
  bulkWs: null as WebSocket | null,
  dataWs: null as WebSocket | null,

  // ---- thumbnail pipeline ----
  wantQ: [] as number[],
  wantCtr: 0,
  wantSlots: new Map<number, { left: Set<number>; at: number }>(),
  decPool: [] as Worker[],
  decJobs: new Map<number, { w: number; at: number }>(),
  decRetry: new Map<number, { n: number; next: number }>(),
  srvErrs: new Map<number, string>(),

  // ---- fullscreen preview ----
  fsMode: false,
  screenBmp: null as ImageBitmap | null,
  screenIdx: -1,
  screenFetching: new Set<number>(),
  screenFail: new Map<number, { msg: string; next: number }>(),

  // ---- actions ----
  pendingTagBase: Math.floor(Math.random() * 0x1000) * 0x100000,
  pendingCtr: 0,
  pendingActions: new Map<number, PendingAction>(),

  // ---- scheduling / debug ----
  drawQueued: false,
  spinRAF: false,
  icStats: {
    wantSent: 0,
    thumbRecv: 0,
    thumbDrop: 0,
    thumbDup: 0,
    batchRecv: 0,
    thumbOk: 0,
    decFail: 0,
    resyncs: 0,
    restored: 0,
    thumbClears: 0,
    lastFrameAt: 0,
    lastFrameType: 0,
    lastEventAt: 0,
    lastEventEv: "",
    lastThumbMagic: null,
    frames: {},
    errs: [],
  } as IcStats,
};

helpEl.textContent =
  "scroll: wheel · zoom: +/- · width: w/W · select: click/ctrl/shift · delete: Del · move: m · fullscreen: f (toggle, ←/→) · crop: c";
