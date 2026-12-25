//! End-to-end: real server on an ephemeral port, real WS client driving the
//! binary protocol: HELLO → manifest → WANT/thumbs → ACTION delete.

use futures_util::{SinkExt, StreamExt};
use imagecropper::fs_utils::TRASH_DIR;
use imagecropper::server::proto::*;
use imagecropper::server::{build_router, ServeMode, ServerState};
use serde_json::json;
use tokio_tungstenite::{connect_async, tungstenite::Message};

mod common;
use common::{solid_image, write_image};

fn frame_bytes(msg_type: u8, req_id: u32, payload: Vec<u8>) -> Vec<u8> {
    Frame::new(msg_type, req_id, payload).encode()
}

fn make_want(ids: &[u32]) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&(ids.len() as u16).to_le_bytes());
    for id in ids {
        p.extend_from_slice(&id.to_le_bytes());
    }
    p
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_hello_manifest_thumbs_delete() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for i in 0..3 {
        write_image(
            root.join(format!("img{i}.png")),
            &solid_image(30 + i as u32 * 10, 20, [10, 20, 30, 255]),
        );
    }
    let files: Vec<_> = (0..3).map(|i| root.join(format!("img{i}.png"))).collect();
    let state = ServerState::new(
        files.clone(),
        vec![root.to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        2,
        None,
        4096,
        None,
        false,
    );
    state.spawn_pumps();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_router(state.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });

    // ---- /data channel ----
    let url = format!("ws://{addr}/data");
    let (mut data, _) = connect_async(&url).await.expect("connect /data");
    data.send(Message::Binary(
        frame_bytes(
            CL_HELLO,
            0,
            serde_json::to_vec(&json!({"token": null, "manifest_version": 0})).unwrap(),
        )
        .into(),
    ))
    .await
    .unwrap();

    // ---- /bulk channel: manifest ----
    let url = format!("ws://{addr}/bulk");
    let (mut bulk, _) = connect_async(&url).await.expect("connect /bulk");
    bulk.send(Message::Binary(
        frame_bytes(BK_GET_MANIFEST, 7, Vec::new()).into(),
    ))
    .await
    .unwrap();

    let mut manifest_bytes = Vec::new();
    let manifest = loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), bulk.next())
            .await
            .expect("manifest timeout")
            .unwrap()
            .unwrap();
        let Message::Binary(b) = msg else { continue };
        let f = Frame::decode(&b).unwrap();
        assert_eq!(f.msg_type, BK_MANIFEST);
        manifest_bytes.extend_from_slice(&f.payload);
        if f.flags & FLAG_LAST != 0 {
            break serde_json::from_slice::<serde_json::Value>(&manifest_bytes).unwrap();
        }
    };
    assert_eq!(manifest["items"].as_array().unwrap().len(), 3);
    assert_eq!(manifest["mode"], "Album");
    assert_eq!(manifest["items"][0]["w"], 30);
    let sig0 = manifest["items"][0]["sig"].as_str().unwrap().to_string();

    // ---- /data: WANT → THUMB frames ----
    data.send(Message::Binary(
        frame_bytes(CL_WANT, 0, make_want(&[0, 1, 2])).into(),
    ))
    .await
    .unwrap();
    // Pushes are at-least-once: the proactive pump and the WANT fast path
    // can race a duplicate — dedupe the received ids.
    let mut got = std::collections::HashSet::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while got.len() < 3 && std::time::Instant::now() < deadline {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), data.next())
            .await
            .expect("thumb timeout")
            .unwrap()
            .unwrap();
        let Message::Binary(b) = msg else { continue };
        let f = Frame::decode(&b).unwrap();
        if f.msg_type == EV_THUMB {
            let id = u32::from_le_bytes(f.payload[0..4].try_into().unwrap());
            let jpeg = &f.payload[12..];
            assert_eq!(&jpeg[0..2], &[0xFF, 0xD8], "JPEG magic");
            got.insert(id);
        }
    }
    let mut got_ids: Vec<_> = got.into_iter().collect();
    got_ids.sort();
    assert_eq!(got_ids, vec![0, 1, 2]);

    // ---- /data: ACTION delete id=0 → action-done + file trashed ----
    let action = json!({"tag": 99, "kind": "delete", "id": 0, "sig": sig0});
    data.send(Message::Binary(
        frame_bytes(CL_ACTION, 0, serde_json::to_vec(&action).unwrap()).into(),
    ))
    .await
    .unwrap();
    let mut done_ok = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !done_ok && std::time::Instant::now() < deadline {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), data.next())
            .await
            .expect("action-done timeout")
            .unwrap()
            .unwrap();
        let Message::Binary(b) = msg else { continue };
        let f = Frame::decode(&b).unwrap();
        if f.msg_type == EV_EVENT {
            let ev: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            if ev["ev"] == "action-done" && ev["tag"] == 99 {
                assert_eq!(ev["ok"], true, "delete failed: {ev}");
                done_ok = true;
            }
        }
    }
    assert!(done_ok);
    assert!(!files[0].exists());
    assert!(root.join(TRASH_DIR).join("img0.png").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_healthz_and_static() {
    let tmp = tempfile::tempdir().unwrap();
    write_image(tmp.path().join("a.png"), &solid_image(8, 8, [0, 0, 0, 255]));
    let state = ServerState::new(
        vec![tmp.path().join("a.png")],
        vec![tmp.path().to_path_buf()],
        ServeMode::Crop,
        imagecropper::cli::MouseSelectMode::Sequence,
        1,
        None,
        4096,
        None,
        false,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_router(state);
    tokio::spawn(async move { axum::serve(listener, router).await });

    let resp = reqwest_get(&format!("http://{addr}/healthz")).await;
    assert!(resp.contains("ok 1"), "{resp}");
    let page = reqwest_get(&format!("http://{addr}/")).await;
    // Without node/npm, build.rs embeds a "not built" stub page instead.
    if page.contains("Web UI not built") {
        return;
    }
    // The client is a Vite build: index.html references a hashed bundle under
    // /assets/ — extract its URL and fetch it.
    let asset = page
        .split("src=\"/assets/")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .map(|name| format!("/assets/{name}"))
        .unwrap_or_else(|| panic!("no /assets/ script in index.html: {page}"));
    let js = reqwest_get(&format!("http://{addr}{asset}")).await;
    assert!(js.contains("WebSocket"), "{js}");
    // Hashed assets are immutable; index.html itself must not be.
    assert!(page.contains("<canvas"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_ws_auth_rejects_and_accepts_token() {
    let tmp = tempfile::tempdir().unwrap();
    write_image(tmp.path().join("a.png"), &solid_image(8, 8, [0, 0, 0, 255]));
    let state = ServerState::new(
        vec![tmp.path().join("a.png")],
        vec![tmp.path().to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        1,
        Some("s3cret".into()),
        4096,
        None,
        false,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_router(state);
    tokio::spawn(async move { axum::serve(listener, router).await });

    // No token → upgrade rejected at the HTTP layer on BOTH sockets.
    assert!(connect_async(format!("ws://{addr}/data")).await.is_err());
    assert!(connect_async(format!("ws://{addr}/bulk")).await.is_err());
    // Wrong token → rejected too.
    assert!(connect_async(format!("ws://{addr}/bulk?token=nope"))
        .await
        .is_err());
    // Right token → upgrade succeeds.
    connect_async(format!("ws://{addr}/data?token=s3cret"))
        .await
        .expect("authed /data");
    connect_async(format!("ws://{addr}/bulk?token=s3cret"))
        .await
        .expect("authed /bulk");
}

/// Minimal HTTP/1.1 GET over a raw TcpStream (no reqwest dep).
async fn reqwest_get(url: &str) -> String {
    String::from_utf8_lossy(&reqwest_get_bytes(url).await).into_owned()
}

/// Byte-wise variant for binary endpoints (e.g. `/orig` file downloads).
async fn reqwest_get_bytes(url: &str) -> Vec<u8> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let url = url.strip_prefix("http://").unwrap();
    let (host, path) = url.split_once('/').unwrap();
    let mut s = tokio::net::TcpStream::connect(host).await.unwrap();
    s.write_all(
        format!("GET /{path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await
    .unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    buf
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_orig_downloads_the_source_file() {
    let tmp = tempfile::tempdir().unwrap();
    let img = tmp.path().join("a.png");
    write_image(&img, &solid_image(8, 8, [0, 0, 0, 255]));
    let expected = std::fs::read(&img).unwrap();
    let state = ServerState::new(
        vec![img],
        vec![tmp.path().to_path_buf()],
        ServeMode::Album,
        imagecropper::cli::MouseSelectMode::Sequence,
        1,
        Some("s3cret".into()),
        4096,
        None,
        false,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = build_router(state);
    tokio::spawn(async move { axum::serve(listener, router).await });

    // Auth enforced like the WS endpoints.
    let unauth = reqwest_get_bytes(&format!("http://{addr}/orig?id=0")).await;
    assert!(unauth.starts_with(b"HTTP/1.1 401"), "{}", String::from_utf8_lossy(&unauth));

    let resp = reqwest_get_bytes(&format!("http://{addr}/orig?id=0&token=s3cret")).await;
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("header/body split");
    let head = String::from_utf8_lossy(&resp[..split]);
    let body = &resp[split + 4..];
    assert!(head.contains("200"), "{head}");
    assert!(head.contains("attachment"), "{head}");
    assert!(head.contains("a.png"), "{head}");
    assert_eq!(body, expected.as_slice(), "served bytes == source bytes");

    // Tombstoned / unknown ids 404.
    let missing = reqwest_get_bytes(&format!("http://{addr}/orig?id=99&token=s3cret")).await;
    assert!(missing.starts_with(b"HTTP/1.1 404"));
}
