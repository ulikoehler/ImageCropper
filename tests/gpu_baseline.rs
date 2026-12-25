// GPU JPEG decode+resize regression tests.
//
// Fixtures are vendored under tests/gpu_baseline/ — JPEGs generated ONCE
// with cjpeg (libjpeg-turbo) from the synthetic PPM/PGM sources below.
// Vendoring keeps the tests hermetic: the encoder version that produced
// them no longer matters at test time, and no external tools are needed
// to run the suite.
//
// `dec` is the libjpeg reference hash: `djpeg -pnm` output expanded to
// RGBA (P6 → [r,g,b,255] per pixel; P5 gray → [g,g,g,255]) and fed to
// the `hash()` below — the same byte layout `gpujpeg::decode_rgba`
// returns. gpujpeg must reproduce libjpeg's pixels bit-for-bit.
//
// `rs` entries are gpujpeg's own `resize_rgb` output hashes — pure
// regression goldens (the C++ reference implementation they were
// originally recorded from is gone). Decode correctness is anchored by
// `dec`; resize coverage locks the PIL-exact Lanczos resampler against
// future changes.
//
// REGENERATION PROCEDURE (needs cjpeg+djpeg, i.e. libjpeg-turbo-progs):
//  1. Write the case's source pixels with grad_ppm/photo_ppm/gray_pgm
//     and encode with the cjpeg args noted per group below, e.g.
//       cjpeg -restart 4 -quality 85 -outfile r4_420_photo.jpg in.ppm
//  2. dec hash: `djpeg -pnm fixture.jpg` → parse the P5/P6 raster,
//     expand to RGBA as described above → hash().
//  3. rs hash: `gpujpeg::open(bytes)?.resize_rgb(w, h)` → hash().
use imagecropper::gpujpeg;
use std::hash::Hasher;

fn hash(b: &[u8]) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    h.write(b);
    format!("{:016x}", h.finish())
}

// Synthetic fixture sources — kept for regeneration (step 1 above);
// the tests themselves only read the vendored .jpg files.
#[allow(dead_code)]
fn grad_ppm(w: usize, h: usize) -> Vec<u8> {
    let mut v = format!("P6\n{w} {h}\n255\n").into_bytes();
    for y in 0..h {
        for x in 0..w {
            v.extend_from_slice(&[
                (x * 3 % 256) as u8,
                (y * 5 % 256) as u8,
                ((x * 7 + y * 11) % 256) as u8,
            ]);
        }
    }
    v
}
#[allow(dead_code)]
fn photo_ppm(w: usize, h: usize) -> Vec<u8> {
    let mut v = format!("P6\n{w} {h}\n255\n").into_bytes();
    for y in 0..h {
        for x in 0..w {
            let n = (x * 31 ^ y * 17 ^ (x * y) % 251) % 256;
            let s = if (x / 40 + y / 30) % 2 == 0 { 255 } else { 0 };
            v.extend_from_slice(&[((n + s) / 2) as u8, ((x * 2 + y) % 256) as u8, n as u8]);
        }
    }
    v
}
#[allow(dead_code)]
fn gray_pgm(w: usize, h: usize) -> Vec<u8> {
    let mut v = format!("P5\n{w} {h}\n255\n").into_bytes();
    for i in 0..w * h {
        v.push((i * 7 % 256) as u8);
    }
    v
}

struct Case {
    name: &'static str,
    bytes: &'static [u8],
    dec: &'static str,
    rs: &'static [(&'static str, u32, u32)],
}

fn run_cases(cases: &[Case]) {
    for c in cases {
        let (rgba, _, _) = gpujpeg::decode_rgba(c.bytes).expect("decode_rgba");
        assert_eq!(hash(&rgba), c.dec, "{} decode hash", c.name);
        let s = gpujpeg::open(c.bytes).expect("open");
        for (want, mw, mh) in c.rs {
            let (rgb, _, _) = s.resize_rgb(*mw, *mh).expect("resize_rgb");
            assert_eq!(hash(&rgb), *want, "{} resize {mw}x{mh}", c.name);
        }
    }
}

/// Baseline (SOF0/1) fixtures with restart markers. cjpeg args:
/// r4_420_photo: -restart 4 -quality 85 (photo_ppm 801x601)
/// r8_444_grad:  -restart 8 -quality 95 -sample 1x1 (grad_ppm 640x480)
/// r2_gray:      -restart 2 -quality 90 -grayscale (gray_pgm 300x200)
/// r4_422:       -restart 4 -quality 75 -sample 2x1 (photo_ppm 511x399)
/// r16_small:    -restart 16 -quality 50 (grad_ppm 96x80)
/// r4_420_big:   -restart 4 -quality 88 (photo_ppm 1920x1080)
#[test]
fn baseline_hashes_match_libjpeg() {
    if !gpujpeg::available() {
        eprintln!("gpujpeg unavailable — skipping");
        return;
    }
    run_cases(&[
        Case {
            name: "r4_420_photo",
            bytes: include_bytes!("gpu_baseline/r4_420_photo.jpg"),
            dec: "f79cdaf71d7e50d0",
            rs: &[
                ("e06dd65e27c33cfc", 512, 512),
                ("ec44227df84f0852", 1920, 1920),
                ("038b3bf8edd34cc0", 100, 77),
            ],
        },
        Case {
            name: "r8_444_grad",
            bytes: include_bytes!("gpu_baseline/r8_444_grad.jpg"),
            dec: "7f24b0d45d7b3607",
            rs: &[
                ("07ea15a696777fa9", 512, 512),
                ("d9a5132cda2c6d59", 1920, 1920),
                ("94b4ed6cf01fe833", 100, 77),
            ],
        },
        Case {
            name: "r2_gray",
            bytes: include_bytes!("gpu_baseline/r2_gray.jpg"),
            dec: "c0157952a893d3bf",
            rs: &[
                ("2742733a978aed92", 512, 512),
                ("2742733a978aed92", 1920, 1920),
                ("f039bbe2b3491494", 100, 77),
            ],
        },
        Case {
            name: "r4_422",
            bytes: include_bytes!("gpu_baseline/r4_422.jpg"),
            dec: "adff01e55687aa7a",
            rs: &[
                ("aff734f3cc5cd0c2", 512, 512),
                ("aff734f3cc5cd0c2", 1920, 1920),
                ("4e84cf6c5aef62ec", 100, 77),
            ],
        },
        Case {
            name: "r16_small",
            bytes: include_bytes!("gpu_baseline/r16_small.jpg"),
            dec: "cce9b18f0dc992c9",
            rs: &[
                ("5dba26a3e11b3e8a", 512, 512),
                ("5dba26a3e11b3e8a", 1920, 1920),
                ("abc5e189e1f91bdf", 100, 77),
            ],
        },
        Case {
            name: "r4_420_big",
            bytes: include_bytes!("gpu_baseline/r4_420_big.jpg"),
            dec: "d6f997a912688915",
            rs: &[
                ("2e28d9e79e2eb532", 512, 512),
                ("16db9b1fdc1306d9", 1920, 1920),
                ("f54c7548c07c6b1e", 100, 77),
            ],
        },
    ]);
}

/// Progressive (SOF2) fixtures — same sources and quantized coefficients
/// as the baseline cases, packaged as multi-scan spectral-selection /
/// successive-approximation scans, so `dec`/`rs` match the baseline
/// counterparts: a built-in cross-check that the progressive scan
/// machinery reproduces identical pixels. cjpeg args = baseline args plus
/// -progressive (prog_444_grad uses -restart 2, prog_420_big -restart 8,
/// prog_small -restart 2 — matching the original fixture set).
#[test]
fn progressive_hashes_match_libjpeg() {
    if !gpujpeg::available() {
        eprintln!("gpujpeg unavailable — skipping");
        return;
    }
    let cases = [
        Case {
            name: "prog_420_photo",
            bytes: include_bytes!("gpu_baseline/prog_420_photo.jpg"),
            dec: "f79cdaf71d7e50d0",
            rs: &[
                ("e06dd65e27c33cfc", 512, 512),
                ("ec44227df84f0852", 1920, 1920),
                ("038b3bf8edd34cc0", 100, 77),
            ],
        },
        Case {
            name: "prog_444_grad",
            bytes: include_bytes!("gpu_baseline/prog_444_grad.jpg"),
            dec: "7f24b0d45d7b3607",
            rs: &[
                ("07ea15a696777fa9", 512, 512),
                ("d9a5132cda2c6d59", 1920, 1920),
                ("94b4ed6cf01fe833", 100, 77),
            ],
        },
        Case {
            name: "prog_gray",
            bytes: include_bytes!("gpu_baseline/prog_gray.jpg"),
            dec: "c0157952a893d3bf",
            rs: &[
                ("2742733a978aed92", 512, 512),
                ("2742733a978aed92", 1920, 1920),
                ("f039bbe2b3491494", 100, 77),
            ],
        },
        Case {
            name: "prog_422",
            bytes: include_bytes!("gpu_baseline/prog_422.jpg"),
            dec: "adff01e55687aa7a",
            rs: &[
                ("aff734f3cc5cd0c2", 512, 512),
                ("aff734f3cc5cd0c2", 1920, 1920),
                ("4e84cf6c5aef62ec", 100, 77),
            ],
        },
        Case {
            name: "prog_small",
            bytes: include_bytes!("gpu_baseline/prog_small.jpg"),
            dec: "cce9b18f0dc992c9",
            rs: &[
                ("5dba26a3e11b3e8a", 512, 512),
                ("5dba26a3e11b3e8a", 1920, 1920),
                ("abc5e189e1f91bdf", 100, 77),
            ],
        },
        Case {
            name: "prog_420_big",
            bytes: include_bytes!("gpu_baseline/prog_420_big.jpg"),
            dec: "d6f997a912688915",
            rs: &[
                ("2e28d9e79e2eb532", 512, 512),
                ("16db9b1fdc1306d9", 1920, 1920),
                ("f54c7548c07c6b1e", 100, 77),
            ],
        },
    ];
    for c in &cases {
        assert!(
            c.bytes.windows(2).any(|w| w == [0xFF, 0xC2]),
            "{} not SOF2",
            c.name
        );
    }
    run_cases(&cases);
}

/// DRI=0 fixtures (no restart markers — the common real-world case).
/// The survey pass splits each serial scan into virtual 256-MCU
/// intervals with host-recorded decoder state; progressive DRI=0 files
/// additionally exercise the deferred AC-refine survey (coef readback
/// between submits). Same sources + quality => same coefficients =>
/// same `dec`/`rs` as the restart-marker counterparts.
/// cjpeg args: baseline args minus -restart; norst_prog*/norst_photo
/// add -progressive where noted.
#[test]
fn dri0_hashes_match_libjpeg() {
    if !gpujpeg::available() {
        eprintln!("gpujpeg unavailable — skipping");
        return;
    }
    let cases = [
        Case {
            name: "norst_photo",
            bytes: include_bytes!("gpu_baseline/norst_photo.jpg"),
            dec: "f79cdaf71d7e50d0",
            rs: &[
                ("e06dd65e27c33cfc", 512, 512),
                ("ec44227df84f0852", 1920, 1920),
                ("038b3bf8edd34cc0", 100, 77),
            ],
        },
        Case {
            name: "norst_grad444",
            bytes: include_bytes!("gpu_baseline/norst_grad444.jpg"),
            dec: "7f24b0d45d7b3607",
            rs: &[
                ("07ea15a696777fa9", 512, 512),
                ("d9a5132cda2c6d59", 1920, 1920),
                ("94b4ed6cf01fe833", 100, 77),
            ],
        },
        Case {
            name: "norst_gray",
            bytes: include_bytes!("gpu_baseline/norst_gray.jpg"),
            dec: "c0157952a893d3bf",
            rs: &[
                ("2742733a978aed92", 512, 512),
                ("2742733a978aed92", 1920, 1920),
                ("f039bbe2b3491494", 100, 77),
            ],
        },
        Case {
            name: "norst_prog",
            bytes: include_bytes!("gpu_baseline/norst_prog.jpg"),
            dec: "f79cdaf71d7e50d0",
            rs: &[
                ("e06dd65e27c33cfc", 512, 512),
                ("ec44227df84f0852", 1920, 1920),
                ("038b3bf8edd34cc0", 100, 77),
            ],
        },
        Case {
            name: "norst_prog_big",
            bytes: include_bytes!("gpu_baseline/norst_prog_big.jpg"),
            dec: "d6f997a912688915",
            rs: &[
                ("2e28d9e79e2eb532", 512, 512),
                ("16db9b1fdc1306d9", 1920, 1920),
                ("f54c7548c07c6b1e", 100, 77),
            ],
        },
    ];
    for c in &cases {
        assert!(
            !c.bytes.windows(2).any(|w| w == [0xFF, 0xDD]),
            "{} unexpectedly has a DRI marker",
            c.name
        );
    }
    run_cases(&cases);
}
