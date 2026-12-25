//! Keep `web/dist` fresh for the embedded UI and fingerprint it so the
//! server crate recompiles (and re-embeds) whenever the bundle changes.
//!
//! `cargo build` works without node/npm: a stub index.html is embedded
//! instead, with a warning pointing at `cd web && npm ci && npm run build`.

use std::{
    collections::hash_map::DefaultHasher,
    env, fs,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

const STUB_HTML: &str = r#"<!doctype html><html><head><meta charset="utf-8"><title>ImageCropper</title></head>
<body style="background:#111;color:#eee;font:16px/1.5 system-ui;padding:2em">
<h1>Web UI not built</h1>
<p>The Vite/TypeScript client in <code>web/</code> has not been built yet.</p>
<pre>cd web && npm ci && npm run build</pre>
<p>Then rebuild the binary (<code>cargo build</code>).</p>
</body></html>"#;

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let web = manifest.join("web");
    let dist = web.join("dist");
    let index = dist.join("index.html");

    // Re-run when UI sources or the previous build output change.
    for rel in [
        "web/src",
        "web/index.html",
        "web/vite.config.ts",
        "web/package.json",
        "web/package-lock.json",
        "web/tsconfig.json",
    ] {
        println!("cargo:rerun-if-changed={}", manifest.join(rel).display());
    }
    println!("cargo:rerun-if-changed={}", dist.display());

    if web.join("package.json").exists() && needs_build(&web, &index) {
        build_web(&web);
    }

    // include_dir! needs the folder to exist at compile time even when the
    // real build couldn't run — a stub keeps `cargo build`/`cargo test`
    // working on machines without node.
    if !index.exists() {
        let _ = fs::create_dir_all(&dist);
        let _ = fs::write(&index, STUB_HTML);
        println!(
            "cargo:warning=web/dist/index.html missing — embedded stub UI; \
             run `cd web && npm ci && npm run build`"
        );
    }

    // Force this crate to recompile when the embedded tree changes:
    // include_dir doesn't reliably retrack added/removed files, and a
    // stale embed would serve an index.html pointing at missing assets.
    println!("cargo:rustc-env=IC_DIST_FP={}", dist_fingerprint(&dist));
}

/// Sources newer than the last `vite build` output → rebuild.
fn needs_build(web: &Path, index: &Path) -> bool {
    let Some(idx_time) = mtime(index) else {
        return true;
    };
    let mut inputs = vec![
        web.join("index.html"),
        web.join("vite.config.ts"),
        web.join("package.json"),
        web.join("tsconfig.json"),
    ];
    collect_files(&web.join("src"), &mut inputs);
    inputs
        .iter()
        .any(|p| mtime(p).map(|t| t > idx_time).unwrap_or(false))
}

fn build_web(web: &Path) {
    if !web.join("node_modules").exists() {
        if !npm(web, &["ci", "--no-audit", "--no-fund"], "npm ci") {
            return; // no point building without deps
        }
    }
    npm(web, &["run", "build"], "npm run build");
}

fn npm(web: &Path, args: &[&str], what: &str) -> bool {
    match Command::new("npm")
        .arg("--prefix")
        .arg(web)
        .args(args)
        .status()
    {
        Ok(s) if s.success() => true,
        Ok(s) => {
            println!("cargo:warning={what} failed ({s}) — keeping existing web/dist");
            false
        }
        Err(e) => {
            println!("cargo:warning=npm unavailable ({e}) — keeping existing web/dist");
            false
        }
    }
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_files(&p, out);
        } else {
            out.push(p);
        }
    }
}

fn mtime(p: &Path) -> Option<SystemTime> {
    fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// Hash of the dist tree (paths + sizes + mtimes) — any change produces a
/// new IC_DIST_FP and recompiles the embed.
fn dist_fingerprint(dist: &Path) -> u64 {
    let mut files = Vec::new();
    collect_files(dist, &mut files);
    files.sort();
    let mut h = DefaultHasher::new();
    for f in files {
        let rel = f.strip_prefix(dist).unwrap_or(&f);
        rel.hash(&mut h);
        if let Ok(md) = fs::metadata(&f) {
            md.len().hash(&mut h);
            md.modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0)
                .hash(&mut h);
        }
    }
    h.finish()
}
