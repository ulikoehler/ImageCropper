//! Embedded client assets — HTTP only ever serves these.

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderName, StatusCode},
    response::IntoResponse,
};
use include_dir::{include_dir, Dir};
use std::{collections::HashMap, sync::Arc};

use super::{ws_authed, ServerState};

// Vite build output (web/dist) embedded at compile time. build.rs keeps
// it fresh (running `npm run build` when sources change) and writes a
// stub index.html when node/npm isn't available.
static DIST: Dir<'_> = include_dir!("web/dist");

// Recompile this module whenever the embedded tree changes —
// include_dir doesn't reliably retrack added/removed files on its own.
const _: &str = env!("IC_DIST_FP");

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        "json" | "map" | "webmanifest" => "application/json",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn asset_response(
    path: &str,
    no_cache: bool,
) -> Result<([(HeaderName, &'static str); 3], &'static [u8]), StatusCode> {
    // Hashed asset filenames are immutable; index.html must always be
    // revalidated so a rebuilt bundle is picked up on reload.
    let cache = if no_cache {
        "no-cache"
    } else {
        "public, max-age=31536000, immutable"
    };
    let Some(file) = DIST.get_file(path) else {
        return Err(StatusCode::NOT_FOUND);
    };
    Ok((
        [
            (header::CONTENT_TYPE, content_type(path)),
            (header::CACHE_CONTROL, cache),
            (
                HeaderName::from_static("x-content-type-options"),
                "nosniff",
            ),
        ],
        file.contents(),
    ))
}

pub async fn index() -> impl IntoResponse {
    asset_response("index.html", true)
}

/// Catch-all for the embedded dist tree (index.html, assets/*, …).
/// Static routes (/data, /bulk, …) take precedence over the wildcard.
pub async fn asset(Path(path): Path<String>) -> impl IntoResponse {
    asset_response(&path, path == "index.html")
}

pub async fn healthz(State(state): State<Arc<ServerState>>) -> impl IntoResponse {
    let n = state.manifest.read().unwrap().items.len();
    (StatusCode::OK, format!("ok {n}"))
}

/// Debug counters: scan progress, push-pump activity, per-connection queue
/// snapshots, preview backlog. Read by the client's `icServer()` helper.
pub async fn debugz(State(state): State<Arc<ServerState>>) -> impl IntoResponse {
    use std::sync::atomic::Ordering::Relaxed;
    let d = &state.dbg;
    // Sample entries: 0x0 dims here mean tiles render square/stretched;
    // compare `sig` against the client's ic().sample to spot a stale entry.
    let (items, version, sample) = {
        let m = state.manifest.read().unwrap();
        let sample: Vec<serde_json::Value> = (0..m.items.len().min(3))
            .filter_map(|i| {
                let it = m.items.get(i)?;
                Some(serde_json::json!({
                    "id": i,
                    "name": it.name,
                    "w": it.w,
                    "h": it.h,
                    "sig": it.sig.to_string(),
                    "dir": m.dirs.get(it.dir_index as usize),
                    "removed": it.removed,
                }))
            })
            .collect();
        (m.items.len(), m.version, sample)
    };
    let body = serde_json::json!({
        "items": items,
        "version": version,
        "sample": sample,
        "resync_seq": state.resync_seq.load(Relaxed),
        "scan": {
            "found": d.scan_found.load(Relaxed),
            "done": d.scan_done.load(Relaxed),
        },
        "push": {
            "sweep_sent": d.sweep_sent.load(Relaxed),
            "sweep_bytes": d.sweep_bytes.load(Relaxed),
            "want_sent": d.want_sent.load(Relaxed),
            "want_recv": d.want_recv.load(Relaxed),
            "bad_recv": d.bad_recv.load(Relaxed),
            "rewant_regen": d.rewant_regen.load(Relaxed),
            "produce_none": d.produce_none.load(Relaxed),
            "produce_timeout": d.produce_timeout.load(Relaxed),
            "preview_errs": d.preview_errs.lock().unwrap().clone(),
            "stale_skip": d.stale_skip.load(Relaxed),
            "credit_recv": d.credit_recv.load(Relaxed),
        },
        "queues": d.queues.lock().unwrap().clone(),
        "previews": {
            "pending": state.previews.pending.lock().unwrap().len(),
            "pinned": state.previews.pinned_count(),
            "stopped": state.previews.stopped(),
        },
        "event_subs": state.events.receiver_count(),
    });
    (
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        body.to_string(),
    )
}

/// No favicon shipped — answer 204 instead of a 404 in the console.
pub async fn favicon() -> impl IntoResponse {
    StatusCode::NO_CONTENT
}

/// `GET /orig?id=N&token=…` — download the untouched source file for a
/// manifest item. Tombstoned/unknown ids 404; token enforcement matches
/// the websocket endpoints.
pub async fn orig(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    if !ws_authed(&state, &q) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let Some(id) = q.get("id").and_then(|v| v.parse::<u32>().ok()) else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let (path, name) = {
        let m = state.manifest.read().unwrap();
        match m.items.get(id as usize) {
            Some(it) if !it.removed => match m.path_of(id) {
                Some(p) => (p, it.name.clone()),
                None => return Err(StatusCode::NOT_FOUND),
            },
            _ => return Err(StatusCode::NOT_FOUND),
        }
    };
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    // RFC 5987 filename* keeps non-ASCII names intact.
    let enc: String = name
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename*=UTF-8''{enc}"),
            ),
        ],
        bytes,
    ))
}
