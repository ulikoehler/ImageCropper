//! Multi-client differential updates: every subscriber sees the same
//! `manifest-patch` events for upserts, tombstone removals and resyncs —
//! the mechanism that keeps simultaneous clients coherent without reloads.

use imagecropper::server::manifest::ManifestPatch;
use imagecropper::server::{ServeMode, ServerState};

mod common;
use common::{solid_image, write_image};

fn recv_patch(
    rx: &mut tokio::sync::broadcast::Receiver<imagecropper::server::ServerEvent>,
) -> ManifestPatch {
    // Drain until a manifest-patch event arrives (thumb-ready etc. skipped).
    for _ in 0..64 {
        let imagecropper::server::ServerEvent::Json(json) =
            rx.try_recv().expect("expected manifest-patch event");
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        if v["ev"] == "manifest-patch" {
            return serde_json::from_value(v["patch"].clone()).unwrap();
        }
    }
    panic!("no manifest-patch in event stream");
}

#[test]
fn rescan_keeps_ids_stable_and_never_resyncs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for name in ["a.png", "b.png", "c.png", "d.png"] {
        write_image(root.join(name), &solid_image(12, 8, [7, 7, 7, 255]));
    }
    let state = ServerState::new(
        vec![
            root.join("a.png"),
            root.join("b.png"),
            root.join("c.png"),
            root.join("d.png"),
        ],
        vec![root.to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        2,
        None,
        4096,
        None,
        false,
    );
    let ids_before: Vec<u32> = ["a.png", "b.png", "c.png", "d.png"]
        .iter()
        .map(|n| state.position_of(&root.join(n)).expect("position"))
        .collect();
    let mut rx = state.events.subscribe();

    // b.png vanishes from disk; a rescan (fs-watch) reports the rest.
    std::fs::remove_file(root.join("b.png")).unwrap();
    state.rebuild_manifest_diff(
        vec![
            root.join("a.png"),
            root.join("c.png"),
            root.join("d.png"),
        ],
        &[root.to_path_buf()],
        true,
    );

    // The surviving files kept their ids — clients keep their thumbnails,
    // wants and selection. Only the vanished one is tombstoned.
    for (i, name) in ["a.png", "c.png", "d.png"].iter().enumerate() {
        let idx = [0usize, 2, 3][i];
        assert_eq!(
            state.position_of(&root.join(name)),
            Some(ids_before[idx]),
            "{name} must keep its id across a rescan"
        );
    }
    assert_eq!(state.position_of(&root.join("b.png")), None);

    let patch = recv_patch(&mut rx);
    assert!(!patch.resync, "a rescan must never force a full resync");
    assert!(patch.remove.contains(&ids_before[1]), "b must be tombstoned");
}

#[test]
fn rescan_appends_new_files_without_touching_existing_ids() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_image(root.join("a.png"), &solid_image(10, 10, [1, 1, 1, 255]));
    write_image(root.join("b.png"), &solid_image(10, 10, [2, 2, 2, 255]));
    let state = ServerState::new(
        vec![root.join("a.png"), root.join("b.png")],
        vec![root.to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        2,
        None,
        4096,
        None,
        false,
    );
    let a_id = state.position_of(&root.join("a.png")).unwrap();

    write_image(root.join("new.png"), &solid_image(10, 10, [3, 3, 3, 255]));
    state.rebuild_manifest_diff(
        vec![
            root.join("a.png"),
            root.join("b.png"),
            root.join("new.png"),
        ],
        &[root.to_path_buf()],
        true,
    );

    assert_eq!(state.position_of(&root.join("a.png")), Some(a_id));
    let new_id = state.position_of(&root.join("new.png")).expect("appended");
    assert!(new_id > a_id, "new files append after existing ids");
}

#[test]
fn upsert_and_remove_broadcast_to_all_subscribers() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_image(root.join("a.png"), &solid_image(10, 10, [1, 2, 3, 255]));

    // Empty manifest — as a streaming server starts.
    let state = ServerState::new(
        Vec::new(),
        vec![root.to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        2,
        None,
        4096,
        None,
        false,
    );

    // Two "clients" subscribed simultaneously.
    let mut rx1 = state.events.subscribe();
    let mut rx2 = state.events.subscribe();

    // Upsert: both subscribers get the identical patch, id 0.
    state.upsert_files(vec![(root.join("a.png"), None)]);
    for rx in [&mut rx1, &mut rx2] {
        let patch = recv_patch(rx);
        assert_eq!(patch.upsert.len(), 1);
        assert_eq!(patch.upsert[0].id, 0);
        assert_eq!(patch.upsert[0].name, "a.png");
        assert!(!patch.resync);
    }
    assert_eq!(state.item_count(), 1);
    assert_eq!(state.position_of(&root.join("a.png")), Some(0));

    // Second file appends at id 1 — positional, both clients patched.
    write_image(root.join("b.png"), &solid_image(5, 5, [9, 9, 9, 255]));
    state.upsert_files(vec![(root.join("b.png"), None)]);
    for rx in [&mut rx1, &mut rx2] {
        let patch = recv_patch(rx);
        assert_eq!(patch.upsert.len(), 1);
        assert_eq!(patch.upsert[0].id, 1);
    }

    // Remove: tombstone patch — the id stays positional (items[0] remains).
    state.remove_ids(&[0]);
    for rx in [&mut rx1, &mut rx2] {
        let patch = recv_patch(rx);
        assert_eq!(patch.remove, vec![0]);
    }
    {
        let m = state.manifest.read().unwrap();
        assert_eq!(m.items.len(), 2, "tombstone keeps positional id");
        assert!(m.items[0].removed);
        assert!(m.path_of(0).is_none());
        assert_eq!(m.path_of(1).unwrap(), root.join("b.png"));
    }
}

#[test]
fn marked_for_deletion_stays_out_of_rebuilds_and_upserts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_image(root.join("a.png"), &solid_image(10, 10, [1, 2, 3, 255]));
    let path_a = root.join("a.png");

    let state = ServerState::new(
        vec![path_a.clone()],
        vec![root.to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        1,
        None,
        4096,
        None,
        false,
    );
    let mut rx = state.events.subscribe();

    // Dispatch a delete and eagerly tombstone it, as the /data handler does.
    let sig = imagecropper::fs_utils::previews::preview_sig_u64(&path_a).unwrap();
    state.actions.dispatch(
        1,
        imagecropper::server::Action::Delete { id: 0, sig },
        path_a.clone(),
    );
    state.remove_path(&path_a);

    assert!(state.actions.is_pending(&path_a));
    {
        let m = state.manifest.read().unwrap();
        assert!(m.items[0].removed, "queued delete is tombstoned eagerly");
        assert!(m.path_of(0).is_none());
    }

    // A rescan while the delete is still queued must not resurrect it.
    state.rebuild_manifest(vec![path_a.clone()], &[root.to_path_buf()]);
    {
        let m = state.manifest.read().unwrap();
        assert!(m.items.is_empty(), "pending deletes stay out of rebuilds");
    }
    // Nor may a (stray) upsert re-add it.
    assert_eq!(state.upsert_files(vec![(path_a.clone(), None)]), 0);

    // Once the worker finishes, the path is no longer marked pending.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let done = state.actions.poll();
        if !done.is_empty() {
            assert!(done[0].ok, "delete failed: {:?}", done[0].error);
            break;
        }
        assert!(std::time::Instant::now() < deadline, "action timed out");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!state.actions.is_pending(&path_a));
    assert!(!path_a.exists());
    let _ = rx; // silence: subscription kept so events had a receiver
}

#[test]
fn restore_path_revives_a_failed_delete() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_image(root.join("a.png"), &solid_image(10, 10, [4, 5, 6, 255]));
    let path_a = root.join("a.png");

    let state = ServerState::new(
        vec![path_a.clone()],
        vec![root.to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        1,
        None,
        4096,
        None,
        false,
    );
    let mut rx = state.events.subscribe();
    state.remove_path(&path_a);
    {
        let m = state.manifest.read().unwrap();
        assert!(m.items[0].removed);
    }
    let patch = recv_patch(&mut rx);
    assert_eq!(patch.remove, vec![0], "tombstone broadcasts a remove patch");

    // Failed action → the file is still there → the tombstone is undone
    // and an upsert patch makes the item live again.
    state.restore_path(&path_a);
    {
        let m = state.manifest.read().unwrap();
        assert!(!m.items[0].removed, "restored item is live");
        assert_eq!(m.path_of(0).unwrap(), path_a);
        assert_eq!(m.position_of(&path_a), Some(0));
    }
    let patch = recv_patch(&mut rx);
    assert_eq!(patch.upsert.len(), 1);
    assert_eq!(patch.upsert[0].id, 0);
    assert!(!patch.upsert[0].removed);

    // Restoring a path that was compacted out by a rescan re-appends it.
    state.remove_path(&path_a);
    state.rebuild_manifest(vec![], &[root.to_path_buf()]);
    state.restore_path(&path_a);
    {
        let m = state.manifest.read().unwrap();
        assert_eq!(m.items.len(), 1, "restore re-adds a compacted slot");
        assert!(!m.items[0].removed);
        assert_eq!(m.path_of(0).unwrap(), path_a);
    }
}

/// A delete/move that fails because the source can't even be stat'ed
/// must not resurrect the tombstone: for the user the file is gone, so
/// the manifest evicts it permanently rather than restoring a dead tile.
#[test]
fn failed_delete_on_vanished_file_evicts_instead_of_restoring() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_image(root.join("a.png"), &solid_image(10, 10, [4, 5, 6, 255]));
    let path_a = root.join("a.png");

    let state = ServerState::new(
        vec![path_a.clone()],
        vec![root.to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        1,
        None,
        4096,
        None,
        false,
    );
    let _rx = state.events.subscribe();

    // Eager tombstone, exactly as the /data dispatch does — then the
    // file vanishes before the worker gets to it.
    state.remove_path(&path_a);
    std::fs::remove_file(&path_a).unwrap();
    {
        let m = state.manifest.read().unwrap();
        assert!(m.items[0].removed);
    }

    assert!(
        state.evict_if_unreadable(&path_a),
        "unstat'able source must evict"
    );
    {
        let m = state.manifest.read().unwrap();
        assert!(m.items[0].removed, "eviction keeps the tombstone");
        assert!(m.path_of(0).is_none());
    }
    // A rescan while the file stays missing must not bring it back.
    state.rebuild_manifest(vec![path_a.clone()], &[root.to_path_buf()]);
    assert!(state.manifest.read().unwrap().items.is_empty());
}

/// The same failure on a file that is still perfectly readable must NOT
/// evict — the restore path stays responsible for reviving the tile.
#[test]
fn evict_if_unreadable_leaves_live_files_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_image(root.join("a.png"), &solid_image(10, 10, [4, 5, 6, 255]));
    let path_a = root.join("a.png");

    let state = ServerState::new(
        vec![path_a.clone()],
        vec![root.to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        1,
        None,
        4096,
        None,
        false,
    );
    state.remove_path(&path_a);
    assert!(
        !state.evict_if_unreadable(&path_a),
        "readable source must not evict"
    );
    state.restore_path(&path_a);
    let m = state.manifest.read().unwrap();
    assert!(!m.items[0].removed, "restore revives the live tile");
    assert_eq!(m.path_of(0).unwrap(), path_a);
}

#[test]
fn finish_scan_broadcasts_resync_patch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // Names order differently under filename sort vs append order.
    write_image(root.join("z.png"), &solid_image(8, 8, [0, 0, 0, 255]));
    write_image(root.join("a.png"), &solid_image(8, 8, [0, 0, 0, 255]));

    let state = ServerState::new(
        Vec::new(),
        vec![root.to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        1,
        None,
        4096,
        None,
        false,
    );
    let mut rx = state.events.subscribe();

    // Files discovered in reverse alphabetical order (filesystem order).
    state.upsert_files(vec![(root.join("z.png"), None), (root.join("a.png"), None)]);
    let _ = recv_patch(&mut rx);

    // Finish: final sort reassigns ids → resync patch carries everything.
    state.finish_scan(imagecropper::cli::SortOrder::Filename, false);
    let patch = recv_patch(&mut rx);
    assert!(patch.resync, "finish_scan must emit a resync patch");
    assert_eq!(patch.upsert.len(), 2);
    assert_eq!(patch.upsert[0].name, "a.png", "sorted order");
    assert_eq!(patch.upsert[1].name, "z.png");
    // Server state agrees.
    let m = state.manifest.read().unwrap();
    assert_eq!(m.items[0].name, "a.png");
    assert_eq!(m.path_of(0).unwrap(), root.join("a.png"));
}

/// A delete that already landed must not come back when a rescan that was
/// started *before* the rename delivers its (stale) listing. This is what
/// made already-deleted files reappear in the web UI.
#[test]
fn a_completed_delete_stays_gone_through_stale_rescans() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path_a = root.join("a.png");
    write_image(&path_a, &solid_image(10, 10, [7, 8, 9, 255]));

    let state = ServerState::new(
        vec![path_a.clone()],
        vec![root.to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        1,
        None,
        4096,
        None,
        false,
    );
    assert_eq!(state.item_count(), 1);

    // Eager tombstone (as /data does on CL_ACTION), then the rename lands.
    state.remove_path(&path_a);
    std::fs::remove_file(&path_a).unwrap();

    // Stale listing from a scan that enumerated the directory earlier.
    state.rebuild_manifest(vec![path_a.clone()], &[root.to_path_buf()]);
    assert!(
        state.manifest.read().unwrap().items.is_empty(),
        "a departed path must not be re-listed"
    );

    // Nor may a late scan-feeder batch re-add it.
    assert_eq!(state.upsert_files(vec![(path_a.clone(), None)]), 0);
    assert_eq!(state.position_of(&path_a), None);

    // A genuinely new file at the same path is listed again.
    write_image(&path_a, &solid_image(12, 12, [1, 1, 1, 255]));
    assert_eq!(
        state.upsert_files(vec![(path_a.clone(), None)]),
        1,
        "a re-created file is new content, not the deleted one"
    );
    assert!(state.position_of(&path_a).is_some());
}

#[test]
fn rescan_mid_insert_resyncs_into_sorted_order() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for name in ["a.png", "z.png"] {
        write_image(root.join(name), &solid_image(10, 10, [1, 1, 1, 255]));
    }
    let state = ServerState::new(
        vec![root.join("a.png"), root.join("z.png")],
        vec![root.to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        2,
        None,
        4096,
        None,
        false,
    );
    let mut rx = state.events.subscribe();

    // A rescan reports a new file that sorts BETWEEN existing items —
    // appending it at the end would violate the requested order, so the
    // rebuild falls back to a full resync in sorted order.
    write_image(root.join("m.png"), &solid_image(10, 10, [2, 2, 2, 255]));
    state.rebuild_manifest_diff(
        vec![
            root.join("a.png"),
            root.join("m.png"),
            root.join("z.png"),
        ],
        &[root.to_path_buf()],
        true,
    );

    let patch = recv_patch(&mut rx);
    assert!(patch.resync, "a mid-list insert must resync");
    let m = state.manifest.read().unwrap();
    let names: Vec<_> = m.items.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["a.png", "m.png", "z.png"]);
}

#[test]
fn rescan_without_reorder_never_resyncs_on_appends() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_image(root.join("b.png"), &solid_image(10, 10, [1, 1, 1, 255]));
    let state = ServerState::new(
        vec![root.join("b.png")],
        vec![root.to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        2,
        None,
        4096,
        None,
        false,
    );
    let mut rx = state.events.subscribe();

    // reorder=false (randomize mode): even a file that would sort before
    // existing items just appends — no resync, no id churn.
    write_image(root.join("a.png"), &solid_image(10, 10, [2, 2, 2, 255]));
    state.rebuild_manifest_diff(
        vec![root.join("a.png"), root.join("b.png")],
        &[root.to_path_buf()],
        false,
    );
    let patch = recv_patch(&mut rx);
    assert!(!patch.resync);
    let m = state.manifest.read().unwrap();
    let names: Vec<_> = m.items.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["b.png", "a.png"]);
}

/// Actions used to resolve targets by positional id — but every manifest
/// resync (scan-end sort, fs-watch rebuild fallback) reassigns ids, so an
/// action crossing one hit the wrong slot or failed "item no longer in
/// manifest". The path hint ignores id churn: it resolves while the path
/// still names a live item and nothing once it has left the manifest.
#[test]
fn resolve_path_hint_survives_resync_renumbering() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for name in ["a.png", "b.png", "c.png"] {
        write_image(root.join(name), &solid_image(10, 10, [1, 1, 1, 255]));
    }
    let state = ServerState::new(
        vec![
            root.join("a.png"),
            root.join("b.png"),
            root.join("c.png"),
        ],
        vec![root.to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        2,
        None,
        4096,
        None,
        false,
    );
    let b = root.join("b.png");
    let c = root.join("c.png");

    // Tombstone b (the ws_data eager tombstone), then a scan-end rebuild
    // compacts it away — c's positional id shifts 2 → 1.
    state.remove_path(&b);
    state.finish_scan(imagecropper::cli::SortOrder::Filename, false);
    assert_eq!(state.position_of(&c), Some(1), "resync renumbered c");
    assert!(state.path_of(2).is_none(), "old id is out of range now");

    // The path hint still finds c — and only while it is a live item.
    assert_eq!(
        state.resolve_path_hint(&c.to_string_lossy()),
        Some(c.clone())
    );
    assert_eq!(state.resolve_path_hint(&b.to_string_lossy()), None);
    assert_eq!(
        state.resolve_path_hint(&root.join("never-listed.png").to_string_lossy()),
        None
    );
}

/// Regression: a file moved away mid-scan must not reappear. Reproduces the
/// ws_data sequence (dispatch + eager tombstone), then a watcher-style
/// rescan whose listing still contains the file (slow-mount staleness),
/// then completion — at no point may an upsert/resync revive the item.
#[test]
fn moved_file_never_resurfaces_through_rescan() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dest = tmp.path().join("dest");
    std::fs::create_dir_all(&dest).unwrap();
    for name in ["a.png", "b.png", "c.png"] {
        write_image(root.join(name), &solid_image(10, 10, [1, 1, 1, 255]));
    }
    let state = ServerState::new(
        vec![
            root.join("a.png"),
            root.join("b.png"),
            root.join("c.png"),
        ],
        vec![root.to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        2,
        None,
        4096,
        Some(dest.clone()),
        false,
    );
    let mut rx = state.events.subscribe();
    let b = root.join("b.png");
    let sig = imagecropper::fs_utils::previews::preview_sig_u64(&b).unwrap();

    // The ws_data CL_ACTION sequence: queue, then eager tombstone.
    state.actions.dispatch(
        1,
        imagecropper::server::Action::Move { id: 1, sig },
        b.clone(),
    );
    state.remove_path(&b);
    assert_eq!(state.position_of(&b), None);

    // A rescan whose listing still contains b (enumerated before the
    // rename landed on this slow mount) must not re-add it.
    state.rebuild_manifest_diff(
        vec![root.join("a.png"), b.clone(), root.join("c.png")],
        &[root.to_path_buf()],
        true,
    );
    assert_eq!(state.position_of(&b), None, "pending move re-added by rescan");

    // Now the op finishes; drain completions the way the pump does.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut done_any = false;
    while !done_any && std::time::Instant::now() < deadline {
        for done in state.actions.poll() {
            done_any = true;
            if done.ok {
                state.remove_path(&done.src);
            } else {
                state.restore_path(&done.src);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(done_any, "move never completed");
    assert!(!b.exists(), "file must have moved");
    assert_eq!(state.position_of(&b), None);

    // Another rescan (fresh listing, b really gone) also keeps it out.
    state.rebuild_manifest_diff(
        vec![root.join("a.png"), root.join("c.png")],
        &[root.to_path_buf()],
        true,
    );

    // Inspect every broadcast patch: b must never appear as a live upsert.
    while let Ok(imagecropper::server::ServerEvent::Json(json)) = rx.try_recv() {
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        if v["ev"] != "manifest-patch" {
            continue;
        }
        for it in v["patch"]["upsert"].as_array().cloned().unwrap_or_default() {
            if it["name"] == "b.png" {
                assert_eq!(it["removed"], true, "b.png resurrected: {json}");
            }
        }
    }
}

/// A file whose preview can never be produced leaves the listing: the
/// content-determined produce failure evicts it, and rescans can't
/// resurrect it while the bytes are unchanged. A fixed file (new
/// signature) lists again.
#[test]
fn undecodable_preview_evicts_item_and_blocks_relisting() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let good = root.join("good.png");
    let bad = root.join("bad.png");
    write_image(&good, &solid_image(10, 10, [1, 1, 1, 255]));
    std::fs::write(&bad, b"not an image").unwrap();
    let state = ServerState::new(
        vec![good.clone(), bad.clone()],
        vec![root.to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        2,
        None,
        4096,
        None,
        false,
    );
    assert!(state.position_of(&bad).is_some());

    // The pump/want path: produce fails with a content-determined kind,
    // then the failure evicts the item.
    let err = state.previews.get_or_produce(&bad).unwrap_err();
    assert_eq!(err.kind, "decode");
    state.evict_on_preview_fail(&bad, &err);
    assert_eq!(state.position_of(&bad), None, "failed preview must delist");
    assert!(state.position_of(&good).is_some(), "good file unaffected");

    // Rescans must not resurrect it while the content is unchanged —
    // both the diff and the full-rebuild listing paths filter it.
    assert_eq!(state.upsert_files(vec![(bad.clone(), None)]), 0);
    state.rebuild_manifest_diff(vec![good.clone(), bad.clone()], &[root.to_path_buf()], true);
    state.rebuild_manifest(vec![good.clone(), bad.clone()], &[root.to_path_buf()]);
    assert_eq!(state.position_of(&bad), None, "rescan resurrected bad.png");
    assert!(state.position_of(&good).is_some());

    // Fix the file: a new signature makes it listable again.
    write_image(&bad, &solid_image(10, 10, [2, 2, 2, 255]));
    state.rebuild_manifest_diff(vec![good.clone(), bad.clone()], &[root.to_path_buf()], true);
    assert!(state.position_of(&bad).is_some(), "fixed file must relist");
}
