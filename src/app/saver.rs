use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, Receiver, Sender},
        Arc, Condvar, Mutex,
    },
};

use anyhow::{anyhow, Result};
use image::codecs::avif::AvifEncoder;

use img_parts::jpeg::Jpeg;
use img_parts::png::Png;
use img_parts::webp::WebP;
use img_parts::{ImageEXIF, ImageICC};

use crate::{
    fs_utils::{backup_original, prepare_dir, TEMP_DIR},
    image_utils::{OutputFormat, SaveRequest, SaveStatus},
};

/// (saved path, result, optional (original_size, new_size))
pub type SaveCompletion = (PathBuf, Result<()>, Option<(u64, u64)>);

/// Shared decoded-pixel budget: total estimated full-res bytes in
/// flight across all saver workers. Large AVIF encodes of 20+ MP
/// images hold hundreds of MB each; letting all `-j` workers run
/// unboundedly multiplied that and stalled the whole system in
/// memory reclaim — including the UI thread.
type Budget = (Mutex<u64>, Condvar);

/// Total decoded-pixel bytes allowed in flight at once.
const SAVE_MEM_CAP: u64 = 2 * 1024 * 1024 * 1024;

pub struct Saver {
    save_tx: Sender<SaveRequest>,
    save_status_rx: Receiver<SaveStatus>,
    pub pending_saves: Vec<PathBuf>,
    /// Mirror of `pending_saves` for O(1) membership tests — the preload
    /// loop asks this every frame for every queued path.
    pending_set: HashSet<PathBuf>,
}

impl Saver {
    pub fn new(concurrency: usize) -> Self {
        let (save_tx, save_rx) = mpsc::channel();
        let (save_status_tx, save_status_rx) = mpsc::channel();

        let rx = Arc::new(Mutex::new(save_rx));
        let budget: Arc<Budget> = Arc::new((Mutex::new(0u64), Condvar::new()));

        for _ in 0..concurrency {
            Self::spawn_saver_thread(rx.clone(), save_status_tx.clone(), budget.clone());
        }

        Self {
            save_tx,
            save_status_rx,
            pending_saves: Vec::new(),
            pending_set: HashSet::new(),
        }
    }

    /// Apply the recorded operations to the already-decoded full-resolution
    /// pixels: rotation first (matching what the user saw on the rotated
    /// thumbnail), then the crop selections scaled from thumbnail
    /// coordinates into the rotated full-resolution image.
    /// Borrow wherever possible: only rotation materializes a new
    /// full-size copy — the previous clone-then-rotate chain allocated
    /// two or three complete pixel copies per save, which is what
    /// spiked memory (and with it system-wide reclaim stalls) while a
    /// batch of large images encoded in the background.
    fn produce_output_image(req: &SaveRequest) -> Result<std::borrow::Cow<'_, image::DynamicImage>> {
        use std::borrow::Cow;
        let decoded: Cow<'_, image::DynamicImage> = match &req.image {
            Some(img) => Cow::Borrowed(&**img),
            None => {
                let bytes = std::fs::read(&req.original_path).map_err(|e| {
                    anyhow!("Failed to read {}: {e}", req.original_path.display())
                })?;
                Cow::Owned(
                    crate::image_utils::decode_image_bytes(&req.original_path, &bytes).map_err(
                        |e| anyhow!("Failed to decode {}: {e:#}", req.original_path.display()),
                    )?,
                )
            }
        };
        let rotated: Cow<'_, image::DynamicImage> = match req.rotation % 4 {
            1 => Cow::Owned(decoded.rotate90()),
            2 => Cow::Owned(decoded.rotate180()),
            3 => Cow::Owned(decoded.rotate270()),
            _ => decoded,
        };

        if req.selections.is_empty() {
            return Ok(rotated);
        }
        if req.thumb_w == 0 || req.thumb_h == 0 {
            return Err(anyhow!("save request has selections but no thumbnail dimensions"));
        }
        let fw = rotated.width();
        let fh = rotated.height();
        let sx = fw as f64 / req.thumb_w as f64;
        let sy = fh as f64 / req.thumb_h as f64;
        let mut crops = Vec::new();
        for &(x, y, w, h) in &req.selections {
            let fx = ((x as f64) * sx).round() as u32;
            let fy = ((y as f64) * sy).round() as u32;
            let fwpx = ((w as f64) * sx).round() as u32;
            let fhpx = ((h as f64) * sy).round() as u32;
            if fwpx == 0 || fhpx == 0 {
                continue;
            }
            let cx = fx.min(fw.saturating_sub(1));
            let cy = fy.min(fh.saturating_sub(1));
            let cw = fwpx.min(fw - cx);
            let ch = fhpx.min(fh - cy);
            if cw > 0 && ch > 0 {
                crops.push(rotated.crop_imm(cx, cy, cw, ch));
            }
        }
        if crops.is_empty() {
            return Err(anyhow!("selections too small at full resolution"));
        }
        if crops.len() == 1 {
            Ok(Cow::Owned(crops.remove(0)))
        } else {
            Ok(Cow::Owned(crate::image_utils::combine_crops(crops)))
        }
    }


    fn acquire_budget(budget: &Budget, est: u64) {
        let mut g = budget.0.lock().unwrap();
        // Oversized single jobs still run — blocking forever would
        // deadlock the drain when one image alone exceeds the cap.
        while *g + est > SAVE_MEM_CAP && *g != 0 {
            g = budget.1.wait(g).unwrap();
        }
        *g += est;
    }

    fn release_budget(budget: &Budget, est: u64) {
        let mut g = budget.0.lock().unwrap();
        *g = g.saturating_sub(est);
        budget.1.notify_all();
    }

    fn spawn_saver_thread(
        rx: Arc<Mutex<Receiver<SaveRequest>>>,
        tx: Sender<SaveStatus>,
        budget: Arc<Budget>,
    ) {
        crate::fs_utils::spawn_background(move || {
            loop {
                let req = {
                    let Ok(lock) = rx.lock() else { break };
                    match lock.recv() {
                        Ok(req) => req,
                        Err(_) => break,
                    }
                };
                let est = req.est_bytes.max(1);
                Self::acquire_budget(&budget, est);

                let mut original_size: Option<u64> = None;
                let mut new_size: Option<u64> = None;

                let result = (|| -> Result<()> {
                    // capture original size if possible before backup moves the file
                    if let Ok(meta) = std::fs::metadata(&req.original_path) {
                        original_size = Some(meta.len());
                    }

                    // Decode/transform BEFORE backup moves the source —
                    // thumbnail-only requests re-read `original_path`
                    // inside `produce_output_image`.
                    let output_image = Self::produce_output_image(&req)?;

                    let backed_up_path = backup_original(&req.original_path)?;

                    // Save to temp file first
                    let parent = req
                        .path
                        .parent()
                        .unwrap_or_else(|| std::path::Path::new("."));
                    let temp_dir = prepare_dir(parent, TEMP_DIR)?;
                    let file_name = req.path.file_name().ok_or_else(|| anyhow!("No filename"))?;
                    let temp_path = temp_dir.join(file_name);

                    {
                        let file = std::fs::File::create(&temp_path)?;
                        let writer = std::io::BufWriter::new(file);
                        match req.format {
                            OutputFormat::Jpg => {
                                let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(
                                    writer,
                                    req.quality,
                                );
                                output_image.write_with_encoder(encoder)?;
                            }
                            OutputFormat::Png => {
                                let encoder = image::codecs::png::PngEncoder::new(writer);
                                output_image.write_with_encoder(encoder)?;
                            }
                            OutputFormat::Webp => {
                                let encoder =
                                    image::codecs::webp::WebPEncoder::new_lossless(writer);
                                output_image.write_with_encoder(encoder)?;
                            }
                            OutputFormat::Avif => {
                                let encoder =
                                    AvifEncoder::new_with_speed_quality(writer, 4, req.quality);
                                output_image.write_with_encoder(encoder)?;
                            }
                        }
                    } // Close file

                    // Move to final destination
                    // std::fs::rename(&temp_path, &req.path)?; // We do this later now

                    // Try to copy EXIF/ICC from original to new file
                    // We read the temp file, inject metadata, and write to final path.
                    // If injection fails, we just move the temp file.

                    let copy_metadata = || -> Result<()> {
                        let input_data = std::fs::read(&backed_up_path)?;
                        let temp_data = std::fs::read(&temp_path)?;

                        // Detect input format and extract metadata
                        let (exif, icc) = if let Ok(input_jpeg) =
                            Jpeg::from_bytes(input_data.clone().into())
                        {
                            (input_jpeg.exif(), input_jpeg.icc_profile())
                        } else if let Ok(input_png) = Png::from_bytes(input_data.clone().into()) {
                            (input_png.exif(), input_png.icc_profile())
                        } else if let Ok(input_webp) = WebP::from_bytes(input_data.clone().into()) {
                            (input_webp.exif(), input_webp.icc_profile())
                        } else {
                            (None, None)
                        };

                        if exif.is_none() && icc.is_none() {
                            // No metadata to copy, just move file
                            std::fs::rename(&temp_path, &req.path)?;
                            return Ok(());
                        }

                        // Inject into output
                        let output_bytes = match req.format {
                            OutputFormat::Jpg => {
                                if let Ok(mut out_jpeg) = Jpeg::from_bytes(temp_data.into()) {
                                    if let Some(exif) = exif {
                                        out_jpeg.set_exif(Some(exif));
                                    }
                                    if let Some(icc) = icc {
                                        out_jpeg.set_icc_profile(Some(icc));
                                    }
                                    let mut out = Vec::new();
                                    out_jpeg.encoder().write_to(&mut out)?;
                                    Some(out)
                                } else {
                                    None
                                }
                            }
                            OutputFormat::Png => {
                                if let Ok(mut out_png) = Png::from_bytes(temp_data.into()) {
                                    if let Some(exif) = exif {
                                        out_png.set_exif(Some(exif));
                                    }
                                    if let Some(icc) = icc {
                                        out_png.set_icc_profile(Some(icc));
                                    }
                                    let mut out = Vec::new();
                                    out_png.encoder().write_to(&mut out)?;
                                    Some(out)
                                } else {
                                    None
                                }
                            }
                            OutputFormat::Webp => {
                                if let Ok(mut out_webp) = WebP::from_bytes(temp_data.into()) {
                                    if let Some(exif) = exif {
                                        out_webp.set_exif(Some(exif));
                                    }
                                    if let Some(icc) = icc {
                                        out_webp.set_icc_profile(Some(icc));
                                    }
                                    let mut out = Vec::new();
                                    out_webp.encoder().write_to(&mut out)?;
                                    Some(out)
                                } else {
                                    None
                                }
                            }
                            OutputFormat::Avif => {
                                // img-parts doesn't support AVIF yet?
                                // AVIF is based on ISOBMFF (HEIF). img-parts has some support?
                                // It seems img-parts 0.3 doesn't have explicit AVIF support.
                                // So we skip AVIF metadata copy for now.
                                None
                            }
                        };

                        if let Some(bytes) = output_bytes {
                            std::fs::write(&req.path, bytes)?;
                            std::fs::remove_file(&temp_path)?;
                        } else {
                            std::fs::rename(&temp_path, &req.path)?;
                        }
                        Ok(())
                    };

                    if let Err(e) = copy_metadata() {
                        eprintln!("Failed to copy metadata: {}", e);
                        // Fallback: just move the file if it hasn't been moved yet
                        if temp_path.exists() {
                            std::fs::rename(&temp_path, &req.path)?;
                        }
                    }

                    // capture new file size if possible

                    // capture new file size if possible
                    if let Ok(meta) = std::fs::metadata(&req.path) {
                        new_size = Some(meta.len());
                    }
                    Ok(())
                })();
                Self::release_budget(&budget, est);
                let _ = tx.send(SaveStatus {
                    path: req.path,
                    result,
                    original_size,
                    new_size,
                });
            }
        });
    }

    /// True while `path` is queued for or undergoing a save — the output
    /// file doesn't exist yet (original is moved aside, encode runs), so
    /// readers must not touch it.
    pub fn is_pending(&self, path: &Path) -> bool {
        self.pending_set.contains(path)
    }

    pub fn queue_save(&mut self, request: SaveRequest) -> Result<()> {
        self.pending_saves.push(request.path.clone());
        self.pending_set.insert(request.path.clone());
        self.save_tx
            .send(request)
            .map_err(|e| anyhow!("Failed to send save request: {}", e))
    }

    pub fn check_completions(&mut self) -> Vec<SaveCompletion> {
        let mut completed = Vec::new();
        while let Ok(status) = self.save_status_rx.try_recv() {
            if let Some(idx) = self.pending_saves.iter().position(|p| *p == status.path) {
                self.pending_saves.remove(idx);
            }
            self.pending_set.remove(&status.path);
            let sizes = match (status.original_size, status.new_size) {
                (Some(original), Some(new)) => Some((original, new)),
                _ => None,
            };
            completed.push((status.path, status.result, sizes));
        }
        completed
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;

    fn write_test_image(dir: &std::path::Path, name: &str, w: u32, h: u32) -> PathBuf {
        let mut img = image::RgbImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                img.put_pixel(x, y, image::Rgb([x as u8, y as u8, (x + y) as u8]));
            }
        }
        let p = dir.join(name);
        img.save(&p).unwrap();
        p
    }

    #[test]
    fn crop_scales_thumbnail_coords_to_fullres() {
        let dir = std::env::temp_dir().join(format!("ic-saver-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 100x80 source, displayed as a 50x40 thumbnail — scale factor 2.
        let src = write_test_image(&dir, "src.png", 100, 80);
        let full = image::open(&src).unwrap();
        let req = SaveRequest {
            path: dir.join("out.png"),
            original_path: src.clone(),
            quality: 90,
            format: OutputFormat::Png,
            image: Some(std::sync::Arc::new(full.clone())),
            rotation: 0,
            selections: vec![(10, 5, 20, 15)],
            thumb_w: 50,
            thumb_h: 40,
            est_bytes: 100 * 40 * 4,
        };
        let out = Saver::produce_output_image(&req).unwrap();
        // selection (10,5,20,15) at 2x scale must crop (20,10,40,30) full-res
        assert_eq!((out.width(), out.height()), (40, 30));
        // top-left pixel must equal the source pixel at (20,10)
        let reference = image::open(&src).unwrap();
        let rp = reference.get_pixel(20, 10);
        assert_eq!(out.get_pixel(0, 0), rp);
        // and the bottom-right pixel is source (20+40-1, 10+30-1)
        let rp2 = reference.get_pixel(59, 39);
        assert_eq!(out.get_pixel(39, 29), rp2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rotation_applied_before_crop() {
        let dir = std::env::temp_dir().join(format!("ic-saver-test-rot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 100x50 landscape; CW90 rotation yields 50x100 portrait.
        let src = write_test_image(&dir, "src.png", 100, 50);
        let full = image::open(&src).unwrap();
        let req = SaveRequest {
            path: dir.join("out.png"),
            original_path: src.clone(),
            quality: 90,
            format: OutputFormat::Png,
            image: Some(std::sync::Arc::new(full)),
            rotation: 1,
            selections: vec![(0, 0, 25, 50)],
            thumb_w: 50,
            thumb_h: 100,
            est_bytes: 100 * 100 * 4,
        };
        let out = Saver::produce_output_image(&req).unwrap();
        assert_eq!((out.width(), out.height()), (25, 50));
        // rotated image: pixel (0,0) comes from source (0, 49) hmm — image crate
        // rotate90 is CW: dst(x,y) = src(x, H-1-y) transposed — just verify dims here.
        std::fs::remove_dir_all(&dir).ok();
    }
}
