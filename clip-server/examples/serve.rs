//! Standalone server for testing the HTTP API without the Tauri shell.
//!
//!   cargo run -p clip-server --example serve -- 8765
//!
//! Then open http://127.0.0.1:8765/ in a browser.

use std::path::PathBuf;

fn clip_home() -> PathBuf {
    clip_server::ffmpeg::clip_home_dir().unwrap_or_else(|| PathBuf::from(".clip-video"))
}

fn main() {
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(8765);
    let web_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../web/dist");
    let (ffmpeg_bin, ffprobe_bin) =
        clip_server::ffmpeg::resolve_bins(std::path::Path::new("."), None, None);
    let base = clip_home();
    let cfg = clip_server::ServerConfig {
        host: "127.0.0.1".into(),
        port,
        web_dir,
        ffmpeg_bin,
        ffprobe_bin,
        autosave_dir: base.join("autosave"),
        out_dir: base.join("output"),
    };
    println!("clip-video server on http://127.0.0.1:{port}/");
    clip_server::run(cfg).unwrap();
}
