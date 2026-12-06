use imagecropper::fs_utils::*;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use tempfile::tempdir;

mod common;
use common::with_temp_workdir;

#[test]
fn collect_images_includes_supported_extensions() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let supported = ["image1.png", "photo.jpg", "scan.JPEG", "pic.TiF"]; // mix of cases
    for name in supported {
        fs::write(root.join(name), []).unwrap();
    }
    let unsupported = ["doc.txt", "movie.mp4", "README"]; // should be ignored
    for name in unsupported {
        fs::write(root.join(name), []).unwrap();
    }

    let mut files = collect_images(&[root.to_path_buf()], false).unwrap();
    files.sort();

    let mut expected: Vec<_> = supported.iter().map(|n| root.join(n)).collect();
    expected.sort();
    assert_eq!(files, expected);
}

#[test]
fn collect_images_respects_recursive_flag() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("subdir")).unwrap();
    fs::write(root.join("subdir/image.png"), []).unwrap();

    // non-recursive should not find the nested file
    let mut nonrec = collect_images(&[root.to_path_buf()], false).unwrap();
    nonrec.sort();
    assert!(nonrec.is_empty());

    // recursive should find it
    let mut rec = collect_images(&[root.to_path_buf()], true).unwrap();
    rec.sort();
    assert_eq!(rec, vec![root.join("subdir/image.png")]);
}

#[test]
fn collect_images_skips_reserved_dirs_recursively() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("keep.png"), []).unwrap();
    for reserved in [TRASH_DIR, ORIGINALS_DIR, TEMP_DIR, PREVIEWS_DIR] {
        let dir = root.join(reserved);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("hidden.png"), []).unwrap();
    }
    // A non-reserved dir containing a nested reserved dir
    let nested = root.join("sub").join(TRASH_DIR);
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("deep.png"), []).unwrap();

    let files = collect_images(&[root.to_path_buf()], true).unwrap();
    assert_eq!(files, vec![root.join("keep.png")]);
}

#[test]
fn collect_images_scans_reserved_dir_when_listed_as_source() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let trash = root.join(TRASH_DIR);
    fs::create_dir(&trash).unwrap();
    fs::write(trash.join("trashed.png"), []).unwrap();
    let sub = trash.join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("deep.png"), []).unwrap();

    let mut nonrec = collect_images(&[trash.clone()], false).unwrap();
    nonrec.sort();
    assert_eq!(nonrec, vec![trash.join("trashed.png")]);

    let mut rec = collect_images(&[trash.clone()], true).unwrap();
    rec.sort();
    assert_eq!(rec, vec![sub.join("deep.png"), trash.join("trashed.png")]);
}

#[test]
fn collect_images_errors_for_missing_directory() {
    let missing = Path::new("/does/not/exist");
    let err = collect_images(&[missing.to_path_buf()], false).unwrap_err();
    assert!(err.to_string().contains("does not exist"));
}

#[test]
fn prepare_dir_creates_nested_directories() {
    let tmp = tempdir().unwrap();
    let created = prepare_dir(tmp.path(), "nested/a/b").unwrap();
    assert!(created.exists());
    assert!(created.is_dir());
}

#[test]
fn move_with_unique_name_avoids_overwrites() {
    let tmp = tempdir().unwrap();
    let target_dir = tmp.path().join("target");
    fs::create_dir(&target_dir).unwrap();
    let existing = target_dir.join("image.png");
    fs::write(&existing, b"a").unwrap();

    let source = tmp.path().join("image.png");
    fs::write(&source, b"b").unwrap();

    move_with_unique_name(&source, &target_dir).unwrap();

    let moved_files: Vec<_> = fs::read_dir(&target_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(moved_files.len(), 2);
    assert!(moved_files.iter().any(|p| p == &existing));
    assert!(moved_files
        .iter()
        .any(|p| p.file_name().unwrap() == "image.1.png"));
}

#[test]
fn move_with_unique_name_crosses_filesystems() {
    // rename(2) fails with EXDEV across mounts — the move must fall
    // back to copy+remove. /dev/shm (tmpfs) and the target tmpdir
    // (repo filesystem) are on different devices on typical dev
    // machines; skip when they aren't.
    use std::os::unix::fs::MetadataExt;
    let src_root = Path::new("/dev/shm");
    let dst_root = Path::new(env!("CARGO_TARGET_TMPDIR"));
    if fs::metadata(src_root).unwrap().dev() == fs::metadata(dst_root).unwrap().dev() {
        eprintln!("skipping: source and target share a filesystem");
        return;
    }
    let tag = format!("ic-mv-xdev-{}", std::process::id());
    let src_dir = src_root.join(&tag);
    let dst_dir = dst_root.join(&tag);
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();

    let source = src_dir.join("photo.jpg");
    fs::write(&source, b"payload").unwrap();
    let mtime = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    fs::File::options()
        .write(true)
        .open(&source)
        .unwrap()
        .set_modified(mtime)
        .unwrap();

    let moved = move_with_unique_name(&source, &dst_dir).unwrap();
    assert!(!source.exists());
    assert_eq!(moved, dst_dir.join("photo.jpg"));
    assert_eq!(fs::read(&moved).unwrap(), b"payload");
    assert_eq!(
        fs::metadata(&moved).unwrap().modified().unwrap(),
        mtime,
        "cross-device move must preserve mtime"
    );

    let _ = fs::remove_dir_all(&src_dir);
    let _ = fs::remove_dir_all(&dst_dir);
}

#[test]
fn split_name_handles_extensions_and_plain_names() {
    let (stem, ext) = split_name(OsStr::new("photo.avif"));
    assert_eq!(stem, "photo");
    assert_eq!(ext.as_deref(), Some("avif"));

    let (stem, ext) = split_name(OsStr::new("archive"));
    assert_eq!(stem, "archive");
    assert!(ext.is_none());
}

#[test]
fn unique_destination_uses_first_free_number() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("image.png"), []).unwrap();
    fs::write(dir.join("image.1.png"), []).unwrap();
    // .3 exists but .2 is free — the first free number wins.
    fs::write(dir.join("image.3.png"), []).unwrap();
    let candidate = unique_destination(dir, OsStr::new("image.png"));
    assert_eq!(candidate.file_name().unwrap(), "image.2.png");
}

#[test]
fn backup_original_moves_file_to_originals_dir() {
    with_temp_workdir(|cwd| {
        let source = cwd.join("sample.png");
        fs::write(&source, b"data").unwrap();
        backup_original(&source).unwrap();
        assert!(!source.exists());
        let originals = cwd.join(ORIGINALS_DIR);
        assert!(originals.exists());
        assert_eq!(fs::read_dir(&originals).unwrap().count(), 1);
    });
}

#[test]
fn collect_images_handles_multiple_paths_and_mixed_inputs() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    // Create structure:
    // root/
    //   dir1/
    //     img1.png
    //   dir2/
    //     img2.jpg
    //   img3.avif

    let dir1 = root.join("dir1");
    fs::create_dir(&dir1).unwrap();
    fs::write(dir1.join("img1.png"), []).unwrap();

    let dir2 = root.join("dir2");
    fs::create_dir(&dir2).unwrap();
    fs::write(dir2.join("img2.jpg"), []).unwrap();

    let img3 = root.join("img3.avif");
    fs::write(&img3, []).unwrap();

    // Test 1: Multiple directories
    let paths = vec![dir1.clone(), dir2.clone()];
    let mut files = collect_images(&paths, false).unwrap();
    files.sort();
    assert_eq!(files, vec![dir1.join("img1.png"), dir2.join("img2.jpg")]);

    // Test 2: Mixed directory and file
    let paths = vec![dir1.clone(), img3.clone()];
    let mut files = collect_images(&paths, false).unwrap();
    files.sort();
    assert_eq!(files, vec![dir1.join("img1.png"), img3.clone()]);

    // Test 3: Just files
    let paths = vec![dir1.join("img1.png"), img3.clone()];
    let mut files = collect_images(&paths, false).unwrap();
    files.sort();
    assert_eq!(files, vec![dir1.join("img1.png"), img3.clone()]);
}

#[test]
fn collect_images_with_glob_filters_applies_blacklist_and_whitelist_precedence() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("keep-me.png"), []).unwrap();
    fs::write(root.join("skip-me.png"), []).unwrap();
    fs::write(root.join("other.jpg"), []).unwrap();

    let whitelist = vec!["**/keep-me.png".to_string()];
    let blacklist = vec!["**/*.png".to_string()];
    let filter = PathFilter::compile(FilterSyntax::Glob, &whitelist, &blacklist)
        .unwrap()
        .unwrap();

    let mut files =
        collect_images_with_filter(&[root.to_path_buf()], false, Some(&filter)).unwrap();
    files.sort();

    // The whitelist overrides the blacklist for keep-me.png and restricts
    // the allowed set, so other.jpg (not whitelisted) is excluded too.
    assert_eq!(files, vec![root.join("keep-me.png")]);
}

#[test]
fn collect_images_with_whitelist_only_includes_matching_paths() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("photo.jpg"), []).unwrap();
    fs::write(root.join("image.avif"), []).unwrap();
    fs::write(root.join("pic.png"), []).unwrap();

    let whitelist = vec!["*.jpg".to_string()];
    let filter = PathFilter::compile(FilterSyntax::Glob, &whitelist, &[])
        .unwrap()
        .unwrap();

    let files = collect_images_with_filter(&[root.to_path_buf()], false, Some(&filter)).unwrap();

    assert_eq!(files, vec![root.join("photo.jpg")]);
}

#[test]
fn collect_images_with_regex_blacklist_excludes_matching_paths() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join("nested")).unwrap();
    fs::write(root.join("nested/skip.png"), []).unwrap();
    fs::write(root.join("nested/keep.jpg"), []).unwrap();

    let blacklist = vec![r".*/skip\.(png|jpg)$".to_string()];
    let filter = PathFilter::compile(FilterSyntax::Regex, &[], &blacklist)
        .unwrap()
        .unwrap();

    let files = collect_images_with_filter(&[root.to_path_buf()], true, Some(&filter)).unwrap();

    assert_eq!(files, vec![root.join("nested/keep.jpg")]);
}

#[test]
fn scan_sweep_removes_previews_of_imageless_dirs() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    // Stale caches in a dir that no longer holds images.
    let stale = root.join("stale");
    let pdir = stale.join(PREVIEWS_DIR);
    fs::create_dir_all(&pdir).unwrap();
    fs::write(pdir.join("thumbs.pack"), b"junk").unwrap();
    fs::write(pdir.join("old.jpg"), b"junk").unwrap();
    // A dir with images keeps its previews.
    let live = root.join("live");
    fs::create_dir(&live).unwrap();
    fs::write(live.join("img.png"), []).unwrap();
    let live_pdir = live.join(PREVIEWS_DIR);
    fs::create_dir(&live_pdir).unwrap();
    fs::write(live_pdir.join("thumbs.pack"), b"junk").unwrap();

    collect_images(&[root.to_path_buf()], true).unwrap();

    assert!(!pdir.exists(), "imageless dir's previews dir must go");
    assert!(live_pdir.join("thumbs.pack").exists());
}

#[test]
fn scan_sweep_removes_files_pack_of_empty_root() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    // Snapshot from a previous scan — the images are gone now.
    files_pack::save(
        root,
        &[(
            root.to_path_buf(),
            "gone.png".to_string(),
            1,
            1,
            0,
            0,
        )],
    );
    assert!(files_pack::pack_path(root).exists());

    collect_images(&[root.to_path_buf()], true).unwrap();
    assert!(!files_pack::pack_path(root).exists());
}

#[test]
fn scan_sweep_keeps_files_pack_with_live_subdir_records() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("img.png"), []).unwrap();
    // Snapshot covering the subdir — a non-recursive scan can't see it.
    files_pack::save(
        root,
        &[(sub.clone(), "img.png".to_string(), 0, 0, 0, 0)],
    );
    // Root's own previews dir holds a stale thumbs.pack plus the pack
    // (files_pack::save already created the dir).
    let pdir = root.join(PREVIEWS_DIR);
    fs::write(pdir.join("thumbs.pack"), b"junk").unwrap();

    collect_images(&[root.to_path_buf()], false).unwrap();

    assert!(
        files_pack::pack_path(root).exists(),
        "live subdir records must survive a flat scan"
    );
    assert!(!pdir.join("thumbs.pack").exists());
    assert!(pdir.exists(), "files.pack keeps the previews dir alive");
}

/// Write a minimal `files.pack` ("ICF4") with one dir record whose mtime
/// is 0 — permanently stale regardless of filesystem timestamp
/// granularity.
fn write_stale_files_pack(root: &Path, dir: &Path, name: &str) {
    let mut buf = Vec::new();
    buf.extend_from_slice(&0x34_46_43_49u32.to_le_bytes()); // MAGIC "ICF4"
    buf.extend_from_slice(&1u32.to_le_bytes()); // dir count
    let ds = dir.to_string_lossy();
    buf.extend_from_slice(&(ds.len() as u16).to_le_bytes());
    buf.extend_from_slice(ds.as_bytes());
    buf.extend_from_slice(&0u128.to_le_bytes()); // mtime → never matches
    buf.push(1); // leaf
    buf.extend_from_slice(&1u32.to_le_bytes()); // file count
    buf.extend_from_slice(&(name.len() as u16).to_le_bytes());
    buf.extend_from_slice(name.as_bytes());
    buf.extend_from_slice(&0u64.to_le_bytes()); // len
    buf.extend_from_slice(&0u64.to_le_bytes()); // sig
    buf.extend_from_slice(&0u32.to_le_bytes()); // w
    buf.extend_from_slice(&0u32.to_le_bytes()); // h
    let pdir = root.join(PREVIEWS_DIR);
    fs::create_dir_all(&pdir).unwrap();
    fs::write(files_pack::pack_path(root), &buf).unwrap();
}

#[test]
fn scan_sweep_drops_files_pack_once_subdir_records_stale() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("img.png"), []).unwrap();
    write_stale_files_pack(root, &sub, "img.png");

    collect_images(&[root.to_path_buf()], false).unwrap();
    assert!(!files_pack::pack_path(root).exists());
}

#[test]
fn format_savings_summary_reports_savings_and_growth() {
    let mut stats = ConversionStats::default();
    stats.record(4096, 1024);
    assert_eq!(
        format_savings_summary(&stats),
        "Total conversion savings: 3.0 KB (4.0 KB -> 1.0 KB) in 1 file(s) (re)saved; per file min/avg/max: 3.0 KB / 3.0 KB / 3.0 KB"
    );

    let mut stats = ConversionStats::default();
    stats.record(1024, 4096);
    assert_eq!(
        format_savings_summary(&stats),
        "Total conversion size increase: 3.0 KB (1.0 KB -> 4.0 KB) in 1 file(s) (re)saved; per file min/avg/max: -3.0 KB / -3.0 KB / -3.0 KB"
    );
}

#[test]
fn format_savings_summary_reports_per_file_min_max() {
    let mut stats = ConversionStats::default();
    stats.record(4096, 1024); // saved 3.0 KB
    stats.record(2048, 2048); // saved 0 B
    stats.record(1024, 2048); // grew by 1.0 KB
    let s = format_savings_summary(&stats);
    assert!(s.contains("in 3 file(s) (re)saved"));
    assert!(
        s.contains("per file min/avg/max: -1.0 KB / 682 B / 3.0 KB"),
        "got: {s}"
    );
}

#[test]
fn format_deletion_summary_reports_count_and_bytes() {
    assert_eq!(
        format_deletion_summary(0, 0),
        "Total deleted: 0 file(s) (0 B)"
    );
    assert_eq!(
        format_deletion_summary(3, 2048),
        "Total deleted: 3 file(s) (2.0 KB)"
    );
    assert_eq!(
        format_move_summary(2, 512),
        "Total moved: 2 file(s) (512 B)"
    );
}

#[test]
fn format_overall_summary_combines_both() {
    let mut stats = ConversionStats::default();
    stats.record(4096, 1024);
    let s = format_overall_summary(&stats, 2, 512);
    assert!(s.contains("Total conversion savings"));
    assert!(s.contains("Total deleted: 2 file(s)"));
    let none = format_overall_summary(&ConversionStats::default(), 0, 0);
    assert_eq!(none, "No operations performed");
}
