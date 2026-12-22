mod art;
mod audio;
mod config;
mod cookies;
mod radio;
mod server;
mod voice;
mod ytm;

use config::{Config, PCM_HOST, log};
use radio::YtMusicRadio;
use server::{log_bind_error, run_http_server, spawn_pcm_server};
use std::sync::Arc;

fn main() {
    let cfg = Config::load();
    let pcm_port = cfg.pcm_port;
    let http_port = cfg.http_port;
    let browser_disp = if cfg.cookies_file.is_some() {
        "cookies.txt".to_string()
    } else if cfg.browser.is_empty() {
        "none (public mixes)".to_string()
    } else {
        cfg.browser.clone()
    };
    let stt_disp = cfg
        .stt_url
        .as_deref()
        .unwrap_or("google-web (built-in zero-key default)");
    let cfg_disp = cfg
        .config_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "defaults/env".to_string());

    log(&format!(
        "Starting Rust YT MUSIC daemon v{} (PCM tcp://{}:{}, API http://{}:{}, browser={}, stt={}, cfg={}, cache={})",
        env!("CARGO_PKG_VERSION"),
        PCM_HOST,
        pcm_port,
        PCM_HOST,
        http_port,
        browser_disp,
        stt_disp,
        cfg_disp,
        cfg.cache_dir.display()
    ));

    let radio = YtMusicRadio::new(cfg);

    if let Err(e) = spawn_pcm_server(Arc::clone(&radio), pcm_port) {
        log_bind_error("PCM TCP", pcm_port, &e);
        radio.shutdown();
        std::process::exit(1);
    }

    if let Err(e) = run_http_server(Arc::clone(&radio), http_port) {
        log_bind_error("HTTP API", http_port, &e);
        radio.shutdown();
        std::process::exit(1);
    }

    radio.shutdown();
}
