//! Minimal JSON-RPC 2.0 control channel for driving the crop UI from
//! scripts: newline-delimited JSON over TCP on `127.0.0.1` with an
//! ephemeral port (opt-in via `--rpc`). One request per line; each
//! connection gets its own request/reply pairing, notifications are
//! broadcast to all connected clients.

use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::mpsc::{channel, Receiver, Sender},
    sync::{Arc, Mutex},
    thread,
};

/// A request received from a client, awaiting dispatch on the UI thread.
pub struct RpcRequest {
    pub id: Value,
    pub method: String,
    pub params: Value,
    /// Send the fully serialized response line (JSON + '\n') here.
    pub reply: Sender<String>,
}

pub struct RpcServer {
    pub inbox: Receiver<RpcRequest>,
    /// Bound port — clients connect to `127.0.0.1:port`.
    pub port: u16,
    subs: Arc<Mutex<Vec<Sender<String>>>>,
}

impl RpcServer {
    pub fn spawn() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let (tx, rx) = channel();
        let subs = Arc::new(Mutex::new(Vec::new()));
        {
            let subs = subs.clone();
            thread::spawn(move || {
                for stream in listener.incoming() {
                    match stream {
                        Ok(s) => {
                            let tx = tx.clone();
                            let subs = subs.clone();
                            thread::spawn(move || conn(s, tx, subs));
                        }
                        Err(_) => break,
                    }
                }
            });
        }
        Ok(Self { inbox: rx, port, subs })
    }

    /// Broadcast a JSON-RPC notification (`method` + `params`) to every
    /// connected client. Dead subscribers are dropped.
    pub fn notify(&self, method: &str, params: Value) {
        let line = format!("{}\n", json!({"jsonrpc": "2.0", "method": method, "params": params}));
        if let Ok(mut subs) = self.subs.lock() {
            subs.retain(|s| s.send(line.clone()).is_ok());
        }
    }
}

fn conn(stream: TcpStream, tx: Sender<RpcRequest>, subs: Arc<Mutex<Vec<Sender<String>>>>) {
    let Ok(mut writer) = stream.try_clone() else { return };
    let (events_tx, events_rx) = channel::<String>();
    if let Ok(mut subs) = subs.lock() {
        subs.push(events_tx.clone());
    }
    thread::spawn(move || {
        for line in events_rx {
            if writer.write_all(line.as_bytes()).is_err() || writer.flush().is_err() {
                break;
            }
        }
    });

    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        let method = v
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if method.is_empty() {
            continue;
        }
        let (rtx, rrx) = channel::<String>();
        if tx
            .send(RpcRequest {
                id: v.get("id").cloned().unwrap_or(Value::Null),
                method,
                params: v.get("params").cloned().unwrap_or(Value::Null),
                reply: rtx,
            })
            .is_err()
        {
            break;
        }
        let events = events_tx.clone();
        thread::spawn(move || {
            if let Ok(resp) = rrx.recv() {
                let _ = events.send(resp);
            }
        });
    }
}
