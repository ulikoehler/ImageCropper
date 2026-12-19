pub mod canvas;
pub mod loader;
pub mod saver;

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use eframe::{
    egui::{self, Color32, ViewportCommand},
    egui_wgpu::RenderState,
    App, Frame,
};
use image::DynamicImage;
use wgpu;

use crate::{
    fs_utils::{
        format_deletion_summary, format_overall_summary, format_savings_summary, format_size,
        ConversionStats, TRASH_DIR,
    },
    image_utils::{
        combine_crops, resize_to_fit, to_color_image, OutputFormat, PreloadedImage,
        SaveRequest,
    },
    ui::{ImageMetrics, KeyboardState},
};

use self::{canvas::Canvas, loader::Loader, saver::Saver};

/// Per-path listing data captured from scan events — the live `-o` sort's
/// key source, so re-sorting mid-scan never touches the filesystem.
#[derive(Clone, Copy)]
struct ScanMeta {
    bytes: u64,
    mtime: Option<u128>,
}

/// Minimum interval between mid-scan re-sorts — the sort is O(n log n)
/// on the UI thread, so it runs a few times a second at most while the
/// scan keeps delivering files.
const LIVE_SORT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Debug, Clone)]
pub struct AppOptions {
    pub dry_run: bool,
    pub quality: u8,
    pub resave: bool,
    pub verbose: bool,
    pub format: OutputFormat,
    pub parallel: usize,
    pub benchmark: bool,
    /// Unlink deleted files permanently instead of moving to trash.
    pub force_delete: bool,
    /// When true, shutdown requests set `exit_to_album` instead of closing
    /// the window — used when the crop UI is embedded inside the album view.
    pub embedded: bool,
    /// Fast-load window size: how many upcoming images keep a cached
    /// screen-sized copy.
    pub preload: usize,
    /// Automatically advance past images that fail to decode. When false
    /// the error state stays on screen until the user moves on.
    pub skip_unloadable: bool,
    /// Host-RAM budget for the preloaded full-res + display copies, in
    /// MiB. Window entries beyond it are evicted furthest-future first.
    pub cache_mb: u64,
    /// Enable the JSON-RPC control channel (`--rpc`).
    pub rpc: bool,
}

/// Times a block and logs a warning when it exceeds the threshold.
/// UI-thread stall hunting: every suspect section of `ui()` is wrapped.
macro_rules! timed {
    ($name:expr, $thresh_ms:expr, $body:expr) => {{
        let __t = std::time::Instant::now();
        let __r = $body;
        let __d = __t.elapsed();
        if __d > std::time::Duration::from_millis($thresh_ms) {
            log::warn!("slow ui section [{}] took {:?}", $name, __d);
        }
        __r
    }};
}

/// Frame checkpoint recorder: on slow frames the Drop impl prints the
/// top inter-checkpoint gaps, so a stall localizes to the code between
/// two marks in a single run — no per-section thresholds needed.
struct UiCkpt {
    t0: std::time::Instant,
    pts: Vec<(&'static str, std::time::Instant)>,
    min0: u64,
    maj0: u64,
}

fn fault_counts() -> (u64, u64) {
    // /proc/self/stat after ')': state ppid pgrp session tty tpgid flags
    // minflt cminflt majflt — indices 7 and 9 in the token stream.
    if let Ok(s) = std::fs::read_to_string("/proc/self/stat") {
        if let Some((_, tail)) = s.rsplit_once(')') {
            let toks: Vec<&str> = tail.split_whitespace().collect();
            let minf = toks.get(7).and_then(|v| v.parse().ok()).unwrap_or(0);
            let majf = toks.get(9).and_then(|v| v.parse().ok()).unwrap_or(0);
            return (minf, majf);
        }
    }
    (0, 0)
}

impl UiCkpt {
    fn new() -> Self {
        let (min0, maj0) = fault_counts();
        Self { t0: std::time::Instant::now(), pts: Vec::with_capacity(48), min0, maj0 }
    }
    fn mark(&mut self, label: &'static str) {
        self.pts.push((label, std::time::Instant::now()));
    }
}

impl Drop for UiCkpt {
    fn drop(&mut self) {
        let total = self.t0.elapsed();
        if total < std::time::Duration::from_millis(200) {
            return;
        }
        let (min1, maj1) = fault_counts();
        // Deltas between consecutive marks; the first segment runs from
        // t0 to the first mark.
        let mut segs: Vec<(std::time::Duration, String)> = Vec::new();
        let mut prev_t = self.t0;
        let mut prev_l = "ui-start";
        for (label, t) in &self.pts {
            segs.push((*t - prev_t, format!("{} -> {}", prev_l, label)));
            prev_t = *t;
            prev_l = label;
        }
        segs.push((std::time::Instant::now() - prev_t, format!("{} -> ui-end", prev_l)));
        segs.sort_by_key(|(d, _)| std::cmp::Reverse(*d));
        let top: Vec<String> = segs
            .iter()
            .take(4)
            .map(|(d, s)| format!("{:?} [{}]", d, s))
            .collect();
        log::warn!(
            "ui() slow frame {:?} — top segments: {} | faults: minflt={} majflt={}",
            total,
            top.join(", "),
            min1 - self.min0,
            maj1 - self.maj0
        );
    }
}

pub struct ImageCropperApp {
    pub files: Vec<PathBuf>,
    pub current_index: usize,
    pub dry_run: bool,
    pub quality: u8,
    pub resave: bool,
    pub format: OutputFormat,
    /// Fast-load window: how many upcoming images must keep a cached
    /// screen-sized copy (see `--preload`).
    pub preload: usize,
    /// Auto-advance past images whose decode fails (see `--no-skip-unloadable`).
    pub skip_unloadable: bool,
    /// Host-RAM budget for cached preloads in MiB (see `--cache-mb`).
    pub cache_mb: u64,
    pub image: Option<DynamicImage>,
    pub texture: Option<(egui::TextureId, wgpu::Texture)>,
    pub preview_texture: Option<egui::TextureHandle>,
    /// Frame timing instrumentation: wall-clock of the previous `ui`
    /// call — gaps beyond the repaint cadence mean the UI thread (or
    /// the GPU underneath it) stalled.
    last_frame: Option<std::time::Instant>,
    /// JSON-RPC control channel (`--rpc`), if enabled.
    pub rpc: Option<crate::rpc::RpcServer>,
    /// Async preview pipeline: generation counter + result channel.
    /// Cropping/resizing full-resolution previews is heavy CPU work —
    /// it runs in a background thread; the UI only loads the texture.
    preview_job: u64,
    preview_rx: Option<std::sync::mpsc::Receiver<(u64, egui::ColorImage, bool)>>,
    /// Last path reported via `image/changed` — dedup for notifications.
    rpc_last_path: Option<PathBuf>,
    /// Whether `preview_texture` was rendered from the full-resolution
    /// decode (vs. the display thumbnail). Used to trigger the
    /// thumb → full upgrade once the on-demand decode lands.
    preview_from_full: bool,
    pub image_size: egui::Vec2,
    pub canvas: Canvas,
    pub loader: Loader,
    pub saver: Saver,
    pub verbose: bool,
    pub benchmark: bool,
    pub status: String,
    pub finished: bool,
    pub is_exiting: bool,
    pub exit_attempt_count: usize,
    pub list_completed: bool,
    pub windowed_mode_set: bool,
    pub conversion_stats: ConversionStats,
    pub deleted_files: usize,
    pub total_deleted_bytes: u64,
    pub exit_summary_printed: bool,
    /// Set once we send `ViewportCommand::Close` ourselves — the command
    /// comes back as `close_requested()` next frame, and `logic` must not
    /// veto our own close with `CancelClose`.
    pub close_sent: bool,
    pub embedded: bool,
    /// Set when the app is embedded in the album view and the user asked to
    /// leave crop mode (Esc, or after the image list completed).
    pub exit_to_album: bool,
    /// `--force-delete`: unlink instead of moving to `.imagecropper-trash`.
    pub force_delete: bool,
    /// Streaming directory scan (background); `None` once complete.
    pub scan_rx: Option<std::sync::mpsc::Receiver<crate::fs_utils::ScanEvent>>,
    pub scan_done: bool,
    /// Size/mtime per scanned path — feeds [`Self::live_sort_files`].
    scan_meta: std::collections::HashMap<PathBuf, ScanMeta>,
    /// Last mid-scan re-sort — throttles [`Self::live_sort_files`].
    last_live_sort: std::time::Instant,
    scan_order: crate::cli::SortOrder,
    scan_inverse: bool,
    /// Dedupe set for scan-discovered paths (overlapping roots, resaves).
    files_seen: std::collections::HashSet<PathBuf>,
    /// Set once the current image's load has failed — drives the error
    /// status/text so a bad file doesn't look like it's still loading.
    image_load_failed: bool,
    /// Size of the current file as captured by the loader worker — the HUD
    /// must never stat the file itself (per-frame IO on slow mounts).
    current_file_size: Option<u64>,
    /// Quarter-turns clockwise applied since the current image was loaded.
    /// The display thumbnail is rotated physically; the saver re-applies
    /// the same rotation to the full-resolution decode at save time.
    rotation: u8,
    /// Full-resolution source dimensions of the current image — carried
    /// through the history so crop scaling stays correct after navigation.
    cur_orig_dims: (u32, u32),
    /// The full-resolution decode of the current image, shared with the
    /// cache/history — handed to the saver so crop+rotate+encode always
    /// operate on full-size pixels without a second decode.
    current_full: Option<std::sync::Arc<DynamicImage>>,
    /// Whether the loader target dims were set from the monitor size yet.
    dims_reported: bool,
    /// Background trash/unlink queue for `delete_current` — lazy so a
    /// session without deletes spawns no workers. Shutdown drains it.
    deleter: Option<crate::album::deleter::Deleter>,
    /// In-flight background EXIF sort of the unprocessed tail — key
    /// extraction reads every file, so it must not run on the UI thread.
    exif_sort_job: Option<std::sync::mpsc::Receiver<Vec<PathBuf>>>,
}

impl ImageCropperApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        files: Vec<PathBuf>,
        options: AppOptions,
        scan: Option<crate::cli::ScanStream>,
    ) -> Result<Self> {
        Self::create(
            &cc.egui_ctx,
            cc.wgpu_render_state.as_ref(),
            files,
            options,
            scan,
        )
    }

    /// Create the app from its parts — used both at startup and when the
    /// album view embeds a crop session for a single image.
    pub fn create(
        ctx: &egui::Context,
        render_state: Option<&RenderState>,
        files: Vec<PathBuf>,
        options: AppOptions,
        scan: Option<crate::cli::ScanStream>,
    ) -> Result<Self> {
        let wgpu_render_state = render_state.expect("WGPU enabled");
        let device = wgpu_render_state.device.clone();
        let queue = wgpu_render_state.queue.clone();
        let loader = Loader::with_wgpu(device, queue);
        let saver = Saver::new(options.parallel);
        let canvas = Canvas::new();

        let (scan_rx, scan_order, scan_inverse) = match scan {
            Some(s) => (Some(s.rx), s.order, s.inverse),
            None => (None, crate::cli::SortOrder::Filename, false),
        };
        let files_seen = files.iter().cloned().collect();
        let rpc = if options.rpc {
            match crate::rpc::RpcServer::spawn() {
                Ok(s) => {
                    println!("RPC control listening on 127.0.0.1:{}", s.port);
                    log::info!("rpc control listening on 127.0.0.1:{}", s.port);
                    Some(s)
                }
                Err(e) => {
                    log::warn!("rpc enable failed: {e}");
                    None
                }
            }
        } else {
            None
        };
        let mut app = Self {
            files,
            current_index: 0,
            dry_run: options.dry_run,
            quality: options.quality,
            resave: options.resave,
            preload: options.preload,
            skip_unloadable: options.skip_unloadable,
            cache_mb: options.cache_mb,
            verbose: options.verbose,
            benchmark: options.benchmark,
            format: options.format,
            image: None,
            texture: None,
            preview_texture: None,
            preview_from_full: false,
            last_frame: None,
            rpc,
            rpc_last_path: None,
            preview_job: 0,
            preview_rx: None,
            image_size: egui::Vec2::new(1.0, 1.0),
            canvas,
            loader,
            saver,
            status: String::from("Ready"),
            finished: false,
            is_exiting: false,
            exit_attempt_count: 0,
            list_completed: false,
            windowed_mode_set: false,
            conversion_stats: ConversionStats::default(),
            deleted_files: 0,
            total_deleted_bytes: 0,
            exit_summary_printed: false,
            close_sent: false,
            embedded: options.embedded,
            exit_to_album: false,
            force_delete: options.force_delete,
            scan_done: scan_rx.is_none(),
            scan_rx,
            scan_meta: std::collections::HashMap::new(),
            last_live_sort: std::time::Instant::now(),
            scan_order,
            scan_inverse,
            files_seen,
            image_load_failed: false,
            current_file_size: None,
            rotation: 0,
            cur_orig_dims: (0, 0),
            current_full: None,
            dims_reported: false,
            deleter: None,
            exif_sort_job: None,
        };
        if !app.files.is_empty() {
            app.load_current_image(ctx, Some(wgpu_render_state))?;
        }
        Ok(app)
    }

    /// Pull newly discovered paths from the background scan (deduped).
    /// While the scan runs, orders that need no filesystem access are
    /// re-applied periodically ([`Self::live_sort_files`]) so advancing
    /// always walks the sorted sequence; the final `-o` ordering is
    /// applied once when the stream ends, keeping the current image
    /// anchored by path.
    fn drain_scan(&mut self) {
        let mut done = false;
        let mut added = false;
        // Bound per-frame work: a `files.pack` flood delivers thousands
        // of events at once and must not stall a frame for hundreds of ms.
        let mut budget = 2048usize;
        if let Some(rx) = &self.scan_rx {
            loop {
                if budget == 0 {
                    break;
                }
                match rx.try_recv() {
                    Ok(crate::fs_utils::ScanEvent::Found {
                        path: p,
                        bytes,
                        mtime_nanos,
                        ..
                    }) => {
                        budget -= 1;
                        self.scan_meta.insert(
                            p.clone(),
                            ScanMeta {
                                bytes,
                                mtime: mtime_nanos,
                            },
                        );
                        if self.files_seen.insert(p.clone()) {
                            self.files.push(p);
                            added = true;
                        }
                    }
                    Ok(crate::fs_utils::ScanEvent::Cached {
                        path: p, bytes, ..
                    }) => {
                        budget -= 1;
                        self.scan_meta.insert(
                            p.clone(),
                            ScanMeta {
                                bytes,
                                // files.pack records carry no mtime —
                                // `modified` sorts these as unknown until
                                // the final stat-based pass.
                                mtime: None,
                            },
                        );
                        if self.files_seen.insert(p.clone()) {
                            self.files.push(p);
                            added = true;
                        }
                    }
                    Ok(crate::fs_utils::ScanEvent::Error(e)) => {
                        budget -= 1;
                        eprintln!("scan: {e}")
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        done = true;
                        break;
                    }
                }
            }
        }
        if done {
            self.scan_rx = None;
            self.scan_done = true;
            // Final authoritative sort — again only the unprocessed
            // tail: the images at/before `current_index` are history
            // and must not renumber or reshuffle under the user.
            if self.live_sortable() {
                // Scan-event metadata gives the same keys `sort_files`
                // would stat for, without thousands of filesystem
                // round-trips on the UI thread.
                self.live_sort_files();
            } else if matches!(
                self.scan_order,
                crate::cli::SortOrder::Exif
                    | crate::cli::SortOrder::ExifAsc
                    | crate::cli::SortOrder::ExifDesc
            ) {
                // EXIF key extraction reads every file — backgrounded;
                // the tail keeps scan order until the result is spliced
                // in (see `ui`).
                let floor = (self.current_index + 1).min(self.files.len());
                let descending = self.scan_order == crate::cli::SortOrder::ExifDesc;
                self.exif_sort_job = Some(crate::cli::spawn_exif_sort(
                    self.files[floor..].to_vec(),
                    descending,
                ));
            } else {
                let floor = (self.current_index + 1).min(self.files.len());
                let mut tail = self.files.split_off(floor);
                crate::cli::sort_files(&mut tail, self.scan_order, self.scan_inverse);
                self.files.extend(tail);
            }
        } else if added
            && self.live_sortable()
            && self.last_live_sort.elapsed() >= LIVE_SORT_INTERVAL
        {
            self.live_sort_files();
            self.last_live_sort = std::time::Instant::now();
        }
    }

    /// Orders maintainable during the scan without extra filesystem I/O —
    /// every sort key already arrived with the scan event. `exif*` needs
    /// file reads and `randomize` is meaningless mid-stream (same
    /// exemption as `--serve`), so both keep the end-of-scan sort.
    fn live_sortable(&self) -> bool {
        use crate::cli::SortOrder as S;
        matches!(
            self.scan_order,
            S::Filename | S::Size | S::SizeAsc | S::SizeDesc | S::Modified
        )
    }

    /// Re-apply the `-o` order to the unprocessed tail of the file list
    /// (`current_index + 1..`) — the images at/before the cursor are
    /// history and stay frozen, so the user's position never renumbers
    /// and late-arriving large files always land *ahead* of them in the
    /// queue. Mirrors [`crate::cli::sort_files`] key semantics, sourced
    /// from scan-event metadata rather than fresh stats.
    fn live_sort_files(&mut self) {
        use crate::cli::SortOrder as S;
        let __t = std::time::Instant::now();
        let floor = (self.current_index + 1).min(self.files.len());
        let meta = &self.scan_meta;
        let tail = &mut self.files[floor..];
        match self.scan_order {
            S::Filename => tail.sort(),
            // None sorts first — same as `Option<SystemTime>` in
            // `sort_files` (unreadable/unknown-mtime files lead).
            S::Modified => tail.sort_by_cached_key(|p| meta.get(p).and_then(|m| m.mtime)),
            S::Size | S::SizeAsc => tail
                .sort_by_cached_key(|p| meta.get(p).map(|m| m.bytes).unwrap_or(0)),
            S::SizeDesc => tail.sort_by_cached_key(|p| {
                std::cmp::Reverse(meta.get(p).map(|m| m.bytes).unwrap_or(0))
            }),
            _ => {}
        }
        if self.scan_inverse && self.scan_order != S::Randomize {
            tail.reverse();
        }
        let __d = __t.elapsed();
        let __tail_len = tail.len();
        if __d > std::time::Duration::from_millis(100) {
            log::warn!(
                "slow ui section [live_sort_files] took {:?} (files={}, tail={})",
                __d,
                self.files.len(),
                __tail_len
            );
        }
    }

    fn conversion_summary(&self) -> String {
        if self.conversion_stats.files == 0 {
            "Total conversion savings: 0 B".to_string()
        } else {
            format_savings_summary(&self.conversion_stats)
        }
    }

    fn deletion_summary(&self) -> String {
        format_deletion_summary(self.deleted_files, self.total_deleted_bytes)
    }

    fn exit_summary(&self) -> String {
        format_overall_summary(
            &self.conversion_stats,
            self.deleted_files,
            self.total_deleted_bytes,
        )
    }

    fn print_exit_summary(&mut self) {
        if self.exit_summary_printed {
            return;
        }

        println!("{}", self.exit_summary());
        self.exit_summary_printed = true;
    }

    fn finalize_shutdown(&mut self, ctx: &egui::Context) {
        if self.embedded {
            self.exit_to_album = true;
            return;
        }
        self.print_exit_summary();
        self.close_sent = true;
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn current_path(&self) -> Option<&Path> {
        self.files.get(self.current_index).map(|p| p.as_path())
    }

    fn load_current_image(
        &mut self,
        _ctx: &egui::Context,
        render_state: Option<&RenderState>,
    ) -> Result<()> {
        let start = std::time::Instant::now();
        timed!("loader_update_in_load", 100, self.loader.update());
        let path = self
            .current_path()
            .ok_or_else(|| anyhow!("No images remaining"))?
            .to_path_buf();
        self.image_load_failed = false;

        if let Some(preloaded) = self.loader.get_from_cache(&path) {
            log::info!(
                "cache HIT {} total={:?} read={:?} decode={:?} resize={:?} texgen={:?}",
                path.display(),
                preloaded.load_duration,
                preloaded.read_duration,
                preloaded.decode_duration,
                preloaded.resize_duration,
                preloaded.texture_gen_duration
            );
            self.image_size = egui::Vec2::new(
                preloaded.image.width() as f32,
                preloaded.image.height() as f32,
            );
            self.current_file_size = Some(preloaded.file_size);
            self.rotation = 0;
            self.cur_orig_dims = (preloaded.orig_width, preloaded.orig_height);
            self.current_full = preloaded.full.clone();
            self.canvas.clear();

            let texture_start = std::time::Instant::now();

            // Free previous texture
            if let Some((id, _)) = self.texture.take() {
                if let Some(rs) = render_state {
                    rs.renderer.write().free_texture(&id);
                }
            }

            if let Some(texture) = preloaded.texture {
                if let Some(rs) = render_state {
                    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                    let id = rs.renderer.write().register_native_texture(
                        &rs.device,
                        &view,
                        wgpu::FilterMode::Linear,
                    );
                    self.texture = Some((id, texture));
                }
            }

            log::info!("texture upload took {:?}", texture_start.elapsed());

            self.image = Some(preloaded.image);
            self.status = format!(
                "Loaded {} ({}/{})",
                path.display(),
                self.current_index + 1,
                self.files.len()
            );
            self.loader.loading_active = false;
        } else {
            log::info!("cache MISS {}", path.display());
            // Not in cache, start loading if not already
            self.image = None;
            self.texture = None;
            self.current_file_size = None;
            self.current_full = None;
            if self.loader.is_failed(&path) {
                self.image_load_failed = true;
                self.status = format!(
                    "Failed to load {} ({}/{})",
                    path.display(),
                    self.current_index + 1,
                    self.files.len()
                );
            } else {
                self.status = format!(
                    "Loading {} ({}/{})",
                    path.display(),
                    self.current_index + 1,
                    self.files.len()
                );

                if !self.loader.loading_active {
                    self.loader.loading_active = true;
                }

                self.loader.load_image(path.clone());
            }
        }

        log::debug!("load_current_image took {:?}", start.elapsed());
        Ok(())
    }

    /// Saves plus queued trash/unlink jobs still in flight — shutdown
    /// and the Esc force-exit logic gate on this so a slow network-mount
    /// rename can't be killed mid-move.
    fn pending_background(&self) -> usize {
        self.saver.pending_saves.len()
            + self.deleter.as_ref().map(|d| d.pending.len()).unwrap_or(0)
    }

    fn request_shutdown(&mut self, ctx: &egui::Context) {
        self.finished = true;
        if self.pending_background() == 0 {
            self.finalize_shutdown(ctx);
        }
    }

    fn handle_keyboard(ctx: &egui::Context) -> KeyboardState {
        ctx.input(|input| KeyboardState {
            next_image: input.key_pressed(egui::Key::Space),
            prev_image: input.key_pressed(egui::Key::Backspace),
            save_selection: input.key_pressed(egui::Key::Enter),
            delete: input.key_pressed(egui::Key::Delete),
            escape: input.key_pressed(egui::Key::Escape),
            move_up: input.key_down(egui::Key::ArrowUp),
            move_down: input.key_down(egui::Key::ArrowDown),
            move_left: input.key_down(egui::Key::ArrowLeft),
            move_right: input.key_down(egui::Key::ArrowRight),
            preview: input.key_down(egui::Key::P),
            rotate_cw: input.key_pressed(egui::Key::R) && !input.modifiers.shift,
            rotate_ccw: input.key_pressed(egui::Key::R) && input.modifiers.shift,
            full_height: input.key_pressed(egui::Key::H),
            full_width: input.key_pressed(egui::Key::W),
            select_all: input.key_pressed(egui::Key::A),
            skip: input.key_pressed(egui::Key::S),
        })
    }

    fn advance(&mut self, ctx: &egui::Context, render_state: Option<&RenderState>) {
        self.advance_inner(ctx, render_state, false);
    }

    fn advance_inner(
        &mut self,
        ctx: &egui::Context,
        render_state: Option<&RenderState>,
        skip_resave: bool,
    ) {
        let start = std::time::Instant::now();
        if self.files.is_empty() {
            self.request_shutdown(ctx);
            return;
        }

        // Check if we need to resave the current image
        if self.resave && !skip_resave {
            if let Some(path) = self.current_path().map(Path::to_path_buf) {
                if path
                    .extension()
                    .is_some_and(|e| e.to_ascii_lowercase() != self.format.extension())
                {
                    {
                        let output_path = path.with_extension(self.format.extension());
                        let request = SaveRequest {
                            path: output_path.clone(),
                            original_path: path.clone(),
                            quality: self.quality,
                            format: self.format,
                            image: self.current_full.clone(),
                            rotation: self.rotation,
                            selections: Vec::new(),
                            thumb_w: self.image_size.x as u32,
                            thumb_h: self.image_size.y as u32,
            est_bytes: self.cur_orig_dims.0 as u64 * self.cur_orig_dims.1 as u64 * 4,
                        };

                        match self.saver.queue_save(request) {
                            Ok(_) => {
                                if let Some(p) = self.files.get_mut(self.current_index) {
                                    *p = output_path.clone();
                                }
                                // Keep a running scan from re-adding the
                                // output as a duplicate entry.
                                self.files_seen.insert(output_path.clone());
                                self.status = format!(
                                    "Converting {} to {}...",
                                    output_path.display(),
                                    self.format.extension().to_uppercase()
                                );
                            }
                            Err(err) => {
                                let msg = format!("Failed to queue save: {err:#}");
                                eprintln!("{}", msg);
                                self.status = msg;
                            }
                        }
                    }
                }
            }
        }

        // Cache current image before moving
        if let (Some(path), Some(image), Some((_id, texture)), full) = (
            self.current_path().map(Path::to_path_buf),
            self.image.clone(),
            self.texture.as_ref(),
            self.current_full.clone(),
        ) {
            // We need the ColorImage for the cache, but we only have the texture.
            // Re-generating ColorImage from DynamicImage is fast enough.
            // let color_image = to_color_image(&image);
            let texture = texture.clone();
            self.loader.push_history(
                PreloadedImage {
                    path,
                    image,
                    file_size: self.current_file_size.unwrap_or(0),
                    orig_width: self.cur_orig_dims.0,
                    orig_height: self.cur_orig_dims.1,
                    full,
                    color_image: None,
                    texture: Some(texture),
                    load_duration: std::time::Duration::default(),
                    read_duration: std::time::Duration::default(),
                    decode_duration: std::time::Duration::default(),
                    resize_duration: std::time::Duration::default(),
                    texture_gen_duration: std::time::Duration::default(),
                },
                self.rotation,
            );
        }

        if self.current_index + 1 >= self.files.len() {
            if self.scan_done {
                self.list_completed = true;
                self.status = "All images processed".into();
            } else {
                self.status = "Waiting for directory scan…".into();
            }
            return;
        }

        self.current_index += 1;
        if let Err(err) = self.load_current_image(ctx, render_state) {
            self.status = format!("{err:#}");
        }
        log::debug!("advance took {:?}", start.elapsed());
    }

    fn go_back(&mut self, ctx: &egui::Context, render_state: Option<&RenderState>) {
        if self.files.is_empty() {
            return;
        }

        // Try to pop from history first
        if let Some((entry, hist_rotation)) = self.loader.pop_history() {
            // Check if this entry matches the previous index
            let prev_index = if self.current_index == 0 {
                self.files.len() - 1
            } else {
                self.current_index - 1
            };

            if entry.path == self.files[prev_index] {
                log::info!("history HIT {}", entry.path.display());
                self.current_index = prev_index;
                self.image_load_failed = false;
                self.current_file_size = Some(entry.file_size);
                self.rotation = hist_rotation;
                self.cur_orig_dims = (entry.orig_width, entry.orig_height);
                self.current_full = entry.full.clone();
                self.image_size =
                    egui::Vec2::new(entry.image.width() as f32, entry.image.height() as f32);
                self.canvas.clear();

                // Free previous texture
                if let Some((id, _)) = self.texture.take() {
                    if let Some(rs) = render_state {
                        rs.renderer.write().free_texture(&id);
                    }
                }

                if let Some(texture) = entry.texture {
                    if let Some(rs) = render_state {
                        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                        let id = rs.renderer.write().register_native_texture(
                            &rs.device,
                            &view,
                            wgpu::FilterMode::Linear,
                        );
                        self.texture = Some((id, texture));
                    }
                }

                self.image = Some(entry.image);
                self.status = format!(
                    "Loaded {} ({}/{})",
                    self.files[prev_index].display(),
                    self.current_index + 1,
                    self.files.len()
                );
                return;
            } else {
                // History mismatch (maybe file list changed?), discard and fall through
            }
        }

        // Fallback if not in history
        if self.current_index == 0 {
            self.current_index = self.files.len() - 1;
        } else {
            self.current_index -= 1;
        }
        if let Err(err) = self.load_current_image(ctx, render_state) {
            self.status = format!("{err:#}");
        }
    }

    fn delete_current(&mut self, ctx: &egui::Context, render_state: Option<&RenderState>) {
        let Some(path) = self.current_path().map(Path::to_path_buf) else {
            self.status = "No image selected".into();
            return;
        };

        if self.dry_run {
            if self.force_delete {
                println!("Dry run: would unlink {}", path.display());
            } else {
                println!("Dry run: would move {} to {}", path.display(), TRASH_DIR);
            }
            self.status = format!("Dry run: skipped deleting {}", path.display());
            timed!("advance", 100, self.advance(ctx, render_state));
            return;
        }

        // The actual deletion (stat, trash mkdir, rename/unlink, preview
        // purge) runs on the background deleter pool — on network mounts
        // each of those syscalls can take milliseconds to seconds, and
        // the UI must not block on them. Statistics/verbose output happen
        // when the completion is polled in `ui`. The entry leaves the
        // list immediately so the user can keep working.
        self.deleter
            .get_or_insert_with(|| crate::album::deleter::Deleter::new(4, self.force_delete))
            .queue(path.clone());

        self.status = if self.force_delete {
            format!("Deleting {} in background...", path.display())
        } else {
            format!("Moving {} to {} in background...", path.display(), TRASH_DIR)
        };
        self.canvas.clear();
        self.loader.cache.remove(&path);
        self.files.remove(self.current_index);
        if self.files.is_empty() {
            if self.scan_done {
                self.list_completed = true;
                self.status = "No images remaining".into();
            } else {
                self.status = "Waiting for directory scan…".into();
            }
            return;
        }
        if self.current_index >= self.files.len() {
            if self.scan_done {
                self.list_completed = true;
                self.status = "All images processed".into();
                return;
            }
            self.current_index = self.files.len() - 1;
        }
        if let Err(err) = self.load_current_image(ctx, render_state) {
            self.status = format!("{err:#}");
        }
    }

    fn crop_selections(&mut self, ctx: &egui::Context, render_state: Option<&RenderState>) -> bool {
        if self.image.is_none() {
            self.status = "Image not loaded".into();
            return false;
        }
        let Some(path) = self.current_path().map(Path::to_path_buf) else {
            self.status = "No image selected".into();
            return false;
        };

        // Selections live in displayed-thumbnail pixels; the saver scales
        // them up to the re-decoded full-resolution image. Anything that
        // crops to nothing even on the thumbnail is rejected here already.
        let selections: Vec<(u32, u32, u32, u32)> = self
            .canvas
            .selections
            .iter()
            .filter_map(|s| s.to_u32_bounds())
            .filter(|&(_, _, w, h)| w > 0 && h > 0)
            .collect();
        if !self.canvas.selections.is_empty() && selections.is_empty() {
            self.status = "Selections too small".into();
            return false;
        }

        let output_path = path.with_extension(self.format.extension());

        // Send to background saver — it re-decodes the original file at
        // full resolution and applies rotation + crops there.
        let request = SaveRequest {
            path: output_path.clone(),
            original_path: path.clone(),
            quality: self.quality,
            format: self.format,
            image: self.current_full.clone(),
            rotation: self.rotation,
            selections,
            thumb_w: self.image_size.x as u32,
            thumb_h: self.image_size.y as u32,
            est_bytes: self.cur_orig_dims.0 as u64 * self.cur_orig_dims.1 as u64 * 4,
        };

        if let Err(err) = self.saver.queue_save(request) {
            let msg = format!("Failed to queue save: {err:#}");
            eprintln!("{}", msg);
            self.status = msg;
            return false;
        }

        // Update the file list to point to the new file
        if let Some(p) = self.files.get_mut(self.current_index) {
            *p = output_path.clone();
        }
        // Keep a running scan from re-adding the output as a duplicate.
        self.files_seen.insert(output_path.clone());

        // Skip to next image immediately
        self.advance(ctx, render_state);

        self.status = format!("Saving {} in background...", output_path.display());
        true
    }

    fn rotate_current_image(
        &mut self,
        _ctx: &egui::Context,
        render_state: Option<&RenderState>,
        cw: bool,
    ) {
        if let Some(image) = &self.image {
            let start = std::time::Instant::now();
            let new_image = if cw {
                image.rotate90()
            } else {
                image.rotate270()
            };
            // Display rotates instantly on the small thumbnail; the same
            // rotation is re-applied to the full-resolution decode at save
            // time. Tracked per image and carried through the history.
            self.rotation = (self.rotation + if cw { 1 } else { 3 }) % 4;

            self.image_size = egui::Vec2::new(new_image.width() as f32, new_image.height() as f32);

            // Free previous texture
            if let Some((id, _)) = self.texture.take() {
                if let Some(rs) = render_state {
                    rs.renderer.write().free_texture(&id);
                }
            }

            // Create new texture
            if let Some(rs) = render_state {
                let rgba = new_image.to_rgba8();
                let width = rgba.width();
                let height = rgba.height();

                let texture_size = wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                };

                let texture = rs.device.create_texture(&wgpu::TextureDescriptor {
                    size: texture_size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    label: Some("rotated_image_texture"),
                    view_formats: &[],
                });

                rs.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &rgba,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(4 * width),
                        rows_per_image: Some(height),
                    },
                    texture_size,
                );

                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                let id = rs.renderer.write().register_native_texture(
                    &rs.device,
                    &view,
                    wgpu::FilterMode::Linear,
                );
                self.texture = Some((id, texture));
            }

            self.image = Some(new_image);
            self.canvas.clear(); // Clear selections as they are now invalid

            log::info!("rotation took {:?}", start.elapsed());
        }
    }

    /// Dispatch one JSON-RPC request. Commands mirror the keyboard
    /// actions; `select` takes normalized (0..1) image coordinates.
    fn rpc_dispatch(
        &mut self,
        method: &str,
        params: &serde_json::Value,
        ctx: &egui::Context,
        render_state: Option<&RenderState>,
    ) -> std::result::Result<serde_json::Value, String> {
        use serde_json::json;
        let num = |k: &str| params.get(k).and_then(|v| v.as_f64());
        match method {
            "ping" => Ok(json!({"pong": true})),
            "status" => Ok(json!({
                "index": self.current_index,
                "total": self.files.len(),
                "path": self.current_path(),
                "image_loaded": self.image.is_some(),
                "pending_saves": self.saver.pending_saves.len(),
                "status": self.status,
            })),
            "next" => {
                self.advance(ctx, render_state);
                Ok(json!({"ok": true}))
            }
            "back" => {
                timed!("go_back", 100, self.go_back(ctx, render_state));
                Ok(json!({"ok": true}))
            }
            "skip" => {
                self.advance_inner(ctx, render_state, true);
                Ok(json!({"ok": true}))
            }
            "save" => Ok(json!({"saved": self.crop_selections(ctx, render_state)})),
            "rotate" => {
                let cw = params.get("dir").and_then(|v| v.as_str()) != Some("ccw");
                self.rotate_current_image(ctx, render_state, cw);
                Ok(json!({"ok": true}))
            }
            "select" => {
                let (Some(x), Some(y), Some(w), Some(h)) =
                    (num("x"), num("y"), num("w"), num("h"))
                else {
                    return Err("select needs x,y,w,h (normalized 0..1)".into());
                };
                let (iw, ih) = (self.image_size.x, self.image_size.y);
                if iw <= 0.0 || ih <= 0.0 {
                    return Err("no image loaded".into());
                }
                let rect = egui::Rect::from_min_max(
                    egui::pos2((x * iw as f64) as f32, (y * ih as f64) as f32),
                    egui::pos2(((x + w) * iw as f64) as f32, ((y + h) * ih as f64) as f32),
                );
                if params.get("append").and_then(|v| v.as_bool()).unwrap_or(false) {
                    // keep existing selections
                } else {
                    self.canvas.selections.clear();
                }
                self.canvas.selections.push(crate::selection::Selection { rect });
                Ok(json!({"ok": true, "selections": self.canvas.selections.len()}))
            }
            "select_all" => {
                self.canvas.selections.push(crate::selection::Selection {
                    rect: egui::Rect::from_min_size(egui::pos2(0.0, 0.0), self.image_size),
                });
                Ok(json!({"ok": true}))
            }
            "clear" => {
                self.canvas.clear();
                Ok(json!({"ok": true}))
            }
            "delete" => {
                timed!("delete_current", 100, self.delete_current(ctx, render_state));
                Ok(json!({"ok": true}))
            }
            "quit" => {
                self.request_shutdown(ctx);
                Ok(json!({"ok": true}))
            }
            _ => Err(format!("unknown method {method}")),
        }
    }

    /// Render the preview. Selections live in display-thumbnail pixels.
    /// Fast path: crop the thumbnail immediately so the preview is
    /// instant. If the on-demand full-resolution decode is already
    /// available, crop that instead (coordinates scaled up) and cap the
    /// result at a sane texture size; the caller re-invokes this once
    /// the full decode lands while the preview is still open.
    fn generate_preview(&mut self, ctx: &egui::Context) {
        let Some(image) = self.image.clone() else {
            return;
        };

        let bounds: Vec<(u32, u32, u32, u32)> = self
            .canvas
            .selections
            .iter()
            .filter_map(|s| s.to_u32_bounds())
            .filter(|&(_, _, w, h)| w > 0 && h > 0)
            .collect();
        if bounds.is_empty() {
            return;
        }

        let full = self.current_full.clone();
        let from_full = full.is_some();
        self.preview_job += 1;
        let gen = self.preview_job;
        let (tx, rx) = std::sync::mpsc::channel();
        self.preview_rx = Some(rx);
        let _ = ctx;
        crate::fs_utils::spawn_background(move || {
            let final_image = if let Some(full) = full {
                let (tw, th) = (image.width() as f64, image.height() as f64);
                let (fw, fh) = (full.width() as f64, full.height() as f64);
                if tw <= 0.0 || th <= 0.0 {
                    return;
                }
                let crops: Vec<DynamicImage> = bounds
                    .iter()
                    .map(|&(x, y, w, h)| {
                        let rx = ((x as f64 * fw / tw) as u32).min(full.width().saturating_sub(1));
                        let ry = ((y as f64 * fh / th) as u32).min(full.height().saturating_sub(1));
                        let rw = ((w as f64 * fw / tw).round() as u32)
                            .min(full.width() - rx)
                            .max(1);
                        let rh = ((h as f64 * fh / th).round() as u32)
                            .min(full.height() - ry)
                            .max(1);
                        full.crop_imm(rx, ry, rw, rh)
                    })
                    .collect();
                let mut crops = crops;
                let combined = if crops.len() == 1 {
                    crops.remove(0)
                } else {
                    combine_crops(crops)
                };
                // Full-res crops can be enormous — cap the texture at a
                // screen-friendly size; the saved output is unaffected.
                resize_to_fit(combined, 2048, 2048)
            } else {
                let crops: Vec<DynamicImage> = bounds
                    .iter()
                    .map(|&(x, y, w, h)| image.crop_imm(x, y, w, h))
                    .collect();
                if crops.len() == 1 {
                    crops[0].clone()
                } else {
                    combine_crops(crops)
                }
            };
            let color_image = to_color_image(&final_image);
            let _ = tx.send((gen, color_image, from_full));
        });
        log::debug!(
            "preview job {} spawned from {}",
            gen,
            if from_full { "full-res" } else { "thumbnail" }
        );
    }
}

impl App for ImageCropperApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut Frame) {
        // Window close (X / Alt+F4) takes the ESC path in `ui`: veto the
        // immediate close so queued saves/deletes can drain on the
        // "remaining" screen instead of dying with the window. Runs in
        // `logic` so it also applies while the window is hidden. Our own
        // `ViewportCommand::Close` surfaces as `close_requested` too —
        // never veto that or shutdown deadlocks on a black screen.
        if !self.close_sent && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut Frame) {
        // Page-fault accounting: if a slow ui() frame faults heavily, the
        // kernel was reclaiming memory (swap pressure) and the time is
        // distributed across thousands of faults — no single instrumented
        // section trips its threshold. Zero faults means real CPU work in
        // un-instrumented code.
        fn majflt() -> u64 {
            std::fs::read_to_string("/proc/self/stat")
                .ok()
                .and_then(|s| s.rsplit_once(')').map(|(_, t)| t.to_string()))
                .and_then(|t| t.split_whitespace().nth(9).map(str::to_string))
                .and_then(|v| v.parse().ok())
                .unwrap_or(0)
        }
        struct UiTimer(std::time::Instant, u64);
        impl Drop for UiTimer {
            fn drop(&mut self) {
                let dur = self.0.elapsed();
                if dur > std::time::Duration::from_millis(200) {
                    let faults = majflt().saturating_sub(self.1);
                    log::warn!(
                        "ui() body itself took {:?} — stall is INSIDE ui thread work (major_page_faults={})",
                        dur,
                        faults
                    );
                }
            }
        }
        let _ui_timer = UiTimer(std::time::Instant::now(), majflt());
        let mut __ck = UiCkpt::new();
        let ctx = &ui.ctx().clone();
        let render_state = frame.wgpu_render_state();
        let close_requested = ctx.input(|i| i.viewport().close_requested());

        // Frame-gap instrumentation: the 200ms repaint timer keeps the
        // UI ticking, so gaps far beyond that are real stalls.
        let now = std::time::Instant::now();
        if let Some(last) = self.last_frame {
            let gap = now - last;
            if gap > std::time::Duration::from_millis(500) {
                log::warn!(
                    "ui frame stall {:?} (idx={}, full={}, pending_saves={})",
                    gap,
                    self.current_index,
                    self.current_full.is_some(),
                    self.saver.pending_saves.len()
                );
            }
        }
        self.last_frame = Some(now);

        timed!("loader_update_drain", 100, self.loader.update());

        __ck.mark("pre-preview-drain");
        // Preview results from the background crop/resize worker —
        // only the texture upload happens here.
        if let Some(rx) = &self.preview_rx {
            let mut got = Vec::new();
            while let Ok(r) = rx.try_recv() {
                got.push(r);
            }
            for (gen, color, from_full) in got {
                // Stale generations are dropped: the user re-triggered
                // the preview (or moved on) since they were queued.
                if gen == self.preview_job {
                    self.preview_from_full = from_full;
                    self.preview_texture = Some(ctx.load_texture(
                        "preview-texture",
                        color,
                        egui::TextureOptions::LINEAR,
                    ));
                }
            }
        }

        __ck.mark("preview-drained");
        // Full-resolution pickup for the current image. Pixels are
        // fetched ONLY on demand (preview open — the saver decodes the
        // file itself when nothing is cached): a thumbnail-only cache
        // entry displays instantly, and not pre-fetching halves the
        // per-image GPU decode load, which is what keeps the desktop
        // compositor responsive while decodes stream in the background.
        if self.current_full.is_none() {
            if let Some(path) = self.current_path().map(Path::to_path_buf) {
                if let Some(full) = self.loader.full_for(&path) {
                    self.current_full = Some(full);
                }
            }
        }

        __ck.mark("fullres-pickup");
        // Point the decode workers at the real screen size once — the
        // monitor resolution is only known after the first frame.
        if !self.dims_reported {
            if let Some(ms) = ctx.input(|i| i.viewport().monitor_size) {
                self.loader
                    .set_target_dims(ms.x.max(1.0) as u32, ms.y.max(1.0) as u32);
                self.dims_reported = true;
            }
        }

        __ck.mark("dims-reported");
        // Stream in directory-scan results; the first arrival kicks off
        // the initial image load (creation may have found an empty list).
        let had_files = !self.files.is_empty();
        if !self.is_exiting {
            timed!("drain_scan", 150, self.drain_scan());
        }
        if !self.scan_done {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
        // Keep polling so a Ctrl-C is noticed even while idle.
        ctx.request_repaint_after(std::time::Duration::from_millis(200));
        if !self.is_exiting && !had_files && !self.files.is_empty() {
            let _ = timed!("load_current_image_initial", 150, self.load_current_image(ctx, render_state));
        }

        __ck.mark("scan-drained");
        // Preload the fast-load window — skip outputs whose save is still
        // in flight: the path is already in `files` but doesn't exist on
        // disk until the saver renames it into place. The window is
        // re-evaluated every frame against the *current* file order, so a
        // re-sort splice simply re-points the requests at the new tail;
        // cached copies are keyed by path and survive any reordering.
        // Not gated on `self.image.is_some()`: during a cache-miss wait
        // the current image IS `None` — and that is exactly when the
        // priority reorder matters most, because the file the user is
        // staring at must jump the decode queue.
        if !self.is_exiting && !self.files.is_empty() {
            let start = self.current_index + 1;
            let end = (start + self.preload).min(self.files.len());
            timed!("preload_window_loop", 100, {
            for i in start..end {
                if let Some(path) = self.files.get(i) {
                    if !self.saver.is_pending(path) {
                        self.loader.load_image(path.clone());
                    }
                }
            }
            });
            // Re-order the decode queue to the current window — the
            // current image first (a cache miss there is what the user
            // is staring at), then the window in list order. A scan-time
            // re-sort reaches the workers within one frame this way;
            // with a plain FIFO the stale scan-order entries would
            // head-of-line block the reordered files for good.
            let mut priority: Vec<PathBuf> = Vec::with_capacity(end - start + 1);
            if let Some(cur) = self.current_path() {
                priority.push(cur.to_path_buf());
            }
            priority.extend(self.files[start..end].iter().cloned());
            timed!("prioritize", 100, self.loader.prioritize(&priority));
            // Evict cached copies that fell out of the window — skipped
            // entries (deleted files, re-sorted tails) would otherwise pile
            // up for the whole session. Grace margin of one extra window:
            // while the scan is still reshuffling the tail, entries
            // hovering near the window edge would otherwise be evicted
            // and re-decoded over and over.
            let grace_end = (start + self.preload * 2).min(self.files.len());
            let cache_budget = self.cache_mb.saturating_mul(1024 * 1024);
            // The keep-set must include the CURRENT image: its decode
            // completes into the cache while it is outside the preload
            // window (which starts at current+1), so evicting from
            // `start` would drop it in the very frame it arrives —
            // before the pickup below ever runs — and the re-requested
            // decode would be evicted again, forever ("endless loading"
            // at full decode load). This bit hard on slow storage where
            // decodes take seconds.
            let evict_start = self.current_index.min(grace_end);
            timed!("evict_outside", 100, self.loader
                .evict_outside(&self.files[evict_start..grace_end], cache_budget));
        }

        __ck.mark("preload-window-done");
        // Background EXIF tail sort — splice when it lands. Paths that
        // left the tail meanwhile (advances/deletes) are filtered out,
        // so the frozen past stays untouched.
        if let Some(rx) = self.exif_sort_job.take() {
            match rx.try_recv() {
                Ok(sorted) => {
                    let floor = (self.current_index + 1).min(self.files.len());
                    let tail_set: std::collections::HashSet<&PathBuf> =
                        self.files[floor..].iter().collect();
                    let ordered: Vec<PathBuf> =
                        sorted.into_iter().filter(|p| tail_set.contains(p)).collect();
                    // Scan is done and only the frozen prefix ever gets
                    // path-swapped, so `ordered` covers exactly the
                    // current tail.
                    debug_assert_eq!(ordered.len(), self.files.len() - floor);
                    for (i, p) in ordered.into_iter().enumerate() {
                        self.files[floor + i] = p;
                    }
                    if self.scan_inverse {
                        self.files[floor..].reverse();
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => self.exif_sort_job = Some(rx),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
            }
        }

        __ck.mark("exif-splice-done");
        // Check for deletion completions — statistics and verbose output
        // land here since the actual trash/unlink runs on the pool.
        if let Some(deleter) = self.deleter.as_mut() {
            for result in deleter.poll() {
                match result.result {
                    Ok(bytes) => {
                        self.deleted_files += 1;
                        self.total_deleted_bytes =
                            self.total_deleted_bytes.saturating_add(bytes);
                        if self.verbose {
                            let msg = format!(
                                "Deleted {} ({})",
                                result.path.display(),
                                format_size(bytes)
                            );
                            println!("{}", msg);
                            self.status = msg;
                        }
                    }
                    Err(err) => {
                        let msg =
                            format!("Failed to delete {}: {err:#}", result.path.display());
                        eprintln!("{}", msg);
                        self.status = msg;
                    }
                }
            }
        }

        __ck.mark("deletions-done");
        // Check for save completions
        for (path, result, sizes) in timed!("saver_check_completions", 100, self.saver.check_completions()) {
            match result {
                Err(err) => {
                    let msg = format!("Error saving {}: {err:#}", path.display());
                    eprintln!("{}", msg);
                    self.status = msg;
                }
                Ok(()) => {
                    if let Some((original, new)) = sizes {
                        self.conversion_stats.record(original, new);
                        // Feed the live sort a size for the output path —
                        // mtime stays unknown until the final stat pass.
                        self.scan_meta.insert(
                            path.clone(),
                            ScanMeta {
                                bytes: new,
                                mtime: None,
                            },
                        );
                    }
                    // The output now exists — any earlier load attempt
                    // (e.g. navigating back mid-save) may have failed.
                    self.loader.clear_failed(&path);
                    if self.image.is_none()
                        && self.current_path() == Some(path.as_path())
                    {
                        let _ = self.load_current_image(ctx, render_state);
                    }

                    if self.verbose {
                        if let Some((original, new)) = sizes {
                            // Avoid division by zero
                            let pct = if original == 0 {
                                0.0
                            } else {
                                (new as f64) / (original as f64) * 100.0
                            };
                            let msg = format!(
                                "Saved {} — original: {}, new: {} ({:.1}% of original)",
                                path.display(),
                                format_size(original),
                                format_size(new),
                                pct
                            );
                            // Update UI status and also print to stdout so CLI users see it
                            log::info!("{}", msg);
                            println!("{}", msg);
                            self.status = msg;
                        } else {
                            // No size info available — fall back to a generic saved message
                            let msg = format!("Saved {}", path.display());
                            log::info!("{}", msg);
                            println!("{}", msg);
                            self.status = msg;
                        }
                    }
                }
            }
        }

        __ck.mark("saves-done");
        if self.exit_attempt_count > 0 && self.pending_background() == 0 {
            self.request_shutdown(ctx);
            return;
        }

        __ck.mark("shutdown-check");
        // If image is not loaded, check if it arrived in cache — or if
        // the load failed, surface the error once instead of sitting on
        // "Loading…" forever.
        if self.image.is_none() {
            if let Some(path) = self.current_path().map(Path::to_path_buf) {
                if self.loader.cache.contains_key(&path) {
                    let _ = self.load_current_image(ctx, render_state);
                } else if self.loader.is_failed(&path) && !self.image_load_failed {
                    self.image_load_failed = true;
                    self.status = format!(
                        "Failed to load {} ({}/{})",
                        path.display(),
                        self.current_index + 1,
                        self.files.len()
                    );
                }
            }
        }

        __ck.mark("load-pickup-done");
        // Auto-skip unloadable images: once the failure is known, move on
        // immediately instead of parking on the error screen. At most one
        // image per frame — a run of already-failed entries (preloads
        // record failures early) advances once per frame, so the UI stays
        // responsive even over a directory of thousands of bad files.
        // `skip_resave` mirrors the manual skip key: there is no decoded
        // image to resave anyway.
        if self.skip_unloadable
            && self.image_load_failed
            && !self.is_exiting
            && !self.list_completed
        {
            if let Some(path) = self.current_path() {
                if self.verbose {
                    log::info!("skipping unloadable {}", path.display());
                println!("Skipping unloadable {}", path.display());
                }
                self.image_load_failed = false;
                self.advance_inner(ctx, render_state, true);
            }
        }

        if self.finished || crate::fs_utils::sigint_received() {
            self.is_exiting = true;
        }
        if self.is_exiting {
            // Decode work is useless once exiting — kill the loader so
            // workers stop pulling new files instead of churning through
            // the whole preload queue while saves drain. Pending saves
            // and deletes don't need it (the saver re-reads sources).
            self.loader.begin_shutdown();
        }

        if self.is_exiting {
            if self.pending_background() == 0 {
                self.finalize_shutdown(ctx);
            } else {
                if !self.windowed_mode_set {
                    ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
                    ctx.send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(400.0, 200.0)));
                    self.windowed_mode_set = true;
                }
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.heading(format!(
                                "Finishing background tasks... ({} remaining)",
                                self.pending_background()
                            ));
                            ui.add_space(8.0);
                            ui.label(self.conversion_summary());
                            ui.label(self.deletion_summary());
                        });
                    });
                });
                ctx.request_repaint();
            }
            return;
        }

        if self.files.is_empty() {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.vertical_centered(|ui| {
                        if self.scan_done {
                            ui.heading("No images found");
                            ui.add_space(10.0);
                            if ui.button("Quit").clicked() {
                                self.finished = true;
                            }
                        } else {
                            ui.heading("Scanning for images…");
                        }
                    });
                });
            });
            if close_requested {
                self.finished = true;
            }
            return;
        }

        if self.list_completed {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.vertical_centered(|ui| {
                        ui.heading("All images processed!");
                        if self.pending_background() > 0 {
                            ui.add_space(10.0);
                            ui.label(format!(
                                "Processing {} images...",
                                self.pending_background()
                            ));
                        }
                        ui.add_space(10.0);
                        ui.label(self.conversion_summary());
                        ui.label(self.deletion_summary());
                        ui.add_space(20.0);
                        if ui.button("Start Over").clicked() {
                            self.list_completed = false;
                            self.current_index = 0;
                            if let Err(err) = self.load_current_image(ctx, render_state) {
                                self.status = format!("{err:#}");
                            }
                        }
                        ui.add_space(10.0);
                        if ui.button("Quit").clicked() || close_requested {
                            self.finished = true;
                        }
                    });
                });
            });
            return;
        }

        __ck.mark("auto-skip-done");
        let keys = Self::handle_keyboard(ctx);

        if keys.escape || close_requested {
            if !self.canvas.selections.is_empty() {
                self.canvas.clear();
                self.status = "Selection cleared".into();
                self.exit_attempt_count = 0;
            } else {
                if self.pending_background() == 0 {
                    self.request_shutdown(ctx);
                    return;
                } else {
                    self.exit_attempt_count += 1;
                    let remaining = 3usize.saturating_sub(self.exit_attempt_count);
                    if remaining == 0 {
                        self.request_shutdown(ctx);
                        return;
                    } else {
                        self.status = format!(
                            "Saving in progress! Press ESC {} more times to force exit.",
                            remaining
                        );
                    }
                }
            }
        }

        __ck.mark("keys-read");
        if keys.save_selection {
            self.exit_attempt_count = 0;
            if timed!("crop_selections", 150, self.crop_selections(ctx, render_state)) {
                // crop_selections now advances automatically
                self.canvas.clear();
            }
        }

        if keys.next_image {
            self.exit_attempt_count = 0;
            self.advance(ctx, render_state);
        }

        if keys.skip {
            self.exit_attempt_count = 0;
            if let Some(path) = self.current_path() {
                self.status = format!("Skipped {}", path.display());
            }
            self.advance_inner(ctx, render_state, true);
        }

        if keys.select_all {
            self.canvas.selections.push(crate::selection::Selection {
                rect: egui::Rect::from_min_size(egui::pos2(0.0, 0.0), self.image_size),
            });
            self.status = "Selected entire image".into();
        }

        if keys.full_height {
            if let Some(sel) = self.canvas.selections.last_mut() {
                sel.rect.min.y = 0.0;
                sel.rect.max.y = self.image_size.y;
                self.status = "Selection expanded to full height".into();
            }
        }

        if keys.full_width {
            if let Some(sel) = self.canvas.selections.last_mut() {
                sel.rect.min.x = 0.0;
                sel.rect.max.x = self.image_size.x;
                self.status = "Selection expanded to full width".into();
            }
        }

        if keys.prev_image {
            self.exit_attempt_count = 0;
            self.go_back(ctx, render_state);
        }

        if keys.delete {
            self.exit_attempt_count = 0;
            self.delete_current(ctx, render_state);
        }

        if keys.rotate_cw {
            self.rotate_current_image(ctx, render_state, true);
        }

        if keys.rotate_ccw {
            self.rotate_current_image(ctx, render_state, false);
        }

        self.canvas.handle_arrow_movement(&keys, self.image_size);

        // JSON-RPC control channel: drain requests, dispatch on the UI
        // thread (they need ctx/render_state), then notify subscribers
        // when the current image changed.
        __ck.mark("keys-processed");
        if let Some(rpc) = &self.rpc {
            let mut pending = Vec::new();
            while let Ok(req) = rpc.inbox.try_recv() {
                pending.push(req);
            }
            for req in pending {
                let result = self.rpc_dispatch(&req.method, &req.params, ctx, render_state);
                let resp = match result {
                    Ok(v) => serde_json::json!({"jsonrpc":"2.0","id":req.id,"result":v}),
                    Err(m) => serde_json::json!({"jsonrpc":"2.0","id":req.id,
                        "error":{"code":-32603,"message":m}}),
                };
                let _ = req.reply.send(format!("{}\n", resp));
            }
        }
        if let Some(rpc) = &self.rpc {
            let cur = self.current_path().map(Path::to_path_buf);
            if cur != self.rpc_last_path {
                self.rpc_last_path = cur.clone();
                if let Some(p) = cur {
                    rpc.notify(
                        "image/changed",
                        serde_json::json!({
                            "index": self.current_index,
                            "total": self.files.len(),
                            "path": p,
                        }),
                    );
                }
            }
        }

        __ck.mark("rpc-done-pre-render");
        egui::CentralPanel::default().show(ui, |ui| {
            let (response, painter) =
                ui.allocate_painter(ui.available_size(), egui::Sense::hover());
            painter.rect_filled(response.rect, 0.0, Color32::BLACK);

            let draw_text_with_bg = |pos: egui::Pos2, align: egui::Align2, text: String, font: egui::FontId, color: Color32| {
                let galley = ctx.fonts_mut(|fonts| fonts.layout_no_wrap(text, font, color));
                let rect = align.anchor_size(pos, galley.size());
                painter.rect_filled(rect.expand(4.0), 4.0, Color32::from_black_alpha(178));
                painter.galley(rect.min, galley, Color32::WHITE);
            };

            if keys.preview && !self.canvas.selections.is_empty() {
                // Preview is open: this is the moment full-res pixels
                // are actually wanted — kick the on-demand decode.
                if self.current_full.is_none() {
                    if let Some(path) = self.current_path().map(Path::to_path_buf) {
                        self.loader.ensure_full(&path);
                    }
                }
                // Upgrade a thumbnail-based preview once the full-res
                // decode lands — but only while the preview is still
                // open, per the fast-first-then-refine contract.
                let wants_upgrade = self.preview_texture.is_some()
                    && !self.preview_from_full
                    && self.current_full.is_some();
                if self.preview_texture.is_none() || wants_upgrade {
                    timed!("generate_preview_spawn", 100, self.generate_preview(ctx));
                }

                if let Some(texture) = &self.preview_texture {
                    let metrics = ImageMetrics::new(response.rect, texture.size_vec2());
                    painter.image(
                        texture.id(),
                        metrics.image_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );

                    draw_text_with_bg(
                        response.rect.left_top() + egui::vec2(10.0, 10.0),
                        egui::Align2::LEFT_TOP,
                        "PREVIEW MODE".to_string(),
                        egui::FontId::proportional(20.0),
                        Color32::YELLOW,
                    );

                    // Still waiting on the full-res decode — show a
                    // spinner over the thumbnail-quality preview.
                    let full_pending = !self.preview_from_full
                        && self.current_full.is_none()
                        && self
                            .current_path()
                            .is_some_and(|p| !self.loader.full_failed(p));
                    if full_pending {
                        let center = response.rect.center();
                        ui.ctx().request_repaint();
                        let side = 48.0_f32;
                        egui::Spinner::new()
                            .size(side)
                            .color(Color32::WHITE)
                            .paint_at(
                                ui,
                                egui::Rect::from_center_size(center, egui::vec2(side, side)),
                            );
                    }
                }
            } else {
                self.preview_texture = None;
                self.preview_from_full = false;
                self.preview_rx = None;

                if let Some((id, _)) = &self.texture {
                    let metrics = ImageMetrics::new(response.rect, self.image_size);
                    painter.image(
                        *id,
                        metrics.image_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );

                    let image_response = ui.interact(
                        response.rect,
                        ui.scope_id().with("image_drag_area"),
                        egui::Sense::click_and_drag(),
                    );
                    self.canvas.handle_pointer(&image_response, &metrics, self.image_size, ctx);
                    self.canvas.draw(ui, &painter, &metrics, self.image_size);
                } else {
                    let failed = self
                        .current_path()
                        .map(|p| self.loader.is_failed(p))
                        .unwrap_or(false);
                    painter.text(
                        response.rect.center(),
                        egui::Align2::CENTER_CENTER,
                        if failed {
                            "Failed to load"
                        } else {
                            "Loading..."
                        },
                        egui::FontId::proportional(24.0),
                        if failed {
                            Color32::LIGHT_RED
                        } else {
                            Color32::WHITE
                        },
                    );
                }
            }

            // Draw spinner if saving
            if !self.saver.pending_saves.is_empty() {
                let text = if self.saver.pending_saves.len() <= 3 {
                    let names: Vec<_> = self.saver.pending_saves.iter()
                        .filter_map(|p| p.file_name().map(|s| s.to_string_lossy()))
                        .collect();
                    format!("Saving: {}", names.join(", "))
                } else {
                    format!("Saving {} images...", self.saver.pending_saves.len())
                };

                draw_text_with_bg(
                    response.rect.right_bottom() + egui::vec2(-12.0, -40.0),
                    egui::Align2::RIGHT_BOTTOM,
                    text,
                    egui::FontId::proportional(16.0),
                    Color32::YELLOW,
                );
            }

            draw_text_with_bg(
                response.rect.left_bottom() + egui::vec2(12.0, -12.0),
                egui::Align2::LEFT_BOTTOM,
                self.status.clone(),
                egui::FontId::monospace(16.0),
                Color32::WHITE,
            );

            draw_text_with_bg(
                response.rect.right_bottom() + egui::vec2(-12.0, -12.0),
                egui::Align2::RIGHT_BOTTOM,
                "Enter: Save | Space: Next | S: Skip | Backspace: Prev | Delete: Trash | R: Rotate | P: Preview | A: Select All | H/W: Full Height/Width | Esc: Clear/Quit".to_string(),
                egui::FontId::monospace(16.0),
                Color32::from_gray(200),
            );

            // Top line: file name, file size, and position indicator
            let top_line = match self.current_path() {
                Some(path) => {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    let size = self
                        .current_file_size
                        .map(format_size)
                        .unwrap_or_else(|| "?".to_string());
                    format!(
                        "{} ({}) — Image {} of {}",
                        name,
                        size,
                        self.current_index + 1,
                        self.files.len()
                    )
                }
                None => "No image".to_string(),
            };
            draw_text_with_bg(
                response.rect.left_top() + egui::vec2(12.0, 12.0),
                egui::Align2::LEFT_TOP,
                top_line,
                egui::FontId::proportional(20.0),
                Color32::WHITE,
            );
        });

        ctx.request_repaint();
    }
}
