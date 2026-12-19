use serde::Deserialize;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const PCM_HOST: &str = "127.0.0.1";
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub const BYTES_PER_FRAME: usize = (CHANNELS as usize) * 2;
/// 50 ms PCM packet = 2400 frames = 9600 bytes
pub const CHUNK_BYTES: usize = (SAMPLE_RATE as usize * BYTES_PER_FRAME * 50) / 1000;

pub fn log(msg: &str) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    println!("[YT_MUSIC {:02}:{:02}:{:02}Z] {}", h, m, s, msg);
}

#[derive(Debug, Clone)]
pub struct FeedSpec {
    pub name: String,
    pub kind: FeedKind,
}

#[derive(Debug, Clone)]
pub enum FeedKind {
    Supermix,
    Replay,
    ListenAgain,
    Liked,
    CustomPlaylist(String),
}

#[derive(Debug, Clone)]
pub struct Config {
    pub browser: String,
    pub cookies_file: Option<PathBuf>,
    pub custom_playlists: Vec<(String, String)>,
    pub pcm_port: u16,
    pub http_port: u16,
    pub album_art: bool,
    pub sponsorblock: bool,
    pub voice_search: bool,
    pub stt_url: Option<String>,
    pub stt_lang: String,
    pub cache_dir: PathBuf,
    pub config_path: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
struct TomlRoot {
    #[serde(default)]
    radio: TomlRadio,
}

#[derive(Debug, Default, Deserialize)]
struct TomlRadio {
    browser: Option<String>,
    cookies_file: Option<String>,
    playlists: Option<Vec<String>>,
    pcm_port: Option<u16>,
    http_port: Option<u16>,
    album_art: Option<bool>,
    sponsorblock: Option<bool>,
    voice_search: Option<bool>,
    stt_url: Option<String>,
    stt_lang: Option<String>,
}

impl Config {
    pub fn load() -> Self {
        let cli_cfg = parse_cli_config_arg();
        let cfg_path = cli_cfg.or_else(discover_toml_path);
        let mut root = TomlRoot::default();
        let mut base_dir = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

        if let Some(ref p) = cfg_path {
            if let Ok(raw) = fs::read_to_string(p) {
                match toml::from_str::<TomlRoot>(&raw) {
                    Ok(parsed) => {
                        root = parsed;
                        if let Some(parent) = p.parent() {
                            base_dir = parent.to_path_buf();
                        }
                    }
                    Err(e) => log(&format!("Config parse warning ({}): {}", p.display(), e)),
                }
            }
        }

        let r = root.radio;

        let raw_browser = env::var("GTAVI_YT_BROWSER")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or(r.browser)
            .unwrap_or_else(|| "auto".to_string());
        let browser = resolve_browser(&raw_browser);

        let cookies_file = env::var("GTAVI_YT_COOKIES")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or(r.cookies_file.filter(|s| !s.trim().is_empty()))
            .map(|s| {
                let p = PathBuf::from(&s);
                if p.is_absolute() { p } else { base_dir.join(p) }
            })
            .filter(|p| p.is_file());

        let mut custom_playlists = Vec::new();
        if let Some(pls) = r.playlists {
            for (idx, item) in pls.into_iter().enumerate() {
                let trimmed = item.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some((name, url)) = trimmed.split_once('|') {
                    let n = name.trim();
                    let u = url.trim();
                    if !u.is_empty() {
                        custom_playlists.push((
                            if n.is_empty() { format!("Playlist {}", idx + 1) } else { n.to_string() },
                            u.to_string(),
                        ));
                    }
                } else {
                    custom_playlists.push((format!("Playlist {}", idx + 1), trimmed.to_string()));
                }
            }
        }

        let pcm_port = env::var("GTAVI_YT_PCM_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .or(r.pcm_port)
            .unwrap_or(8793);

        let http_port = env::var("GTAVI_YT_HTTP_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .or(r.http_port)
            .unwrap_or(8794);

        let album_art = env_bool("GTAVI_YT_ALBUM_ART").or(r.album_art).unwrap_or(true);
        let sponsorblock = env_bool("GTAVI_YT_SPONSORBLOCK").or(r.sponsorblock).unwrap_or(true);
        let voice_search = env_bool("GTAVI_YT_VOICE_SEARCH").or(r.voice_search).unwrap_or(true);

        let stt_url = env::var("GTAVI_YT_STT_URL")
            .ok()
            .or_else(|| env::var("GTAVI_STT_URL").ok())
            .filter(|s| !s.trim().is_empty())
            .or(r.stt_url.filter(|s| !s.trim().is_empty()));

        let stt_lang = env::var("GTAVI_YT_STT_LANG")
            .ok()
            .or(r.stt_lang)
            .unwrap_or_default()
            .trim()
            .to_string();

        let cache_dir = env::var("GTAVI_YT_CACHE_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_cache_dir);

        Self {
            browser,
            cookies_file,
            custom_playlists,
            pcm_port,
            http_port,
            album_art,
            sponsorblock,
            voice_search,
            stt_url,
            stt_lang,
            cache_dir,
            config_path: cfg_path,
        }
    }

    pub fn build_feeds(&self) -> Vec<FeedSpec> {
        let mut feeds = Vec::new();
        for (name, url) in &self.custom_playlists {
            feeds.push(FeedSpec {
                name: name.clone(),
                kind: FeedKind::CustomPlaylist(url.clone()),
            });
        }
        feeds.push(FeedSpec {
            name: "My Supermix".to_string(),
            kind: FeedKind::Supermix,
        });
        feeds.push(FeedSpec {
            name: "Replay Mix".to_string(),
            kind: FeedKind::Replay,
        });
        feeds.push(FeedSpec {
            name: "Listen Again".to_string(),
            kind: FeedKind::ListenAgain,
        });
        feeds.push(FeedSpec {
            name: "Liked Music".to_string(),
            kind: FeedKind::Liked,
        });
        feeds
    }
}

fn parse_cli_config_arg() -> Option<PathBuf> {
    let mut args = env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--config" || a == "-c" {
            return args.next().map(PathBuf::from);
        }
        if let Some(rest) = a.strip_prefix("--config=") {
            return Some(PathBuf::from(rest));
        }
    }
    None
}

fn discover_toml_path() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(cwd) = env::current_dir() {
        candidates.push(cwd.join("yt_music_radio.toml"));
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("yt_music_radio.toml"));
            if let Some(p1) = dir.parent() {
                candidates.push(p1.join("yt_music_radio.toml"));
                if let Some(p2) = p1.parent() {
                    candidates.push(p2.join("yt_music_radio.toml"));
                }
            }
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn env_bool(key: &str) -> Option<bool> {
    env::var(key).ok().map(|v| {
        let l = v.trim().to_ascii_lowercase();
        !(l == "0" || l == "false" || l == "off" || l == "no")
    })
}

fn default_cache_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Ok(la) = env::var("LOCALAPPDATA") {
            return PathBuf::from(la).join("gtavi-ytmusic");
        }
    }
    if let Ok(xdg) = env::var("XDG_CACHE_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("gtavi-ytmusic");
        }
    }
    if let Ok(home) = env::var("HOME") {
        return PathBuf::from(home).join(".cache").join("gtavi-ytmusic");
    }
    env::temp_dir().join("gtavi-ytmusic")
}

fn resolve_browser(raw: &str) -> String {
    let l = raw.trim().to_ascii_lowercase();
    if l == "none" || l == "off" || l == "false" {
        return String::new();
    }
    if l != "auto" && !l.is_empty() {
        return l;
    }
    // Auto-detect installed browser with profile cookies (Firefox first!)
    if crate::cookies::find_newest_firefox_cookies().is_some() {
        return "firefox".to_string();
    }
    if let Ok(home) = env::var("HOME") {
        let checks = [
            ("chrome", Path::new(&home).join(".config/google-chrome")),
            ("brave", Path::new(&home).join(".config/BraveSoftware/Brave-Browser")),
            ("chromium", Path::new(&home).join(".config/chromium")),
            ("edge", Path::new(&home).join(".config/microsoft-edge")),
        ];
        for (name, p) in checks {
            if p.is_dir() {
                return name.to_string();
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(la) = env::var("LOCALAPPDATA") {
            let checks = [
                ("chrome", Path::new(&la).join("Google/Chrome/User Data")),
                ("brave", Path::new(&la).join("BraveSoftware/Brave-Browser/User Data")),
                ("edge", Path::new(&la).join("Microsoft/Edge/User Data")),
            ];
            for (name, p) in checks {
                if p.is_dir() {
                    return name.to_string();
                }
            }
        }
    }
    String::new()
}
