//! ActionQueue: signature-checked destructive operations (delete, crop-save,
//! resave). Crop/resave run on a serial worker (the `Saver` is not `Sync`);
//! delete/move fan out on a parallel pool. Results broadcast to all clients.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

use crate::app::saver::Saver;
use crate::fs_utils::previews::{preview_sig_u64, remove_previews_for, remove_previews_for_many};
use crate::fs_utils::{move_with_unique_name, prepare_dir, TRASH_DIR};
use crate::image_utils::{OutputFormat, SaveRequest};
use crate::server::io_gate::IoGate;

/// Rotation applied to a crop save.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RotateOp {
    None,
    Cw90,
    Ccw90,
    Rot180,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Action {
    Delete {
        id: u32,
        #[serde(deserialize_with = "super::manifest::sig_from_any")]
        sig: u64,
    },
    /// Move to the server's `-m/--move` directory.
    Move {
        id: u32,
        #[serde(deserialize_with = "super::manifest::sig_from_any")]
        sig: u64,
    },
    /// Crop rects are image-space [x, y, w, h] in the *decoded*
    /// (EXIF-oriented) image's natural coordinates, before `rotate` is
    /// applied. Clients displaying a downscaled bitmap scale their
    /// selection space up to these dims.
    Crop {
        id: u32,
        #[serde(deserialize_with = "super::manifest::sig_from_any")]
        sig: u64,
        sel: Vec<[u32; 4]>,
        rotate: RotateOp,
        format: OutputFormat,
        quality: u8,
    },
    Resave {
        id: u32,
        #[serde(deserialize_with = "super::manifest::sig_from_any")]
        sig: u64,
        format: OutputFormat,
        quality: u8,
    },
}

impl Action {
    pub fn id(&self) -> u32 {
        match self {
            Action::Delete { id, .. }
            | Action::Move { id, .. }
            | Action::Crop { id, .. }
            | Action::Resave { id, .. } => *id,
        }
    }

    pub fn kind(&self) -> ActionKind {
        match self {
            Action::Delete { .. } => ActionKind::Delete,
            Action::Move { .. } => ActionKind::Move,
            Action::Crop { .. } => ActionKind::Crop,
            Action::Resave { .. } => ActionKind::Resave,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ActionKind {
    Delete,
    Move,
    Crop,
    Resave,
}

/// Server → client result for an action (sent as an EVENT on /data).
#[derive(Debug, Clone, Serialize)]
pub struct ActionDone {
    pub tag: u32,
    pub ok: bool,
    /// Manifest id + kind — lets the server apply differential updates.
    pub id: u32,
    #[serde(rename = "kind")]
    pub kind: ActionKind,
    /// Source path (server-internal; not sent to clients).
    #[serde(skip)]
    pub src: PathBuf,
    /// Output path for crop/resave (same file for crop; new ext for resave).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// For crop/resave: the new file's sig; for delete: deleted bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_sig: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

/// Error text for a signature mismatch — the server refreshes the manifest
/// entry on this failure so a retry sees the current sig.
pub const STALE_SIG_MSG: &str = "stale signature: file changed on disk";

/// Look up an id → (path, sig) and verify the on-disk signature matches what
/// the client saw. Guards against two clients acting on a changed file.
///
/// The signature is (len, mtime), which network mounts report
/// inconsistently — so a mismatch is only a *suspicion*. The preview's
/// stored sha256 decides: same bytes = same file, staleness ignored.
pub fn verify_sig(path: &Path, expected: u64) -> Result<()> {
    let actual = preview_sig_u64(path).ok_or_else(|| anyhow!("file no longer readable"))?;
    if actual == expected {
        return Ok(());
    }
    // Cheap sig differs — compare content before declaring a change. The
    // hash is cached briefly: a bulk delete would otherwise read every
    // source file in full.
    let computed = crate::fs_utils::previews::source_content_hash_cached(path);
    match (crate::fs_utils::previews::stored_content_hash(path), computed) {
        // Recorded hash AND current hash disagree → proven change.
        (Some(stored), Some(now)) if now != stored => Err(anyhow!(STALE_SIG_MSG)),
        // Same content → the mtime churn was cosmetic.
        (Some(_), Some(_)) => Ok(()),
        // No recorded hash — record it so the next decision is exact.
        (None, Some(now)) => {
            crate::fs_utils::previews::write_stored_hash_for(path, &now);
            Ok(())
        }
        // Cannot decide (unreadable file on a flaky mount, or no hash at
        // all): refusing strands the tile as "still there" after the user
        // already saw it disappear — and a genuinely failed read errors
        // properly at the rename itself. Allow.
        _ => Ok(()),
    }
}

/// Execute one action. `path` is the manifest-resolved source path.
/// `move_dir` is the `-m/--move` destination; required for `Action::Move`.
/// `force_delete` unlinks on `Action::Delete` instead of trashing.
pub fn execute(
    action: &Action,
    path: &Path,
    saver: &mut Saver,
    move_dir: Option<&Path>,
    force_delete: bool,
) -> Result<(Option<u64>, Option<u64>)> {
    match action {
        Action::Delete { sig, .. } => {
            let bytes = delete_one(path, *sig, force_delete)?;
            remove_previews_for(path);
            Ok((None, Some(bytes)))
        }
        Action::Move { sig, .. } => {
            let bytes = move_one(path, *sig, move_dir)?;
            remove_previews_for(path);
            Ok((None, Some(bytes)))
        }
        Action::Crop {
            sig,
            sel,
            rotate,
            format,
            quality,
            ..
        } => {
            verify_sig(path, *sig)?;
            let bytes = std::fs::read(path)?;
            let image = crate::image_utils::decode_image_bytes(path, &bytes)
                .map_err(|e| anyhow!("decode failed: {e}"))?;
            // The saver re-decodes at full resolution and applies rotation
            // before cropping, but this API takes crop coordinates in the
            // original unrotated image (crop-then-rotate). Transform them
            // into post-rotation space with exact integer math and pass the
            // post-rotation dimensions as the "thumbnail" size, making the
            // saver's scale factor exactly 1. Dimensions come from the
            // decoded image — `image::image_dimensions` reads the raw
            // header, which disagrees with the decoded pixels whenever EXIF
            // orientation swaps the axes.
            let (w, h) = (image.width(), image.height());
            let quarters = match rotate {
                RotateOp::None => 0u8,
                RotateOp::Cw90 => 1,
                RotateOp::Rot180 => 2,
                RotateOp::Ccw90 => 3,
            };
            let mut selections: Vec<(u32, u32, u32, u32)> = Vec::new();
            for [x, y, sw, sh] in sel {
                let (x, y, sw, sh) = (*x, *y, *sw, *sh);
                let t = match quarters {
                    1 => (h.saturating_sub(y + sh), x, sh, sw), // CW90: (x,y)->(H-y-h, x)
                    2 => (w.saturating_sub(x + sw), h.saturating_sub(y + sh), sw, sh),
                    3 => (y, w.saturating_sub(x + sw), sh, sw), // CCW90: (x,y)->(y, W-x-w)
                    _ => (x, y, sw, sh),
                };
                selections.push(t);
            }
            let (tw, th) = if quarters % 2 == 1 { (h, w) } else { (w, h) };
            let est = image.width() as u64 * image.height() as u64 * 4;
            saver.queue_save(SaveRequest {
                // Same convention as Resave: the output takes the target
                // format's extension; the original is archived under
                // `.imagecropper-originals` by the saver.
                path: path.with_extension(format.extension()),
                original_path: path.to_path_buf(),
                quality: *quality,
                format: *format,
                image: Some(std::sync::Arc::new(image)),
                rotation: quarters,
                selections,
                thumb_w: tw,
                thumb_h: th,
                est_bytes: est,
            })?;
            // New sig is produced asynchronously by the Saver; caller polls
            // completion and emits it.
            Ok((None, None))
        }
        Action::Resave {
            sig,
            format,
            quality,
            ..
        } => {
            verify_sig(path, *sig)?;
            let new_path = path.with_extension(format.extension());
            let bytes = std::fs::read(path)?;
            let image = crate::image_utils::decode_image_bytes(path, &bytes)
                .map_err(|e| anyhow!("decode failed: {e}"))?;
            let est = image.width() as u64 * image.height() as u64 * 4;
            saver.queue_save(SaveRequest {
                path: new_path.clone(),
                original_path: path.to_path_buf(),
                quality: *quality,
                format: *format,
                image: Some(std::sync::Arc::new(image)),
                rotation: 0,
                selections: Vec::new(),
                thumb_w: 0,
                thumb_h: 0,
                est_bytes: est,
            })?;
            Ok((None, None))
        }
    }
}

/// Delete `path`: unlink permanently under `force_delete` (`--force-delete`),
/// else move it into the trash directory next to it. Returns bytes deleted.
fn delete_one(path: &Path, sig: u64, force_delete: bool) -> Result<u64> {
    verify_sig(path, sig)?;
    let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if force_delete {
        std::fs::remove_file(path)?;
    } else {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let trash = prepare_dir(parent, TRASH_DIR)?;
        move_with_unique_name(path, &trash)?;
    }
    Ok(bytes)
}

/// Move `path` into `move_dir` (unique name on collision). Returns bytes moved.
fn move_one(path: &Path, sig: u64, move_dir: Option<&Path>) -> Result<u64> {
    let dest = move_dir.ok_or_else(|| anyhow!("no -m/--move directory configured"))?;
    verify_sig(path, sig)?;
    if dest
        .canonicalize()
        .ok()
        .zip(
            path.canonicalize()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf())),
        )
        .map(|(a, b)| a == b)
        .unwrap_or(false)
    {
        return Err(anyhow!("file is already in the move directory"));
    }
    let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    move_with_unique_name(path, dest)?;
    Ok(bytes)
}

/// Serialized ACTION payload wrapper: tag is the client's correlation id.
#[derive(Debug, Deserialize)]
pub struct ActionEnvelope {
    pub tag: u32,
    #[serde(flatten)]
    pub action: Action,
    /// Content-stable target path. Positional manifest ids are reassigned
    /// by every resync (re-sort, fs-watch rebuild), so an action that
    /// crosses one resolves to the wrong slot — or fails "item no longer
    /// in manifest". The path hint ignores id churn entirely; the server
    /// honors it only while it still names a live manifest item.
    #[serde(default)]
    pub path: Option<String>,
}

/// One queued delete/move. Unlike crop/resave these never touch the
/// `Saver`, so they run on a parallel pool instead of the serial thread.
struct DestructiveJob {
    tag: u32,
    id: u32,
    kind: ActionKind,
    path: PathBuf,
    sig: u64,
}

/// Bounded worker pool for delete/move actions. A bounded pool keeps a
/// client from spawning one thread per request while still letting a bulk
/// delete fan out. Two internal queues: a queued **move always pops before
/// queued deletes** — moves are the user's stated higher-priority work and
/// must jump the line ahead of any backlog of deletions (an already
/// in-flight delete still finishes; you can't un-rename a file).
struct JobQueues {
    moves: VecDeque<DestructiveJob>,
    deletes: VecDeque<DestructiveJob>,
}

struct DestructivePool {
    queues: Arc<(Mutex<JobQueues>, Condvar)>,
    result_rx: Mutex<Receiver<ActionDone>>,
}

impl DestructivePool {
    fn new(
        workers: usize,
        move_dir: Option<PathBuf>,
        gate: Arc<IoGate>,
        force_delete: bool,
    ) -> Self {
        let queues = Arc::new((
            Mutex::new(JobQueues {
                moves: VecDeque::new(),
                deletes: VecDeque::new(),
            }),
            Condvar::new(),
        ));
        let (result_tx, result_rx) = mpsc::channel::<ActionDone>();
        for _ in 0..workers.max(1) {
            let queues = Arc::clone(&queues);
            let result_tx = result_tx.clone();
            let move_dir = move_dir.clone();
            let gate = Arc::clone(&gate);
            thread::spawn(move || loop {
                let job = {
                    let (jq, cv) = &*queues;
                    let Ok(mut q) = jq.lock() else { return };
                    loop {
                        if let Some(job) = q.moves.pop_front() {
                            break job;
                        }
                        if let Some(job) = q.deletes.pop_front() {
                            break job;
                        }
                        let Ok((g, _)) =
                            cv.wait_timeout(q, Duration::from_millis(250))
                        else {
                            return;
                        };
                        q = g;
                    }
                };
                // Priority work first: while the web client is waiting for
                // images — or while the early scan is still indexing — the
                // delete/move workers hold off so they don't compete for IO.
                // The wait is bounded, so the queue always drains.
                gate.yield_to_priority(crate::server::io_gate::SCAN_HOLD_PAUSE);
                // A panic must still produce an ActionDone — otherwise the
                // job vanishes with the path stuck in `destructive` and the
                // client's counter never drains. The worker also survives
                // to take the next job.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    match job.kind {
                        ActionKind::Delete => delete_one(&job.path, job.sig, force_delete),
                        ActionKind::Move => move_one(&job.path, job.sig, move_dir.as_deref()),
                        ActionKind::Crop | ActionKind::Resave => unreachable!(),
                    }
                }))
                .unwrap_or_else(|_| Err(anyhow!("worker panicked")));
                let done = match result {
                    Ok(bytes) => ActionDone {
                        tag: job.tag,
                        ok: true,
                        id: job.id,
                        kind: job.kind,
                        src: job.path,
                        new_path: None,
                        error: None,
                        new_sig: None,
                        bytes: Some(bytes),
                    },
                    Err(e) => ActionDone {
                        tag: job.tag,
                        ok: false,
                        id: job.id,
                        kind: job.kind,
                        src: job.path,
                        new_path: None,
                        error: Some(e.to_string()),
                        new_sig: None,
                        bytes: None,
                    },
                };
                if result_tx.send(done).is_err() {
                    return;
                }
            });
        }
        Self {
            queues,
            result_rx: Mutex::new(result_rx),
        }
    }

    fn dispatch(&self, job: DestructiveJob) -> bool {
        let (jq, cv) = &*self.queues;
        let Ok(mut q) = jq.lock() else { return false };
        match job.kind {
            ActionKind::Move => q.moves.push_back(job),
            _ => q.deletes.push_back(job),
        }
        cv.notify_one();
        true
    }

    fn poll(&self) -> Vec<ActionDone> {
        let rx = self.result_rx.lock().unwrap();
        let mut out = Vec::new();
        while let Ok(done) = rx.try_recv() {
            out.push(done);
        }
        out
    }
}

/// Background worker executing crop/resave serially (Saver is not Sync).
/// Delete/move bypass it on [`DestructivePool`] — they never touch the Saver.
/// Jobs carry the client's tag so completions can be correlated.
/// Dispatched-but-unfinished actions are tracked by path/tag so shutdown can
/// drain them; they are never timed out — a queued delete is finished even if
/// it is slow.
pub struct ActionQueue {
    job_tx: Sender<(u32, Action, PathBuf)>,
    result_rx: Mutex<Receiver<ActionDone>>,
    destructive_pool: DestructivePool,
    /// Duplicate destructive dispatches, answered immediately without
    /// touching the pending set (the original op is still in flight).
    immediate: Mutex<Vec<ActionDone>>,
    /// Delete/move ops queued for a path. While a path is in this set it is
    /// "marked for deletion": manifest rebuilds and upserts skip it so a
    /// rescan or client reload cannot resurrect it before the op lands.
    destructive: Mutex<HashSet<PathBuf>>,
    /// Crop/resave ops, keyed by client tag.
    serial: Mutex<HashSet<u32>>,
    /// Successfully deleted/moved paths whose cached previews still need
    /// purging — batched until the queue drains.
    cleanup: Mutex<Vec<PathBuf>>,
    /// Client-first IO priority, shared with preview production.
    gate: Arc<IoGate>,
}

impl ActionQueue {
    /// `delete_workers` bounds how many deletes/moves run at once.
    /// `force_delete` unlinks on delete instead of moving to trash.
    pub fn new(
        saver_threads: usize,
        delete_workers: usize,
        move_dir: Option<PathBuf>,
        force_delete: bool,
    ) -> Self {
        Self::with_gate(
            saver_threads,
            delete_workers,
            move_dir,
            IoGate::new(),
            force_delete,
        )
    }

    /// Same as [`ActionQueue::new`] with the server's shared IO gate so
    /// deletes can yield to client requests.
    pub fn with_gate(
        saver_threads: usize,
        delete_workers: usize,
        move_dir: Option<PathBuf>,
        gate: Arc<IoGate>,
        force_delete: bool,
    ) -> Self {
        let (job_tx, job_rx) = mpsc::channel::<(u32, Action, PathBuf)>();
        let (result_tx, result_rx) = mpsc::channel::<ActionDone>();
        let serial_move_dir = move_dir.clone();
        let serial_gate = Arc::clone(&gate);
        thread::spawn(move || {
            let mut saver = Saver::new(saver_threads.max(1));
            // Async saves awaiting completion: (tag, kind, id, src, out).
            let mut pending: Vec<(u32, ActionKind, u32, PathBuf, PathBuf)> = Vec::new();
            loop {
                // Drain completed saves → ActionDone with the new sig.
                for (path, result, _sizes) in saver.check_completions() {
                    if let Some(pos) = pending.iter().position(|(.., p)| p == &path) {
                        let (tag, kind, id, src, out) = pending.remove(pos);
                        let new_sig = preview_sig_u64(&path);
                        let done = match result {
                            Ok(()) => ActionDone {
                                tag,
                                ok: true,
                                id,
                                kind,
                                src,
                                new_path: Some(out),
                                error: None,
                                new_sig,
                                bytes: None,
                            },
                            Err(e) => ActionDone {
                                tag,
                                ok: false,
                                id,
                                kind,
                                src,
                                new_path: Some(out),
                                error: Some(e.to_string()),
                                new_sig: None,
                                bytes: None,
                            },
                        };
                        if result_tx.send(done).is_err() {
                            return;
                        }
                    }
                }
                match job_rx.try_recv() {
                    Ok((tag, action, path)) => {
                        let kind = action.kind();
                        let id = action.id();
                        let out_path = match &action {
                            Action::Crop { format, .. } => {
                                Some(path.with_extension(format.extension()))
                            }
                            Action::Resave { format, .. } => {
                                Some(path.with_extension(format.extension()))
                            }
                            _ => None,
                        };
                        // Priority work first — a crop/resave reads and
                        // writes whole images, so it must not compete with
                        // a client waiting for thumbnails or an early scan
                        // still indexing the album.
                        serial_gate
                            .yield_to_priority(crate::server::io_gate::SCAN_HOLD_PAUSE);
                        // Panic containment: a caught panic becomes a failed
                        // ActionDone instead of silently losing the job (the
                        // tag would sit in `serial` forever).
                        let exec = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            execute(
                                &action,
                                &path,
                                &mut saver,
                                serial_move_dir.as_deref(),
                                force_delete,
                            )
                        }))
                        .unwrap_or_else(|_| Err(anyhow!("worker panicked")));
                        match exec {
                            Ok((new_sig, bytes)) => {
                                if new_sig.is_some() || bytes.is_some() {
                                    if result_tx
                                        .send(ActionDone {
                                            tag,
                                            ok: true,
                                            id,
                                            kind,
                                            src: path,
                                            new_path: out_path,
                                            error: None,
                                            new_sig,
                                            bytes,
                                        })
                                        .is_err()
                                    {
                                        return;
                                    }
                                } else {
                                    // Async save queued — completion arrives
                                    // via check_completions.
                                    pending.push((tag, kind, id, path, out_path.unwrap()));
                                }
                            }
                            Err(e) => {
                                if result_tx
                                    .send(ActionDone {
                                        tag,
                                        ok: false,
                                        id,
                                        kind,
                                        src: path,
                                        new_path: out_path,
                                        error: Some(e.to_string()),
                                        new_sig: None,
                                        bytes: None,
                                    })
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        thread::sleep(std::time::Duration::from_millis(10))
                    }
                    Err(mpsc::TryRecvError::Disconnected) => return,
                }
            }
        });
        Self {
            job_tx,
            result_rx: Mutex::new(result_rx),
            destructive_pool: DestructivePool::new(
                delete_workers,
                move_dir,
                Arc::clone(&gate),
                force_delete,
            ),
            immediate: Mutex::new(Vec::new()),
            destructive: Mutex::new(HashSet::new()),
            serial: Mutex::new(HashSet::new()),
            cleanup: Mutex::new(Vec::new()),
            gate,
        }
    }

    /// The IO gate this queue yields to (shared with preview production).
    pub fn io_gate(&self) -> Arc<IoGate> {
        Arc::clone(&self.gate)
    }

    /// Actions dispatched but not yet completed — shutdown waits on this.
    pub fn pending(&self) -> usize {
        self.destructive.lock().unwrap().len() + self.serial.lock().unwrap().len()
    }

    /// `path` has a queued delete/move — it is "marked for deletion" and
    /// must stay out of manifests/rebuilds until the op finishes.
    pub fn is_pending(&self, path: &Path) -> bool {
        self.destructive.lock().unwrap().contains(path)
    }

    pub fn dispatch(&self, tag: u32, action: Action, path: PathBuf) {
        let id = action.id();
        let kind = action.kind();
        match action {
            Action::Delete { sig, .. } | Action::Move { sig, .. } => {
                let queued = self.destructive.lock().unwrap().insert(path.clone());
                if !queued {
                    // Already queued/in flight: answer the duplicate instead
                    // of leaving the client waiting for a deduped job.
                    self.immediate.lock().unwrap().push(ActionDone {
                        tag,
                        ok: false,
                        id,
                        kind,
                        src: path,
                        new_path: None,
                        error: Some("action already pending".into()),
                        new_sig: None,
                        bytes: None,
                    });
                    return;
                }
                let job = DestructiveJob {
                    tag,
                    id,
                    kind,
                    path: path.clone(),
                    sig,
                };
                if !self.destructive_pool.dispatch(job) {
                    self.destructive.lock().unwrap().remove(&path);
                }
            }
            other => {
                self.serial.lock().unwrap().insert(tag);
                if self.job_tx.send((tag, other, path)).is_err() {
                    self.serial.lock().unwrap().remove(&tag);
                }
            }
        }
    }

    pub fn poll(&self) -> Vec<ActionDone> {
        let mut out = Vec::new();
        let mut purged: Vec<PathBuf> = Vec::new();

        // Duplicate-dispatch errors: the original op still owns the path.
        out.extend(self.immediate.lock().unwrap().drain(..));

        // Delete/move completions from the parallel pool.
        {
            let mut destructive = self.destructive.lock().unwrap();
            for done in self.destructive_pool.poll() {
                // Absent → the duplicate-dispatch path already answered it.
                if !destructive.remove(&done.src) {
                    continue;
                }
                if done.ok {
                    purged.push(done.src.clone());
                }
                out.push(done);
            }
        }

        // Crop/resave completions from the serial worker.
        {
            let mut serial = self.serial.lock().unwrap();
            let result_rx = self.result_rx.lock().unwrap();
            while let Ok(done) = result_rx.try_recv() {
                if !serial.remove(&done.tag) {
                    continue;
                }
                out.push(done);
            }
        }

        if !purged.is_empty() {
            self.cleanup.lock().unwrap().extend(purged);
        }

        // Batch preview cleanup once the queue drains: one scan per shared
        // `.imagecropper-previews` dir instead of one per deleted file. Runs
        // on its own thread — poll() sits on the server's event pump, and a
        // slow-mount directory scan must not stall event delivery.
        if self.pending() == 0 {
            let purge: Vec<PathBuf> = self.cleanup.lock().unwrap().drain(..).collect();
            if !purge.is_empty() {
                thread::spawn(move || {
                    remove_previews_for_many(purge.iter().map(PathBuf::as_path));
                });
            }
        }
        out
    }
}
