use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        mpsc::{self, Receiver, Sender},
        Arc, Mutex,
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
fn produce_screen_image(
    path: &std::path::Path,
    bytes: &[u8],
    tw: u32,
    th: u32,
) -> anyhow::Result<(image::DynamicImage, image::DynamicImage, u32, u32)> {
    // JPEG on the GPU: one decode session yields both the screen-sized
    // Lanczos copy and the full-resolution readback — no second decode.
    if let Some(s) = crate::gpujpeg::open(bytes) {
        let (ow, oh) = (s.width, s.height);
        if let (Some(thumb), Some((full_rgba, fw, fh))) =
            (s.resize_image_rgba(tw, th), s.read_full_rgba())
        {
            if let Some(full_img) = image::RgbaImage::from_raw(fw, fh, full_rgba) {
                return Ok((thumb, image::DynamicImage::ImageRgba8(full_img), ow, oh));
            }
        }
    }
    let full = decode_image_bytes(path, bytes)?;
    let (ow, oh) = (full.width(), full.height());
    let rgba = full.to_rgba8();
    if let Some((out, sw, sh)) = crate::gpujpeg::resize_rgba_external(&rgba, ow, oh, tw, th) {
        if let Some(small) = image::RgbaImage::from_raw(sw, sh, out) {
            return Ok((image::DynamicImage::ImageRgba8(small), full, ow, oh));
        }
    }
    let thumb = resize_to_fit(image::DynamicImage::ImageRgba8(rgba), tw, th);
    Ok((thumb, full, ow, oh))
}

pub struct Loader {
    preload_rx: Receiver<(PathBuf, Option<PreloadedImage>)>,
    path_tx: Sender<PathBuf>,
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
        let (preload_rx, path_tx) = Self::spawn_preloader(device, queue, target.clone());
        Self {
            preload_rx,
            path_tx,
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
    ) -> (Receiver<(PathBuf, Option<PreloadedImage>)>, Sender<PathBuf>) {
        let (preload_tx, preload_rx) = mpsc::channel::<(PathBuf, Option<PreloadedImage>)>();
        let (path_tx, path_rx) = mpsc::channel::<PathBuf>();

        let path_rx = Arc::new(Mutex::new(path_rx));
        let device = device.map(Arc::new);
        let queue = queue.map(Arc::new);

        // Fewer workers than cores, all deprioritized: they only get
        // CPU the UI thread isn't using, which is what keeps dragging
        // fluid while big images decode in the background.
        for _ in 0..8 {
            let path_rx = path_rx.clone();
            let preload_tx = preload_tx.clone();
            let device = device.clone();
            let queue = queue.clone();
            let target_dims = target_dims.clone();

            crate::fs_utils::spawn_background(move || {
                loop {
                    let path = {
                        let Ok(rx) = path_rx.lock() else { break };
                        match rx.recv() {
                            Ok(p) => p,
                            Err(_) => break,
                        }
                    };

                    let start = Instant::now();

                    let read_start = Instant::now();
                    let file_bytes = std::fs::read(&path);
                    let read_duration = read_start.elapsed();

                    match file_bytes {
                        Ok(bytes) => {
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
                            let produced = produce_screen_image(&path, &bytes, tw, th);
                            let decode_duration = decode_start.elapsed();
                            let file_size = bytes.len() as u64;
                            drop(bytes); // Free memory early

                            match produced {
                                Ok((image, full, orig_width, orig_height)) => {
                                    let resize_duration = decode_duration;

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
                                                full: std::sync::Arc::new(full),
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
        (preload_rx, path_tx)
    }

    pub fn load_image(&mut self, path: PathBuf) {
        if self.cache.contains_key(&path)
            || self.pending.contains(&path)
            || self.failed.contains(&path)
        {
            return;
        }
        self.pending.insert(path.clone());
        let _ = self.path_tx.send(path);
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

    /// Drop cached copies whose paths are not in the fast-load window.
    /// Preloads that became irrelevant (deleted files, re-sorted tails,
    /// jumps) would otherwise accumulate for the whole session. In-flight
    /// requests are kept — cancelling them mid-decode isn't possible, and
    /// they complete into a cache entry the next eviction pass drops.
    pub fn evict_outside(&mut self, window: &[PathBuf]) {
        let keep: std::collections::HashSet<&PathBuf> = window.iter().collect();
        self.cache.retain(|path, _| keep.contains(path));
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
