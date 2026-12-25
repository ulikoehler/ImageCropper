# ImageCropper dev notes

## Build/test under a 6 GB memory cap

Linking is the memory bottleneck on this repo: `rust-lld` uses ~2 GB per
binary and the host has 16 cores, so default parallelism can spawn many
concurrent links (>6 GB). Rust test binaries barely register; it's the links.

Run builds/tests inside a systemd cgroup scope and bound link jobs:

```sh
systemd-run --user --scope --quiet -p MemoryMax=6G --unit ic-build --collect \
    bash -c 'CARGO_BUILD_JOBS=2 cargo test'
```

- `CARGO_BUILD_JOBS=2` keeps ≤2 `lld` invocations in flight (~4 GB worst case).
- If the scope gets `oom-kill`ed during `Compiling`, lower jobs further.
- `dav1d` builds against the system `libdav1d-dev` (installed); the
  `SYSTEM_DEPS_DAV1D_BUILD_INTERNAL=always` fallback is no longer needed.
- AVIF decode (dav1d, the only C dep) is behind the default `avif-decode`
  feature; AVIF *encode* (ravif/rav1e) is always on. For a fully static
  binary (e.g. old-glibc hosts like the Synology NAS at 10.9.2.200, glibc
  2.36):
  `cargo rustc --release --no-default-features --bin imagecropper -- -C target-feature=+crt-static`
  Static glibc can't `dlopen`, so wgpu/Vulkan paths are dead — CPU
  fallbacks only. Note `/tmp` on that NAS is `noexec`; run from `$HOME`.
- GPU JPEG decode: `src/gpujpeg/` — pure-Rust wgpu/WGSL port of the
  former C++/Vulkan decoder, bit-exact vs libjpeg-turbo. Baseline and
  progressive (SOF2) both decode on GPU; DRI=0 scans get virtual
  restart intervals from a host survey pass (256-MCU snapshots of bit
  position/DC preds/EOBRUN, deferred to post-submit for AC-refine
  scans). EXIF orientation applies in the upsample shader.
  Unsupported files (non-8-bit, arithmetic, >3 comps) and missing GPU
  fall back to zune automatically. `IC_NO_GPUJPEG=1` disables at
  runtime. Decodes serialize on one device via a process-wide mutex.
- Crop-mode image pipeline: decode happens exactly once per image in the
  loader workers, which keep BOTH the full-resolution pixels (shared as
  `Arc<DynamicImage>`) and a screen-sized display copy in RAM. Display uses
  the small copy; crop/rotate/encode always operate on the full pixels —
  there is no re-decode at save time. Downscaling to screen size runs on
  the GPU wherever possible: JPEGs decode+resize in one gpujpeg session,
  other formats go through `gpujpeg::resize_rgba_external` (Lanczos, same
  pipeline). Selections are stored in thumbnail coordinates and scaled by
  full/thumb inside the saver; rotation is tracked as quarter-turns per
  image (carried through the history) and applied at save time. `--preload
  N` (default 32) is the fast-load window; it is re-evaluated every frame
  against the current file order, so re-sorting the tail just re-points
  the requests.
- Memory architecture: the preload cache stores screen-sized
  thumbnails ONLY (`PreloadedImage.full` is `None` for window
  entries). Full-res pixels are fetched on demand via
  `Loader::ensure_full`/`full_for` (bounded `full_map`, cap 16) for
  the current image + history; `SaveRequest.image: Option` — `None`
  makes the saver re-read/decode `original_path` itself (decode runs
  BEFORE `backup_original` moves the file). Preview crops the thumb
  first, upgrades to full-res when it lands (spinner while pending).
- Web UI (`web/`): Vite + TypeScript, no framework — Canvas2D rendering,
  same WS protocol as the old `app.js`. `web/dist` is embedded into the
  binary via `include_dir!`; `build.rs` auto-runs `npm run build` when
  sources are newer than `dist/index.html`, and embeds a stub "not built"
  page when node/npm is missing (so `cargo build`/`cargo test` still work
  on npm-less machines). `IC_DIST_FP` fingerprints the dist tree so cargo
  recompiles the embed on every bundle change.
  - Typecheck: `cd web && npx tsc --noEmit`; build: `npx vite build`.
  - Dev loop: run the backend (`imagecropper album --serve=127.0.0.1:8790`
    or `crop --serve=…`), then `cd web && npm run dev` — vite on :5173
    proxies `/data`, `/bulk`, `/orig`, `/healthz`, `/debugz` to
    `IC_BACKEND` (default `http://127.0.0.1:8790`).
  - `web/src/main.ts` re-publishes all mutable state on `window` (live
    getter+setter pairs) plus every function/constant the e2e specs and
    debugging touch — the Playwright specs `page.evaluate()` bare globals
    (`view`, `items`, `focus = i`, `tileH = 600`, `onData` wrapping, …).
    Keep that surface in sync when renaming state; WS dispatch goes
    through `window.onData`/`window.onBulk` so specs can wrap them.
- Playwright E2E: `cd e2e && npx playwright test` (chromium already installed
  under `~/.cache/ms-playwright`; the config launches `imagecropper album
  --serve=127.0.0.1:8790 -G -m e2e/.move-target e2e/.fixtures` itself and
  regenerates fixtures from `e2e/fixtures.js` inside the webServer command —
  Playwright starts `webServer` *before* `globalSetup`).
