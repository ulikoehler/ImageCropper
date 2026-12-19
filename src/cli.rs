//! CLI argument types and file collection/sorting shared by `main` and the
//! headless/server execution paths. Lives in the lib so integration tests
//! can parse arguments and drive the same code the binary uses.

use std::cmp::Ordering;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;

use anyhow::{anyhow, Result};
use clap::{Args, Parser, Subcommand};
use rand::seq::SliceRandom;

use crate::fs_utils::{
    collect_images_limited, exif_datetime_key, FilterSyntax, PathFilter, ScanEvent,
};
use crate::image_utils::OutputFormat;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SortOrder {
    Filename,
    Randomize,
    Modified,
    /// By file size, smallest first (same as size+)
    Size,
    /// By file size, smallest first
    #[value(name = "size+")]
    SizeAsc,
    /// By file size, largest first
    #[value(name = "size-")]
    SizeDesc,
    /// By EXIF capture time, oldest first (same as exif+)
    Exif,
    /// By EXIF capture time, oldest first
    #[value(name = "exif+")]
    ExifAsc,
    /// By EXIF capture time, newest first
    #[value(name = "exif-")]
    ExifDesc,
}

#[derive(Parser, Debug)]
#[command(
    author,
    version,
    about = "Fullscreen image cropper with deletion workflow"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Interactively crop images in a fullscreen UI
    Crop(CropArgs),
    /// Browse images as a space-filling album grid of previews
    Album(AlbumArgs),
    /// Generate thumbs.pack preview thumbnails for a directory tree —
    /// headless, no server. A later `album` run on the same paths reads
    /// the persisted previews instead of recomputing them.
    #[command(name = "generate-previews")]
    GeneratePreviews(ScanArgs),
    /// Probe which image ops run on the GPU and which fall back to CPU
    #[command(name = "gpucheck")]
    GpuCheck,
}

impl Commands {
    /// Whether this invocation wants `info`-level diagnostic logging
    /// (verbose flag or benchmark mode) when RUST_LOG isn't set.
    pub fn wants_info_logging(&self) -> bool {
        match self {
            Commands::Crop(a) => a.scan.verbose || a.benchmark,
            Commands::Album(a) => a.scan.verbose,
            Commands::GeneratePreviews(a) => a.verbose,
            Commands::GpuCheck => false,
        }
    }
}

/// Arguments shared by all subcommands: input paths, recursion, filters,
/// sorting and verbosity.
#[derive(Args, Debug, Clone)]
pub struct ScanArgs {
    /// Directories or files to process
    #[arg(value_name = "PATHS", required = true)]
    pub paths: Vec<PathBuf>,

    /// Recurse into subdirectories to find images (disabled by default)
    #[arg(short = 'r', long = "recursive", default_value_t = false)]
    pub recursive: bool,

    /// Pattern syntax for whitelist and blacklist filters
    #[arg(long, value_enum, default_value_t = FilterSyntax::Glob)]
    pub filter_syntax: FilterSyntax,

    /// Only include paths matching this filter (also overrides the blacklist)
    #[arg(long, value_name = "PATTERN")]
    pub whitelist: Vec<String>,

    /// Exclude paths matching this filter unless they also match a whitelist
    #[arg(long, value_name = "PATTERN")]
    pub blacklist: Vec<String>,

    /// Number of parallel image processing threads
    #[arg(short = 'j', long = "parallel", default_value_t = 16)]
    pub parallel: usize,

    /// How many images ahead of the current one must keep their
    /// screen-sized thumbnail cached in RAM — the fast-load window.
    /// Full-resolution pixels are decoded on demand for the current
    /// image only (bounded separately), so preloads stay cheap even
    /// for huge files. Survives re-sorting since the cache is keyed by
    /// path and the window is re-evaluated every frame.
    #[arg(long, default_value_t = 8)]
    pub preload: usize,

    /// Stop scanning after this many images were found (0 = no limit).
    /// The walk itself stops — the rest of the tree is never traversed.
    #[arg(short = 'n', long = "max-files", value_name = "N")]
    pub max_files: Option<usize>,

    /// Skip destructive operations and just print what would happen
    #[arg(short = 'd', long, default_value_t = false)]
    pub dry_run: bool,

    /// Permanently delete files (unlink) instead of moving them to
    /// .imagecropper-trash. Unlinks run on a fixed pool of 32 threads.
    #[arg(long = "force-delete", default_value_t = false)]
    pub force_delete: bool,

    /// Report file sizes and actions as they complete
    #[arg(short = 'v', long, default_value_t = false)]
    pub verbose: bool,

    /// Invert order of processed images (ignored for randomize)
    #[arg(short = 'i', long = "inverse-order", default_value_t = false)]
    pub inverse: bool,

    /// Order in which images are processed
    #[arg(short, long, value_enum, default_value_t = SortOrder::Filename)]
    pub order: SortOrder,

    /// When the -o order is applied during a --serve scan: realtime
    /// re-sorts after every batch; on-scan-finish sorts once at the end.
    #[arg(long, value_enum, default_value_t = ResortMode::OnScanFinish)]
    pub resort: ResortMode,

    /// Disable GPU image processing (JPEG decode/resize/encode) and use
    /// CPU paths only — for machines without a usable GPU or driver.
    /// Same effect as IC_NO_GPUJPEG=1. Does not affect UI rendering.
    #[arg(long = "no-gpu", default_value_t = false)]
    pub no_gpu: bool,
}

/// When the `-o` ordering is (re)applied during a streaming scan.
#[derive(clap::ValueEnum, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ResortMode {
    /// Sort once, when the scan completes (classic behavior).
    #[default]
    OnScanFinish,
    /// Re-sort after every discovered batch — new files slot into their
    /// sorted position immediately instead of piling at the end.
    Realtime,
}

/// WebSocket auth mode for `--serve`.
#[derive(clap::ValueEnum, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ServeAuth {
    /// Generate a random token; the printed/opened URL carries `?token=`.
    #[default]
    Token,
    /// No token required — any client can connect.
    None,
    /// Fixed password supplied via -p/--password.
    Password,
}

/// How mouse-drag selection behaves in the album grid. Serialized into the
/// manifest so the web client uses the same mode as the native UI.
#[derive(
    clap::ValueEnum,
    serde::Serialize,
    serde::Deserialize,
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
)]
#[serde(rename_all = "kebab-case")]
pub enum MouseSelectMode {
    /// Drag picks the contiguous sequence in list order between the tile
    /// the drag started on and the tile under the cursor.
    #[default]
    Sequence,
    /// Drag selects every tile the drag rectangle intersects.
    RubberBand,
}

/// Headless/web-serving flags shared by `crop` and `album`.
#[derive(Args, Debug, Clone, Default)]
pub struct HeadlessArgs {
    /// No GUI. Alone: run the non-interactive pipeline and exit.
    /// With --serve: start the server without auto-opening a browser.
    #[arg(short = 'G', long = "no-gui", default_value_t = false)]
    pub no_gui: bool,

    /// Serve the web UI at ADDR:PORT instead of opening the native GUI.
    /// Use 127.0.0.1:PORT for local access only, 0.0.0.0:PORT for LAN.
    #[arg(long, value_name = "ADDR:PORT")]
    pub serve: Option<SocketAddr>,

    /// WS auth: `token` (default: random, printed + in URL), `none`, or
    /// `password` (fixed secret from -p/--password).
    #[arg(long, value_enum, default_value_t = ServeAuth::Token)]
    pub auth: ServeAuth,

    /// Fixed password required on WS connect; implies auth regardless of
    /// --auth (required for --auth=password).
    #[arg(short = 'p', long)]
    pub password: Option<String>,

    /// Initial per-client preview push credit in KB
    #[arg(long, default_value_t = 4096)]
    pub push_credit_kb: u32,

    /// Open the native window in windowed mode instead of fullscreen
    #[arg(short = 'F', long = "no-fullscreen", default_value_t = false)]
    pub no_fullscreen: bool,
}

#[derive(Args, Debug)]
pub struct CropArgs {
    #[command(flatten)]
    pub scan: ScanArgs,

    /// Quality of the output image (1-100)
    #[arg(short, long, default_value_t = 70)]
    pub quality: u8,

    /// Output format for saved images
    #[arg(short, long, value_enum, default_value_t = OutputFormat::Avif)]
    pub format: OutputFormat,

    /// Automatically resave images to the selected format when navigating away
    #[arg(long, default_value_t = false)]
    pub resave: bool,

    /// Show performance diagnostics
    #[arg(long, default_value_t = false)]
    pub benchmark: bool,

    /// Enable the JSON-RPC control channel (NDJSON over TCP on
    /// 127.0.0.1, ephemeral port printed at startup) for scripted
    /// driving of the UI.
    #[arg(long, default_value_t = false)]
    pub rpc: bool,

    /// Keep unloadable images on screen instead of automatically
    /// advancing past them (default: skip them)
    #[arg(long = "no-skip-unloadable", default_value_t = false)]
    pub no_skip_unloadable: bool,

    /// Host-RAM budget for the thumbnail preload cache, in MiB.
    /// Entries beyond the budget are evicted furthest-future first.
    #[arg(long = "cache-mb", default_value_t = 8192)]
    pub cache_mb: u64,

    #[command(flatten)]
    pub headless: HeadlessArgs,
}

#[derive(Args, Debug)]
pub struct AlbumArgs {
    #[command(flatten)]
    pub scan: ScanArgs,

    /// Quality of the output image (1-100) when cropping from the album
    #[arg(short, long, default_value_t = 70)]
    pub quality: u8,

    /// Output format for saved images when cropping from the album
    #[arg(short, long, value_enum, default_value_t = OutputFormat::Avif)]
    pub format: OutputFormat,

    /// Directory to move selected files to with the `m` key
    /// (created if missing; must be a directory)
    #[arg(short = 'm', long = "move", value_name = "DIR")]
    pub move_dir: Option<PathBuf>,

    /// Mouse drag selection mode: `sequence` (default) selects the
    /// contiguous run between the drag anchor and the cursor tile;
    /// `rubber-band` selects every tile the drag rectangle intersects.
    #[arg(long = "mouse-select-mode", value_enum, default_value_t = MouseSelectMode::Sequence)]
    pub mouse_select: MouseSelectMode,

    /// Keep unloadable images on screen instead of automatically
    /// advancing past them when cropping from the album (default: skip)
    #[arg(long = "no-skip-unloadable", default_value_t = false)]
    pub no_skip_unloadable: bool,

    /// Host-RAM budget for the thumbnail preload cache, in MiB.
    #[arg(long = "cache-mb", default_value_t = 8192)]
    pub cache_mb: u64,

    #[command(flatten)]
    pub headless: HeadlessArgs,
}

/// Resolve `-m/--move`: create the directory if missing, then verify it's
/// actually a directory. Returns the canonical path.
pub fn resolve_move_dir(arg: &Option<PathBuf>) -> Result<Option<PathBuf>> {
    let Some(dir) = arg else { return Ok(None) };
    if dir.exists() && !dir.is_dir() {
        return Err(anyhow!("{} exists but is not a directory", dir.display()));
    }
    std::fs::create_dir_all(dir)
        .map_err(|e| anyhow!("Unable to create move directory {}: {e}", dir.display()))?;
    Ok(Some(dir.canonicalize().unwrap_or_else(|_| dir.clone())))
}

/// A running background directory scan. Paths stream over `rx` in
/// filesystem order — consumers must work with partial lists and apply
/// `order`/`inverse` only once the stream ends.
pub struct ScanStream {
    pub rx: Receiver<ScanEvent>,
    pub order: SortOrder,
    pub inverse: bool,
    /// Whether `--serve` re-sorts after every batch or only at scan end.
    pub resort: ResortMode,
}

/// Spawn a streaming scan for `scan`'s paths/filters. Errors in the
/// filter patterns fail up front; per-path problems arrive as
/// [`ScanEvent::Error`]s.
pub fn spawn_scan_stream(scan: &ScanArgs) -> Result<ScanStream> {
    let filter = PathFilter::compile(scan.filter_syntax, &scan.whitelist, &scan.blacklist)?;
    // Seed from the last scan's files.pack: unchanged dirs emit their
    // recorded entries instantly and are skipped by the walker.
    let mut seeds = Vec::new();
    let mut skip = std::collections::HashSet::new();
    for root in &scan.paths {
        if let Some((dirs, s)) = crate::fs_utils::files_pack::load(root, scan.recursive) {
            skip.extend(s);
            for (dir, rec) in dirs {
                for f in rec.files {
                    seeds.push(crate::fs_utils::ScanEvent::Cached {
                        path: dir.join(&f.name),
                        w: f.w,
                        h: f.h,
                        bytes: f.len,
                        sig: f.sig,
                    });
                }
            }
        }
    }
    Ok(ScanStream {
        rx: crate::fs_utils::spawn_image_scan_seeded(
            scan.paths.clone(),
            scan.recursive,
            filter,
            scan.max_files,
            Some((seeds, skip)),
        ),
        order: scan.order,
        inverse: scan.inverse,
        resort: scan.resort,
    })
}

/// Collect the input images WITHOUT sorting — callers that sort through
/// `ServerState::sort_with_order` get the shared EXIF-key cache.
pub fn collect_files(scan: &ScanArgs) -> Result<Vec<PathBuf>> {
    let file_filter = PathFilter::compile(scan.filter_syntax, &scan.whitelist, &scan.blacklist)?;
    let files =
        collect_images_limited(&scan.paths, scan.recursive, file_filter.as_ref(), scan.max_files)?;
    if files.is_empty() {
        return Err(anyhow!(
            "No supported image files found in the provided paths. Supported formats are: {}",
            crate::fs_utils::SUPPORTED_EXTENSIONS.join(", ")
        ));
    }
    Ok(files)
}

/// Collect the input images, apply filters and sort them the same way for
/// every subcommand.
pub fn collect_sorted_files(scan: &ScanArgs) -> Result<Vec<PathBuf>> {
    let file_filter = PathFilter::compile(scan.filter_syntax, &scan.whitelist, &scan.blacklist)?;
    let mut files =
        collect_images_limited(&scan.paths, scan.recursive, file_filter.as_ref(), scan.max_files)?;
    if files.is_empty() {
        return Err(anyhow!(
            "No supported image files found in the provided paths. Supported formats are: {}",
            crate::fs_utils::SUPPORTED_EXTENSIONS.join(", ")
        ));
    }
    sort_files(&mut files, scan.order, scan.inverse);
    Ok(files)
}

pub fn sort_files(files: &mut Vec<PathBuf>, order: SortOrder, inverse: bool) {
    match order {
        SortOrder::Filename => files.sort(),
        SortOrder::Randomize => files.shuffle(&mut rand::rng()),
        // sort_by_cached_key stats each file once — sort_by_key would
        // stat O(n log n) times, which dominates large scans on HDDs.
        SortOrder::Modified => files.sort_by_cached_key(|path| {
            std::fs::metadata(path).and_then(|m| m.modified()).ok()
        }),
        SortOrder::Size | SortOrder::SizeAsc => files
            .sort_by_cached_key(|path| std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)),
        SortOrder::SizeDesc => files.sort_by_cached_key(|path| {
            std::cmp::Reverse(std::fs::metadata(path).map(|m| m.len()).unwrap_or(0))
        }),
        SortOrder::Exif | SortOrder::ExifAsc | SortOrder::ExifDesc => {
            let descending = order == SortOrder::ExifDesc;
            let mut keyed: Vec<_> = files
                .drain(..)
                .map(|path| (exif_datetime_key(&path), path))
                .collect();
            keyed.sort_by(|(a, _), (b, _)| exif_cmp(a, b, descending));
            files.extend(keyed.into_iter().map(|(_, path)| path));
        }
    }

    // If the inverse flag is set and ordering isn't randomized, invert the order
    if inverse && order != SortOrder::Randomize {
        files.reverse();
    }
}

/// Spawn a background worker that computes the EXIF-sorted order of
/// `paths`. Key extraction reads every file — minutes of IO on a network
/// mount — so this must never run on a UI thread. Keys are extracted in
/// parallel over a few deprioritized scoped threads; the returned
/// receiver yields the fully sorted path list exactly once.
pub fn spawn_exif_sort(paths: Vec<PathBuf>, descending: bool) -> Receiver<Vec<PathBuf>> {
    let (tx, rx) = std::sync::mpsc::channel();
    crate::fs_utils::spawn_background(move || {
        let mut keyed: Vec<(Option<(u32, u32, u32, u32, u32, u32)>, PathBuf)> =
            paths.into_iter().map(|p| (None, p)).collect();
        if !keyed.is_empty() {
            let threads = 8.min(keyed.len());
            let chunk = keyed.len().div_ceil(threads);
            std::thread::scope(|s| {
                for c in keyed.chunks_mut(chunk) {
                    s.spawn(move || {
                        crate::fs_utils::deprioritize_thread();
                        for (k, p) in c.iter_mut() {
                            *k = exif_datetime_key(p);
                        }
                    });
                }
            });
        }
        keyed.sort_by(|(a, _), (b, _)| exif_cmp(a, b, descending));
        let sorted: Vec<PathBuf> = keyed.into_iter().map(|(_, p)| p).collect();
        let _ = tx.send(sorted);
    });
    rx
}

/// Compare two optional EXIF keys; files without EXIF data always sort last.
pub(crate) fn exif_cmp(
    a: &Option<(u32, u32, u32, u32, u32, u32)>,
    b: &Option<(u32, u32, u32, u32, u32, u32)>,
    descending: bool,
) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => {
            if descending {
                y.cmp(x)
            } else {
                x.cmp(y)
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}
