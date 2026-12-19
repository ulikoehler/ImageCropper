use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
        Arc, Condvar, Mutex,
    },
    time::Instant,
};

use crate::image_utils::{decode_image_bytes, resize_to_fit, PreloadedImage};

/// Screen-size target for the display copies, shared with the decode
/// workers: packed as (w << 32) | h in one atomic so the UI can update it
/// once the monitor size is known without any locking in the workers.
pub type SharedTargetDims = Arc<std::sync::atomic::AtomicU64>;

pub fn pack_dims(w: u32, h: u32) -> u64 {
    ((w as u64) << 32) | h as u64
}
fn unpack_dims(p: u64) -> (u32, u32) {
    ((p >> 32) as u32, p as u32)
}

/// Produce the screen-sized display copy of one decoded image file.
/// Decode order matches the saver's full-resolution path exactly so the
/// thumbnail and the re-decoded save source never diverge: GPU JPEG
/// decode+resize in one session first, CPU decode with a GPU Lanczos
/// downscale second, pure CPU resize last. Returns the display image and
/// the full-resolution source dimensions.
/// `want_full=false` produces only the screen-sized display copy —
/// preload-window entries never need the full-res pixels, and skipping
/// the JPEG full-res readback saves hundreds of MB per image. Full-res
/// fetches (`ensure_full`) decode again with `want_full=true`; the saver
/// independently re-reads the file when even that is unavailable.
fn produce_screen_image(
    path: &std::path::Path,
    bytes: &[u8],
    tw: u32,
    th: u32,
    want_full: bool,
) -> anyhow::Result<(Option<image::DynamicImage>, Option<image::DynamicImage>, u32, u32)> {
    // JPEG on the GPU: one decode session yields the screen-sized
    // Lanczos copy and — only when wanted — the full-resolution readback.
    if let Some(s) = crate::gpujpeg::open(bytes) {
        let (ow, oh) = (s.width, s.height);
        let full = if want_full {
            s.read_full_rgba().and_then(|(full_rgba, fw, fh)| {
                image::RgbaImage::from_raw(fw, fh, full_rgba)
                    .map(image::DynamicImage::ImageRgba8)
            })
        } else {
            None
        };
        if let Some(thumb) = s.resize_image_rgba(tw, th) {
            return Ok((Some(thumb), full, ow, oh));
        }
    }
    let full = decode_image_bytes(path, bytes)?;
    let (ow, oh) = (full.width(), full.height());
    let rgba = full.to_rgba8();
    let thumb = if let Some((out, sw, sh)) =
        crate::gpujpeg::resize_rgba_external(&rgba, ow, oh, tw, th)
    {
        image::RgbaImage::from_raw(sw, sh, out)
            .map(image::DynamicImage::ImageRgba8)
            .unwrap_or_else(|| resize_to_fit(image::DynamicImage::ImageRgba8(rgba.clone()), tw, th))
    } else {
        resize_to_fit(image::DynamicImage::ImageRgba8(rgba), tw, th)
    };
    let full = want_full.then_some(full);
    Ok((Some(thumb), full, ow, oh))
}

/// Full-res-only decode for `ensure_full`: same decode paths as
/// [`produce_screen_image`] but returns just the full-resolution image.
fn produce_full_image(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<image::DynamicImage> {
    if let Some(s) = crate::gpujpeg::open(bytes) {
        if let Some((full_rgba, fw, fh)) = s.read_full_rgba() {
            if let Some(img) = image::RgbaImage::from_raw(fw, fh, full_rgba) {
                return Ok(image::DynamicImage::ImageRgba8(img));
            }
        }
    }
    decode_image_bytes(path, bytes).map_err(Into::into)
}

/// Work queue shared with the decode workers. Unlike a plain FIFO
/// channel this can be re-ordered by the UI thread: when a scan-time
/// re-sort shuffles the fast-load window, `prioritize` rebuilds the
/// queue in the new window order so decode effort always goes to the
/// images the user will actually reach first — instead of plowing
/// through stale scan-order entries while the needed files wait.
/// Bound on retained full-resolution fetches — covers the current
/// image plus recently visited ones (history holds its own `Arc`
/// clones) without letting browsed-through images accumulate
/// hundreds of MB each.
const FULL_MAP_CAP: usize = 16;

/// Queue item: path + whether the worker should also produce the
/// full-resolution pixels (`true` = `ensure_full` fetch, `false` =
/// thumbnail-only preload).
struct SharedQueue {
    queue: Mutex<VecDeque<(PathBuf, bool)>>,
    condvar: Condvar,
    shutdown: AtomicBool,
}

pub struct Loader {
    preload_rx: Receiver<(PathBuf, Option<PreloadedImage>)>,
    full_rx: Receiver<(PathBuf, Option<std::sync::Arc<image::DynamicImage>>)>,
    /// Full-res pixels fetched on demand, keyed by path. Bounded —
    /// entries beyond [`FULL_MAP_CAP`] evict oldest-first.
    full_map: HashMap<PathBuf, std::sync::Arc<image::DynamicImage>>,
    full_order: VecDeque<PathBuf>,
    pending_full: HashSet<PathBuf>,
    full_failed: HashSet<PathBuf>,
    shared: Arc<SharedQueue>,
    pub cache: HashMap<PathBuf, PreloadedImage>,
    /// Recently viewed images with the quarter-turns applied to each —
    /// rotation is per-image state and must survive back-navigation so a
    /// rotated image still saves rotated.
    pub history: VecDeque<(PreloadedImage, u8)>,
    pub loading_active: bool,
    pub pending: HashSet<PathBuf>,
    /// Paths whose last load attempt failed (missing file, decode error).
    /// Keeps `load_image` from retrying them every frame — without this a
    /// transient ENOENT would spam the log forever, and without clearing
    /// `pending` on failure the path would be wedged for the session.
    failed: HashSet<PathBuf>,
    target_dims: SharedTargetDims,
}

impl Default for Loader {
    fn default() -> Self {
        Self::new()
    }
}

impl Loader {
    pub fn new() -> Self {
        Self::with_dims(None, None)
    }

    pub fn with_wgpu(device: wgpu::Device, queue: wgpu::Queue) -> Self {
        Self::with_dims(Some(device), Some(queue))
    }

    fn with_dims(device: Option<wgpu::Device>, queue: Option<wgpu::Queue>) -> Self {
        // Sensible default until the UI reports the real monitor size.
        let target = Arc::new(std::sync::atomic::AtomicU64::new(pack_dims(1920, 1080)));
        let (preload_rx, full_rx, shared) = Self::spawn_preloader(device, queue, target.clone());
        Self {
            preload_rx,
            full_rx,
            full_map: HashMap::new(),
            full_order: VecDeque::new(),
            pending_full: HashSet::new(),
            full_failed: HashSet::new(),
            shared,
            cache: HashMap::new(),
            history: VecDeque::with_capacity(10),
            loading_active: false,
            pending: HashSet::new(),
            failed: HashSet::new(),
            target_dims: target,
        }
    }

    /// Update the screen-size target for future decodes — called once the
    /// monitor resolution is known. Already-cached images keep their size.
    pub fn set_target_dims(&self, w: u32, h: u32) {
        self.target_dims
            .store(pack_dims(w, h), std::sync::atomic::Ordering::Relaxed);
    }

    fn spawn_preloader(
        device: Option<wgpu::Device>,
        queue: Option<wgpu::Queue>,
        target_dims: SharedTargetDims,
    ) -> (
        Receiver<(PathBuf, Option<PreloadedImage>)>,
        Receiver<(PathBuf, Option<std::sync::Arc<image::DynamicImage>>)>,
        Arc<SharedQueue>,
    ) {
        let (preload_tx, preload_rx) = mpsc::channel::<(PathBuf, Option<PreloadedImage>)>();
        let (full_tx, full_rx) =
            mpsc::channel::<(PathBuf, Option<std::sync::Arc<image::DynamicImage>>)>();
        let shared = Arc::new(SharedQueue {
            queue: Mutex::new(VecDeque::new()),
            condvar: Condvar::new(),
            shutdown: AtomicBool::new(false),
        });

        let device = device.map(Arc::new);
        let queue = queue.map(Arc::new);

        // Fewer workers than cores, all deprioritized: they only get
        // CPU the UI thread isn't using, which is what keeps dragging
        // fluid while big images decode in the background.
        for _ in 0..8 {
            let shared = shared.clone();
            let preload_tx = preload_tx.clone();
            let full_tx = full_tx.clone();
            let device = device.clone();
            let queue = queue.clone();
            let target_dims = target_dims.clone();

            crate::fs_utils::spawn_background(move || {
                loop {
                    let (path, want_full) = {
                        let mut q = shared.queue.lock().unwrap();
                        loop {
                            if shared.shutdown.load(Ordering::Relaxed) {
                                return;
                            }
                            if let Some(p) = q.pop_front() {
                                break p;
                            }
                            q = shared.condvar.wait(q).unwrap();
                        }
                    };

                    let start = Instant::now();

                    let read_start = Instant::now();
                    let file_bytes = std::fs::read(&path);
                    let read_duration = read_start.elapsed();

                    match file_bytes {
                        Ok(bytes) => {
                            // Full-res fetches skip thumbnail production
                            // entirely — the display copy is already cached.
                            if want_full {
                                let full_start = Instant::now();
                                match produce_full_image(&path, &bytes) {
                                    Ok(full) => {
                                        log::info!(
                                            "full-res decode done {} in {:?}",
                                            path.display(),
                                            full_start.elapsed()
                                        );
                                        let _ = full_tx.send((
                                            path,
                                            Some(std::sync::Arc::new(full)),
                                        ));
                                    }
                                    Err(err) => {
                                        eprintln!("Failed to decode {}: {err:#}", path.display());
                                        let _ = full_tx.send((path, None));
                                    }
                                }
                                continue;
                            }
                            let decode_start = Instant::now();
                            // Decode + downscale straight to screen size —
                            // on the GPU wherever possible: JPEGs decode and
                            // resize in one GPU session (full-res pixels never
                            // reach the host), other formats upload once for a
                            // GPU Lanczos pass. Only the small screen-sized
                            // result is cached, in normal RAM.
                            let (tw, th) = unpack_dims(
                                target_dims.load(std::sync::atomic::Ordering::Relaxed),
                            );
                            let produced = produce_screen_image(&path, &bytes, tw, th, false);
                            let decode_duration = decode_start.elapsed();
                            let file_size = bytes.len() as u64;
                            drop(bytes); // Free memory early

                            match produced {
                                Ok((image, _full, orig_width, orig_height)) => {
                                    let resize_duration = decode_duration;
                                    let image = image
                                        .expect("produce_screen_image always yields a thumbnail");

                                    let (texture, texture_gen_duration) =
                                        if let (Some(device), Some(queue)) = (&device, &queue) {
                                            let texture_gen_start = Instant::now();
                                            let rgba = image.to_rgba8();
                                            let width = rgba.width();
                                            let height = rgba.height();

                                            let texture_size = wgpu::Extent3d {
                                                width,
                                                height,
                                                depth_or_array_layers: 1,
                                            };

                                            let texture =
                                                device.create_texture(&wgpu::TextureDescriptor {
                                                    size: texture_size,
                                                    mip_level_count: 1,
                                                    sample_count: 1,
                                                    dimension: wgpu::TextureDimension::D2,
                                                    format: wgpu::TextureFormat::Rgba8Unorm,
                                                    usage: wgpu::TextureUsages::TEXTURE_BINDING
                                                        | wgpu::TextureUsages::COPY_DST,
                                                    label: Some("image_texture"),
                                                    view_formats: &[],
                                                });

                                            queue.write_texture(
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

                                            (Some(texture), texture_gen_start.elapsed())
                                        } else {
                                            (None, std::time::Duration::default())
                                        };

                                    let load_duration = start.elapsed();
                                    if preload_tx
                                        .send((
                                            path.clone(),
                                            Some(PreloadedImage {
                                                path,
                                                image,
                                                file_size,
                                                orig_width,
                                                orig_height,
                                                full: None,
                                                color_image: None,
                                                texture,
                                                load_duration,
                                                read_duration,
                                                decode_duration,
                                                resize_duration,
                                                texture_gen_duration,
                                            }),
                                        ))
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                Err(err) => {
                                    eprintln!("Failed to decode {}: {err:#}", path.display());
                                    let _ = preload_tx.send((path, None));
                                }
                            }
                        }
                        Err(err) => {
                            eprintln!("Failed to read {}: {err:#}", path.display());
                            let _ = preload_tx.send((path, None));
                        }
                    }
                }
            });
        }
        (preload_rx, full_rx, shared)
    }

    pub fn load_image(&mut self, path: PathBuf) {
        if self.cache.contains_key(&path)
            || self.pending.contains(&path)
            || self.failed.contains(&path)
        {
            return;
        }
        self.pending.insert(path.clone());
        self.shared
            .queue
            .lock()
            .unwrap()
            .push_back((path, false));
        self.shared.condvar.notify_one();
    }

    /// Queue a full-resolution decode for `path` (idempotent). The
    /// result lands in [`Self::full_map`] on the next [`Self::update`].
    /// Used when a thumbnail-only cache entry becomes the current image
    /// and crop/preview/save needs the real pixels.
    pub fn ensure_full(&mut self, path: &std::path::Path) {
        let path = path.to_path_buf();
        if self.full_map.contains_key(&path)
            || self.pending_full.contains(&path)
            || self.full_failed.contains(&path)
        {
            return;
        }
        log::debug!("ensure_full queued {}", path.display());
        self.pending_full.insert(path.clone());
        self.shared.queue.lock().unwrap().push_back((path, true));
        self.shared.condvar.notify_one();
    }

    /// Full-res pixels for `path`, if a fetch already completed.
    pub fn full_for(
        &self,
        path: &std::path::Path,
    ) -> Option<std::sync::Arc<image::DynamicImage>> {
        self.full_map.get(path).cloned()
    }

    /// Whether the on-demand full-res decode for `path` failed — lets
    /// the UI stop showing a loading indicator that can never resolve.
    pub fn full_failed(&self, path: &std::path::Path) -> bool {
        self.full_failed.contains(path)
    }

    /// Re-order the decode queue to match the current fast-load window.
    /// `ordered` is the priority sequence — the current image first,
    /// then the window in list order. Queued entries keep their relative
    /// priority positions; entries that fell out of the window entirely
    /// are dropped from the queue *and* from `pending` so a later
    /// `load_image` re-requests them if they sort back in. Decodes
    /// already in flight on a worker can't be cancelled — they complete
    /// into the cache and are subject to normal eviction.
    ///
    /// With a plain FIFO the first scan-order requests would permanently
    /// head-of-line block the files a re-sort pulls to the front: in a
    /// large directory the workers would plow through hundreds of stale
    /// decodes before ever reaching the user's actual next images.
    pub fn prioritize(&mut self, ordered: &[PathBuf]) {
        let mut q = self.shared.queue.lock().unwrap();
        reorder_queue(&mut q, &mut self.pending, ordered);
    }

    /// Forget a recorded failure so the next `load_image` retries — used
    /// when a save completes and the output file now exists.
    pub fn clear_failed(&mut self, path: &std::path::Path) {
        self.failed.remove(path);
    }

    /// Whether the last load attempt for `path` failed — the UI uses this
    /// to show an error instead of an endless "Loading…".
    pub fn is_failed(&self, path: &std::path::Path) -> bool {
        self.failed.contains(path)
    }

    pub fn update(&mut self) {
        while let Ok((path, full)) = self.full_rx.try_recv() {
            self.pending_full.remove(&path);
            match full {
                Some(img) => {
                    if self.full_map.insert(path.clone(), img).is_none() {
                        self.full_order.push_back(path);
                    }
                    while self.full_map.len() > FULL_MAP_CAP {
                        if let Some(old) = self.full_order.pop_front() {
                            self.full_map.remove(&old);
                        } else {
                            break;
                        }
                    }
                }
                None => {
                    self.full_failed.insert(path);
                }
            }
        }
        while let Ok((path, entry)) = self.preload_rx.try_recv() {
            self.pending.remove(&path);
            match entry {
                Some(image) => {
                    self.cache.insert(path, image);
                }
                None => {
                    self.failed.insert(path);
                }
            }
        }
    }

    pub fn get_from_cache(&mut self, path: &PathBuf) -> Option<PreloadedImage> {
        self.cache.remove(path)
    }

    /// Drop cached copies outside the fast-load window, then enforce a
    /// host-RAM budget: full-res + display copies of large images are
    /// hundreds of MB each, so a count-based window alone can exhaust
    /// RAM (swap death freezes the whole desktop). Window entries are
    /// evicted furthest-future first; the current image sits at the
    /// front and is the last to go. In-flight requests are kept —
    /// cancelling them mid-decode isn't possible, and they complete
    /// into a cache entry the next eviction pass drops.
    pub fn evict_outside(&mut self, window: &[PathBuf], budget: u64) {
        let keep: std::collections::HashSet<&PathBuf> = window.iter().collect();
        self.cache.retain(|path, _| keep.contains(path));
        let mut total: u64 = self.cache.values().map(PreloadedImage::host_bytes).sum();
        if total > budget {
            for path in window.iter().rev() {
                if total <= budget {
                    break;
                }
                if let Some(entry) = self.cache.remove(path) {
                    total -= entry.host_bytes();
                }
            }
        }
    }

    pub fn push_history(&mut self, image: PreloadedImage, rotation: u8) {
        if self.history.len() >= 10 {
            self.history.pop_front();
        }
        self.history.push_back((image, rotation));
    }

    pub fn pop_history(&mut self) -> Option<(PreloadedImage, u8)> {
        self.history.pop_back()
    }
}

/// Rebuild the decode queue in priority order: entries whose path is in
/// `ordered` are queued by their rank there; everything else is dropped
/// from the queue and from `pending` so it can be re-requested later.
/// Pure-logic core of `Loader::prioritize`, extracted for testing.
fn reorder_queue(
    q: &mut VecDeque<(PathBuf, bool)>,
    pending: &mut HashSet<PathBuf>,
    ordered: &[PathBuf],
) {
    if q.is_empty() {
        return;
    }
    let rank: std::collections::HashMap<&PathBuf, usize> = ordered
        .iter()
        .enumerate()
        .map(|(i, p)| (p, i))
        .collect();
    let mut entries: Vec<(PathBuf, bool)> = q.drain(..).collect();
    entries.sort_by_key(|(p, _)| rank.get(p).copied().unwrap_or(usize::MAX));
    for (p, want_full) in entries {
        // Full-res fetches keep their relative position; thumbnail
        // requests are reordered to match the current window.
        if want_full || rank.contains_key(&p) {
            q.push_back((p.clone(), want_full));
        }
        if !want_full && !rank.contains_key(&p) {
            pending.remove(&p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(n: usize) -> Vec<PathBuf> {
        (0..n).map(|i| PathBuf::from(format!("img{i}.webp"))).collect()
    }

    #[test]
    fn reorder_follows_window_order() {
        let ps = paths(5);
        let mut q: VecDeque<(PathBuf, bool)> =
            ps.iter().cloned().map(|p| (p, false)).collect();
        let mut pending: HashSet<PathBuf> = ps.iter().cloned().collect();
        // Window re-sorted: img3 now first, img2 dropped out entirely.
        let ordered = vec![ps[3].clone(), ps[1].clone(), ps[0].clone(), ps[4].clone()];
        reorder_queue(&mut q, &mut pending, &ordered);
        let got: Vec<&(PathBuf, bool)> = q.iter().collect();
        let got_paths: Vec<&PathBuf> = got.iter().map(|(p, _)| p).collect();
        assert_eq!(
            got_paths,
            vec![&ps[3], &ps[1], &ps[0], &ps[4]],
            "queue must follow the new window order"
        );
        assert!(
            !q.iter().any(|(p, _)| *p == ps[2]),
            "out-of-window entry must drop"
        );
        assert!(
            !pending.contains(&ps[2]),
            "dropped entry must leave pending so it can be re-requested"
        );
        assert!(pending.contains(&ps[3]), "kept entries stay pending");
    }

    #[test]
    fn reorder_dropped_entry_can_be_requeued() {
        // Regression test for the wedge case: an entry dropped by a
        // re-sort that later sorts back into the window must be
        // requestable again — with stale `pending` it would never decode.
        let ps = paths(3);
        let mut q: VecDeque<(PathBuf, bool)> =
            ps.iter().cloned().map(|p| (p, false)).collect();
        let mut pending: HashSet<PathBuf> = ps.iter().cloned().collect();
        reorder_queue(&mut q, &mut pending, &[ps[0].clone()]);
        assert!(q.len() == 1 && !pending.contains(&ps[1]));
        // Window shifts back: simulate load_image re-request.
        if !pending.contains(&ps[1]) {
            pending.insert(ps[1].clone());
            q.push_back((ps[1].clone(), false));
        }
        assert!(q.iter().any(|(p, _)| *p == ps[1]));
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.begin_shutdown();
    }
}

impl Loader {
    /// Stop all decode work: workers finish their current item, drop
    /// the rest of the queue and exit. Used when the app starts
    /// shutting down — preloaded thumbnails are useless once exiting,
    /// and pending saves/deletes don't need the loader (the saver
    /// re-reads the file itself). Idempotent.
    pub fn begin_shutdown(&mut self) {
        self.shared.shutdown.store(true, Ordering::Relaxed);
        self.shared.queue.lock().unwrap().clear();
        self.shared.condvar.notify_all();
        self.pending.clear();
        self.pending_full.clear();
    }
}
