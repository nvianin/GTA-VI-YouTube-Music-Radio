use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::config::{Config, FeedKind, FeedSpec, log};
use crate::cookies::{build_sapisidhash_headers, read_ytm_cookies};

#[derive(Debug, Clone)]
pub struct Track {
    pub video_id: String,
    pub title: String,
    pub artist: String,
    pub duration: f64,
    pub thumb_url: Option<String>,
    pub stream_url: Option<String>,
    pub url_ts: Option<Instant>,
    pub failed_ts: Option<Instant>,
}

impl Track {
    pub fn new(
        video_id: String,
        raw_title: &str,
        raw_artist: &str,
        duration: f64,
        thumb_url: Option<String>,
    ) -> Self {
        let (title, artist) = clean_title_artist(raw_title, raw_artist);
        Self {
            video_id,
            title,
            artist,
            duration,
            thumb_url,
            stream_url: None,
            url_ts: None,
            failed_ts: None,
        }
    }

    pub fn is_healthy(&self) -> bool {
        match self.failed_ts {
            None => true,
            Some(ts) => ts.elapsed() > Duration::from_secs(600),
        }
    }

    pub fn has_fresh_url(&self) -> bool {
        self.stream_url.is_some()
            && self
                .url_ts
                .map(|t| t.elapsed() < Duration::from_secs(5000))
                .unwrap_or(false)
    }
}

#[derive(Debug, Clone, Default)]
pub struct HomeData {
    pub replay_pl: Option<String>,
    pub listen_again: Vec<Track>,
}

#[derive(Debug, Clone)]
pub struct ResolvedTrack {
    pub title: String,
    pub artist: String,
    pub stream_url: String,
    pub thumb_url: Option<String>,
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub fn clean_title_artist(raw_title: &str, raw_artist: &str) -> (String, String) {
    static RE_SUFFIX: OnceLock<Regex> = OnceLock::new();
    let re = RE_SUFFIX.get_or_init(|| {
        Regex::new(
            r"(?i)\s*[\(\[](?:official\s*(?:music\s*)?(?:video|audio|hd\s*video|lyric\s*video|visuali[sz]er)(?:\s*w/\s*lyrics?)?|audio\s*w/\s*lyrics?|lyric\s*video|lyrics?|audio|hd|hq|4k|visuali[sz]er|mv|from\s+[^\)\]]+)[\)\]]",
        )
        .unwrap()
    });

    let title = {
        let t = raw_title.trim();
        if t.is_empty() { "YouTube Music" } else { t }
    };
    let mut artist = raw_artist.trim().to_string();
    if let Some(stripped) = artist.strip_suffix(" - Topic") {
        artist = stripped.trim().to_string();
    }

    let mut title_clean = re.replace_all(title, "").trim().to_string();
    if title_clean.is_empty() {
        title_clean = title.to_string();
    }

    if let Some((left_raw, right_raw)) = title_clean.split_once(" - ") {
        let left = left_raw.trim();
        let right = right_raw.trim();
        let artist_low = artist.to_ascii_lowercase();
        if !left.is_empty()
            && !right.is_empty()
            && (artist.is_empty()
                || artist_low == "none"
                || artist_low == "various artists"
                || left.chars().count() <= 36)
        {
            if artist.is_empty() || !left.eq_ignore_ascii_case(right) {
                if artist.is_empty()
                    || !title_clean
                        .to_ascii_lowercase()
                        .contains(&artist.to_ascii_lowercase())
                {
                    artist = left.to_string();
                }
                title_clean = right.to_string();
            }
        }
    }

    // Trim bloated YouTube Music composer/songwriter credits (e.g. "JPEGMAFIA, Danny Brown, redveil,
    // Barrington Hendricks, Daniel Dewan Sewell, Marcus Morton" -> "JPEGMAFIA, Danny Brown & redveil")
    // so artist names stay crisp and native on 1 line in GTA VI's Radio Wheel!
    if artist.chars().count() > 38 && artist.contains(',') {
        let parts: Vec<&str> = artist
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if parts.len() >= 3 {
            let mut kept: Vec<&str> = Vec::new();
            let mut total = 0usize;
            for p in &parts {
                let add = p.chars().count() + if kept.is_empty() { 0 } else { 2 };
                if !kept.is_empty() && (kept.len() >= 3 || total + add > 40) {
                    break;
                }
                kept.push(p);
                total += add;
            }
            if kept.len() == 2 {
                artist = format!("{} & {}", kept[0], kept[1]);
            } else if kept.len() >= 3 {
                artist = format!("{}, {} & {}", kept[0], kept[1], kept[2]);
            } else if let Some(first) = kept.first() {
                artist = (*first).to_string();
            }
        }
    }

    if artist.is_empty() {
        artist = "YouTube Music".to_string();
    }

    (truncate_chars(&title_clean, 64), truncate_chars(&artist, 48))
}

fn http_agent(timeout_s: u64) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(timeout_s.min(6)))
        .timeout_read(Duration::from_secs(timeout_s))
        .user_agent("Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0")
        .build()
}

pub fn ytm_fetch_home(cfg: &Config) -> Option<HomeData> {
    let cookies = read_ytm_cookies(cfg.cookies_file.as_deref(), &cfg.browser);
    let origin = "https://music.youtube.com";
    let (auth, cookie_hdr) = build_sapisidhash_headers(&cookies, origin)?;

    let body = serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": "1.20261101.01.00",
                "hl": "en",
            }
        },
        "browseId": "FEmusic_home"
    });

    let resp = http_agent(14)
        .post("https://music.youtube.com/youtubei/v1/browse?prettyPrint=false")
        .set("Content-Type", "application/json")
        .set("Origin", origin)
        .set("Referer", "https://music.youtube.com/")
        .set("Cookie", &cookie_hdr)
        .set("Authorization", &auth)
        .set("X-Goog-AuthUser", "0")
        .send_json(body);

    let data: Value = match resp {
        Ok(r) => match r.into_json() {
            Ok(v) => v,
            Err(e) => {
                log(&format!("YTM browse(FEmusic_home) JSON error: {}", e));
                return None;
            }
        },
        Err(e) => {
            log(&format!("YTM browse(FEmusic_home) error: {}", e));
            return None;
        }
    };

    let mut out = HomeData::default();
    let mut seen = HashSet::new();
    walk_home(&data, &mut out, &mut seen);
    Some(out)
}

fn join_runs(val: Option<&Value>) -> String {
    val.and_then(|v| v.get("runs"))
        .and_then(|r| r.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.get("text").and_then(|t| t.as_str()))
                .collect::<String>()
        })
        .unwrap_or_default()
}

fn best_thumb_from_array(arr: Option<&Vec<Value>>) -> Option<String> {
    let items = arr?;
    let mut best: Option<(u64, String)> = None;
    for item in items {
        let Some(url) = item.get("url").and_then(|u| u.as_str()) else {
            continue;
        };
        if !url.starts_with("http") {
            continue;
        }
        let w = item.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
        let h = item.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
        let score = w * h + if url.contains("googleusercontent.com") { 500_000 } else { 0 };
        if best.as_ref().map(|(s, _)| score >= *s).unwrap_or(true) {
            best = Some((score, url.to_string()));
        }
    }
    best.map(|(_, u)| u)
}

fn walk_home(val: &Value, out: &mut HomeData, seen: &mut HashSet<String>) {
    match val {
        Value::Object(map) => {
            if let Some(sh) = map.get("musicCarouselShelfRenderer") {
                if let Some(contents) = sh.get("contents").and_then(|c| c.as_array()) {
                    for item in contents {
                        walk_home(item, out, seen);
                    }
                }
                return;
            }
            if let Some(it) = map.get("musicTwoRowItemRenderer") {
                let title = join_runs(it.get("title"));
                let sub = join_runs(it.get("subtitle"));
                let nav = it.get("navigationEndpoint");
                let pl = nav
                    .and_then(|n| {
                        n.pointer("/watchPlaylistEndpoint/playlistId")
                            .or_else(|| n.pointer("/watchEndpoint/playlistId"))
                            .or_else(|| n.pointer("/browseEndpoint/browseId"))
                    })
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let mut vid = nav
                    .and_then(|n| n.pointer("/watchEndpoint/videoId"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if vid.is_empty() && pl.starts_with("RDAMVM") && pl.len() == 17 {
                    vid = &pl[6..];
                }
                let thumb = best_thumb_from_array(
                    it.pointer("/thumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails")
                        .and_then(|v| v.as_array()),
                );

                if title.eq_ignore_ascii_case("replay mix") && !pl.is_empty() {
                    let clean_pl = pl.strip_prefix("VL").unwrap_or(pl);
                    out.replay_pl = Some(clean_pl.to_string());
                } else if vid.len() == 11 && !title.is_empty() && seen.insert(vid.to_string()) {
                    let mut parts: Vec<&str> = sub
                        .split('•')
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .collect();
                    if let Some(first) = parts.first() {
                        if matches!(
                            first.to_ascii_lowercase().as_str(),
                            "song" | "video" | "single" | "ep" | "album"
                        ) {
                            parts.remove(0);
                        }
                    }
                    let artist = parts.first().copied().unwrap_or("");
                    out.listen_again
                        .push(Track::new(vid.to_string(), &title, artist, 0.0, thumb));
                }
            }
            for v in map.values() {
                walk_home(v, out, seen);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                walk_home(v, out, seen);
            }
        }
        _ => {}
    }
}

pub fn cookie_args(cfg: &Config) -> Vec<String> {
    let mut args = Vec::new();
    push_cookie_args(&mut args, cfg);
    args
}

fn push_cookie_args(args: &mut Vec<String>, cfg: &Config) {
    if let Some(ref cf) = cfg.cookies_file {
        args.push("--cookies".into());
        args.push(cf.to_string_lossy().into_owned());
    } else if !cfg.browser.is_empty() {
        args.push("--cookies-from-browser".into());
        args.push(cfg.browser.clone());
    }
}

fn run_ytdlp(args: &[String], timeout: Duration) -> Option<String> {
    let mut cmd = Command::new("yt-dlp");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }

    let mut child = cmd.spawn().ok()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let out_thr = std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = String::new();
        if let Some(mut s) = stdout_pipe {
            let _ = s.read_to_string(&mut buf);
        }
        buf
    });
    let err_thr = std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = String::new();
        if let Some(mut s) = stderr_pipe {
            let _ = s.read_to_string(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = out_thr.join().unwrap_or_default();
                let _stderr = err_thr.join().unwrap_or_default();
                if status.success() && !stdout.trim().is_empty() {
                    return Some(stdout);
                }
                return None;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_thr.join();
                    let _ = err_thr.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(35));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn parse_ytdlp_entries(json_str: &str, seen: &mut HashSet<String>) -> Vec<Track> {
    let Ok(val) = serde_json::from_str::<Value>(json_str) else {
        return Vec::new();
    };
    let Some(entries) = val.get("entries").and_then(|e| e.as_array()) else {
        return Vec::new();
    };
    let mut tracks = Vec::with_capacity(entries.len());
    for e in entries {
        let Some(obj) = e.as_object() else {
            continue;
        };
        let vid = obj.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if vid.len() != 11 || !seen.insert(vid.to_string()) {
            continue;
        }
        let title = obj.get("title").and_then(|v| v.as_str()).unwrap_or("");
        if title == "[Deleted video]" || title == "[Private video]" {
            continue;
        }
        let artist = obj
            .get("artist")
            .or_else(|| obj.get("uploader"))
            .or_else(|| obj.get("channel"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let dur = obj.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let thumb = obj
            .get("thumbnail")
            .and_then(|v| v.as_str())
            .filter(|s| s.starts_with("http"))
            .map(String::from)
            .or_else(|| best_thumb_from_array(obj.get("thumbnails").and_then(|v| v.as_array())));
        tracks.push(Track::new(vid.to_string(), title, artist, dur, thumb));
    }
    tracks
}

pub fn fetch_feed_tracks(cfg: &Config, feed: &FeedSpec, home: Option<&HomeData>) -> Vec<Track> {
    let t0 = Instant::now();
    if let FeedKind::ListenAgain = feed.kind {
        let mut tracks: Vec<Track> = home.map(|h| h.listen_again.clone()).unwrap_or_default();
        if !tracks.is_empty() {
            let mut seen: HashSet<String> = tracks.iter().map(|t| t.video_id.clone()).collect();
            let seed = tracks[0].video_id.clone();
            let rad_url = format!("https://music.youtube.com/watch?v={}&list=RDAMVM{}", seed, seed);
            let mut args = Vec::new();
            push_cookie_args(&mut args, cfg);
            args.extend(
                [
                    "--flat-playlist",
                    "--playlist-end",
                    "25",
                    "--dump-single-json",
                    "--no-warnings",
                    &rad_url,
                ]
                .into_iter()
                .map(String::from),
            );
            if let Some(out) = run_ytdlp(&args, Duration::from_secs(24)) {
                tracks.extend(parse_ytdlp_entries(&out, &mut seen));
            }
            log(&format!(
                "Preloaded '{}' ({} tracks, {:.1}s)",
                feed.name,
                tracks.len(),
                t0.elapsed().as_secs_f32()
            ));
            return tracks;
        }
    }

    let url = match &feed.kind {
        FeedKind::Supermix => {
            "https://music.youtube.com/playlist?list=RDTMAK5uy_kset8DisdE7LSD4TNjEVvrKRTmG7a56sY"
                .to_string()
        }
        FeedKind::Replay => {
            let pl = home
                .and_then(|h| h.replay_pl.as_deref())
                .unwrap_or("RDTMAK5uy_nilrsVWxrKskY0ZUpVZ3zpB0u4LwWTVJ4");
            format!("https://music.youtube.com/playlist?list={}", pl)
        }
        FeedKind::ListenAgain => {
            // Fallback if FEmusic_home had no cookies
            "https://music.youtube.com/playlist?list=RDCLAK5uy_kmPRjHDECIcuVwnKsx2Ng7fyNgFKWNJFs"
                .to_string()
        }
        FeedKind::Liked => "https://music.youtube.com/playlist?list=LM".to_string(),
        FeedKind::CustomPlaylist(u) => u.clone(),
    };

    let mut args = Vec::new();
    push_cookie_args(&mut args, cfg);
    args.extend(
        [
            "--flat-playlist",
            "--playlist-end",
            "40",
            "--dump-single-json",
            "--no-warnings",
            &url,
        ]
        .into_iter()
        .map(String::from),
    );

    let mut tracks = Vec::new();
    let mut seen = HashSet::new();
    if let Some(out) = run_ytdlp(&args, Duration::from_secs(28)) {
        tracks = parse_ytdlp_entries(&out, &mut seen);
    }

    // Cookie-free fallback for custom / public playlists if browser cookie extraction failed
    if tracks.is_empty() && (!cfg.browser.is_empty() || cfg.cookies_file.is_some()) {
        if matches!(feed.kind, FeedKind::CustomPlaylist(_) | FeedKind::Supermix) {
            let fallback_args: Vec<String> = [
                "--flat-playlist",
                "--playlist-end",
                "40",
                "--dump-single-json",
                "--no-warnings",
                &url,
            ]
            .into_iter()
            .map(String::from)
            .collect();
            if let Some(out) = run_ytdlp(&fallback_args, Duration::from_secs(22)) {
                tracks = parse_ytdlp_entries(&out, &mut seen);
            }
        }
    }

    log(&format!(
        "Preloaded '{}' ({} tracks, {:.1}s)",
        feed.name,
        tracks.len(),
        t0.elapsed().as_secs_f32()
    ));
    tracks
}

/// Fast pure-Rust InnerTube `IOS` `/youtubei/v1/player` audio resolver (~160 ms, zero Python/yt-dlp!).
/// Probes the returned `googlevideo.com` URL with a 1-byte Range request (~60 ms) so PO-token-gated
/// tracks fail in ~220 ms instead of hanging ffmpeg, while all playable tracks start in ~350 ms total!
fn resolve_ios_direct_url(
    video_id: &str,
    fallback_title: &str,
    fallback_artist: &str,
) -> Option<ResolvedTrack> {
    if video_id.len() != 11 {
        return None;
    }
    const IOS_UA: &str = "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X)";
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_millis(1800))
        .timeout_read(Duration::from_millis(2500))
        .user_agent(IOS_UA)
        .build();
    let body = serde_json::json!({
        "videoId": video_id,
        "context": {
            "client": {
                "clientName": "IOS",
                "clientVersion": "20.10.4",
                "deviceMake": "Apple",
                "deviceModel": "iPhone16,2",
                "osName": "iPhone",
                "osVersion": "18.3.2.22D82",
            }
        }
    });
    let resp = agent
        .post("https://www.youtube.com/youtubei/v1/player?prettyPrint=false")
        .set("Content-Type", "application/json")
        .send_json(body)
        .ok()?;
    let data: Value = resp.into_json().ok()?;
    if data.pointer("/playabilityStatus/status").and_then(|v| v.as_str()) != Some("OK") {
        return None;
    }
    let formats = data.pointer("/streamingData/adaptiveFormats")?.as_array()?;
    let mut best_url: Option<String> = None;
    let mut best_score: i64 = -1;
    for f in formats {
        let mime = f.get("mimeType").and_then(|v| v.as_str()).unwrap_or("");
        if !mime.starts_with("audio/") {
            continue;
        }
        let Some(u) = f.get("url").and_then(|v| v.as_str()) else {
            continue;
        };
        if !u.starts_with("http") {
            continue;
        }
        let br = f.get("bitrate").and_then(|v| v.as_i64()).unwrap_or(0);
        let opus_bonus = if mime.contains("opus") { 100_000 } else { 0 };
        let score = br + opus_bonus;
        if score > best_score {
            best_score = score;
            best_url = Some(u.to_string());
        }
    }
    let stream_url = best_url?;
    // 60ms Range probe: confirm HTTP 200/206 before returning so gated 403 URLs immediately fall through!
    let probe = agent
        .get(&stream_url)
        .set("Range", "bytes=0-1023")
        .call()
        .ok()?;
    if probe.status() != 200 && probe.status() != 206 {
        return None;
    }
    let raw_t = data
        .pointer("/videoDetails/title")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_title);
    let raw_a = data
        .pointer("/videoDetails/author")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_artist);
    let thumb = data
        .pointer("/videoDetails/thumbnail/thumbnails")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.last())
        .and_then(|v| v.get("url"))
        .and_then(|v| v.as_str())
        .filter(|s| s.starts_with("http"))
        .map(String::from);
    let (t_clean, a_clean) = clean_title_artist(raw_t, raw_a);
    Some(ResolvedTrack {
        title: t_clean,
        artist: a_clean,
        stream_url,
        thumb_url: thumb,
    })
}

pub fn resolve_stream_url(
    cfg: &Config,
    video_id: &str,
    fallback_title: &str,
    fallback_artist: &str,
    force_cookies: bool,
) -> Option<ResolvedTrack> {
    // 1) Ultra-fast (~220ms) native Rust InnerTube IOS path — zero Python/yt-dlp startup!
    if !force_cookies {
        if let Some(fast) = resolve_ios_direct_url(video_id, fallback_title, fallback_artist) {
            return Some(fast);
        }
    }

    let url = format!("https://music.youtube.com/watch?v={}", video_id);
    let fmt = "bestaudio/best";
    let print_tpl = "%(artist,uploader,channel)s\t%(track,title)s\t%(url)s\t%(thumbnail)s";

    // 2) `tv_simply`: proven non-403 direct HTTPS/audio URL with ZERO 5-second tv_samsung ad-wait gate!
    let a_tv_simply: Vec<String> = [
        "--extractor-args",
        "youtube:player_client=tv_simply",
        "-f",
        fmt,
        "--no-playlist",
        "--no-warnings",
        "--print",
        print_tpl,
        &url,
    ]
    .into_iter()
    .map(String::from)
    .collect();

    // 3) Authenticated browser cookies (`web_music,web`): also zero ad-wait and handles age/account-gated tracks.
    let mut a_cookies: Vec<String> = Vec::new();
    push_cookie_args(&mut a_cookies, cfg);
    a_cookies.extend(
        [
            "--extractor-args",
            "youtube:player_client=web_music,web,tv_simply",
            "-f",
            fmt,
            "--no-playlist",
            "--no-warnings",
            "--print",
            print_tpl,
            &url,
        ]
        .into_iter()
        .map(String::from),
    );

    let a_default: Vec<String> = [
        "-f", fmt, "--no-playlist", "--no-warnings", "--print", print_tpl, &url,
    ]
    .into_iter()
    .map(String::from)
    .collect();

    let attempts: Vec<&[String]> = if force_cookies {
        vec![&a_cookies, &a_tv_simply, &a_default]
    } else {
        vec![&a_tv_simply, &a_cookies, &a_default]
    };

    for cmd_args in attempts {
        let Some(stdout) = run_ytdlp(cmd_args, Duration::from_secs(14)) else {
            continue;
        };
        let Some(line) = stdout.lines().map(str::trim).filter(|l| !l.is_empty()).last() else {
            continue;
        };
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 3 && parts[2].starts_with("http") {
            let meta_a = if parts[0] != "NA" && !parts[0].is_empty() {
                parts[0]
            } else {
                fallback_artist
            };
            let meta_t = if parts[1] != "NA" && !parts[1].is_empty() {
                parts[1]
            } else {
                fallback_title
            };
            let thumb = parts
                .get(3)
                .copied()
                .filter(|s| s.starts_with("http"))
                .map(String::from);
            let (t_clean, a_clean) = clean_title_artist(meta_t, meta_a);
            return Some(ResolvedTrack {
                title: t_clean,
                artist: a_clean,
                stream_url: parts[2].to_string(),
                thumb_url: thumb,
            });
        }
    }

    log(&format!("Resolve failed for {} ({})", video_id, fallback_title));
    None
}

pub fn fetch_sponsorblock(video_id: &str) -> (Vec<(f64, f64)>, f64) {
    if video_id.len() != 11 {
        return (Vec::new(), 0.0);
    }
    // Only skip genuine non-music skits/ads (`music_offtopic`, `sponsor`, `selfpromo`, `interaction`).
    // Never request generic YouTuber `intro`/`outro`/`preview` categories — they falsely chop real
    // instrumental song intros like Pink Floyd's *Wish You Were Here* (16.6s) or Neil Young's *Harvest Moon*!
    let url = format!(
        "https://sponsor.ajay.app/api/skipSegments?categories=%5B%22music_offtopic%22%2C%22sponsor%22%2C%22selfpromo%22%2C%22interaction%22%5D&videoID={}",
        video_id
    );
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_millis(1200))
        .timeout_read(Duration::from_millis(1800))
        .user_agent("GTAVI-YTMusic-Radio/1.1")
        .build();

    let Ok(resp) = agent.get(&url).call() else {
        return (Vec::new(), 0.0);
    };
    let Ok(Value::Array(items)) = resp.into_json::<Value>() else {
        return (Vec::new(), 0.0);
    };

    let mut raw: Vec<(f64, f64, i64, bool)> = Vec::new();
    let mut vid_dur = 0.0_f64;
    for item in items {
        if item
            .get("actionType")
            .and_then(|v| v.as_str())
            .unwrap_or("skip")
            != "skip"
        {
            continue;
        }
        let votes = item.get("votes").and_then(|v| v.as_i64()).unwrap_or(0);
        if votes < 0 {
            continue;
        }
        let locked = item.get("locked").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
        if let Some(d) = item.get("videoDuration").and_then(|v| v.as_f64()) {
            if d > vid_dur {
                vid_dur = d;
            }
        }
        if let Some(seg) = item.get("segment").and_then(|v| v.as_array()) {
            if seg.len() == 2 {
                if let (Some(s), Some(e)) = (seg[0].as_f64(), seg[1].as_f64()) {
                    if e > s + 0.35 && s >= 0.0 {
                        raw.push((s, e, votes, locked));
                    }
                }
            }
        }
    }

    // Filter out unverified tiny mid-song edits (e.g. a 1.1s votes=0 music_offtopic cut right
    // inside a song), while still keeping genuine leading intros, trailing outros, and verified skits.
    let mut filtered: Vec<(f64, f64)> = Vec::new();
    for (s, e, votes, locked) in raw {
        let dur = e - s;
        let is_intro = s <= 3.0;
        let is_outro = vid_dur > 20.0 && e >= (vid_dur - 6.0);
        if !is_intro && !is_outro && (dur < 4.0 || (votes <= 0 && !locked)) {
            continue;
        }
        filtered.push((s, e));
    }

    if filtered.is_empty() {
        return (Vec::new(), vid_dur);
    }
    filtered.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut merged = vec![filtered[0]];
    for (s, e) in filtered.into_iter().skip(1) {
        let last = merged.last_mut().unwrap();
        if s <= last.1 + 0.45 {
            if e > last.1 {
                last.1 = e;
            }
        } else {
            merged.push((s, e));
        }
    }
    (merged, vid_dur)
}

pub fn ytm_search_song(query: &str) -> Option<Track> {
    // 1. Ultra-fast cookie-free YouTube Music InnerTube Songs search (~350-500ms)
    let body = serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": "1.20261101.01.00",
                "hl": "en"
            }
        },
        "query": query,
        "params": "EgWKAQIIAWoMEAMQBBAJEAoQBRAV"
    });

    if let Ok(resp) = http_agent(8)
        .post("https://music.youtube.com/youtubei/v1/search?prettyPrint=false")
        .set("Content-Type", "application/json")
        .set("Origin", "https://music.youtube.com")
        .set("Referer", "https://music.youtube.com/")
        .send_json(body)
    {
        if let Ok(data) = resp.into_json::<Value>() {
            let mut hit: Option<Track> = None;
            walk_search_hit(&data, &mut hit);
            if hit.is_some() {
                return hit;
            }
        }
    }

    // 2. Fallback: yt-dlp ytsearch1
    let q_arg = format!("ytsearch1:{}", query);
    let args: Vec<String> = [
        "--flat-playlist",
        "--dump-single-json",
        "--no-warnings",
        &q_arg,
    ]
    .into_iter()
    .map(String::from)
    .collect();
    if let Some(out) = run_ytdlp(&args, Duration::from_secs(15)) {
        let mut seen = HashSet::new();
        let mut tracks = parse_ytdlp_entries(&out, &mut seen);
        if !tracks.is_empty() {
            return Some(tracks.remove(0));
        }
    }
    None
}

fn find_watch_video_id(val: &Value) -> Option<String> {
    match val {
        Value::Object(map) => {
            if let Some(we) = map.get("watchEndpoint") {
                if let Some(v) = we.get("videoId").and_then(|s| s.as_str()) {
                    if v.len() == 11 {
                        return Some(v.to_string());
                    }
                }
            }
            for v in map.values() {
                if let Some(found) = find_watch_video_id(v) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for v in arr {
                if let Some(found) = find_watch_video_id(v) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn walk_search_hit(val: &Value, hit: &mut Option<Track>) {
    if hit.is_some() {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(rend) = map.get("musicResponsiveListItemRenderer") {
                if let Some(vid) = find_watch_video_id(rend) {
                    let cols = rend
                        .get("flexColumns")
                        .and_then(|c| c.as_array())
                        .map(|v| v.as_slice())
                        .unwrap_or(&[]);
                    let title = cols
                        .first()
                        .and_then(|c| c.pointer("/musicResponsiveListItemFlexColumnRenderer/text"))
                        .map(|v| join_runs(Some(v)))
                        .unwrap_or_default();
                    let artist = cols
                        .get(1)
                        .and_then(|c| {
                            c.pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs")
                        })
                        .and_then(|r| r.as_array())
                        .and_then(|runs| {
                            runs.iter()
                                .filter_map(|x| x.get("text").and_then(|t| t.as_str()))
                                .map(str::trim)
                                .find(|s| !matches!(*s, "" | "•" | "&" | ","))
                        })
                        .unwrap_or("YouTube Music");
                    let thumb = best_thumb_from_array(
                        rend.pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
                            .and_then(|v| v.as_array()),
                    );
                    if !title.is_empty() {
                        *hit = Some(Track::new(vid, &title, artist, 0.0, thumb));
                        return;
                    }
                }
                return;
            }
            for v in map.values() {
                walk_search_hit(v, hit);
                if hit.is_some() {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for v in arr {
                walk_search_hit(v, hit);
                if hit.is_some() {
                    return;
                }
            }
        }
        _ => {}
    }
}

pub fn fetch_song_radio(cfg: &Config, seed_vid: &str) -> Vec<Track> {
    let mut seen = HashSet::new();
    seen.insert(seed_vid.to_string());

    // 1. Cookie-free YouTube RD<vid> mix (fast, never blocked by cookie auth)
    let rd_url = format!("https://www.youtube.com/watch?v={}&list=RD{}", seed_vid, seed_vid);
    let rd_args: Vec<String> = [
        "--flat-playlist",
        "--playlist-end",
        "25",
        "--dump-single-json",
        "--no-warnings",
        &rd_url,
    ]
    .into_iter()
    .map(String::from)
    .collect();
    if let Some(out) = run_ytdlp(&rd_args, Duration::from_secs(20)) {
        let extra = parse_ytdlp_entries(&out, &mut seen);
        if !extra.is_empty() {
            log(&format!(
                "SEARCH Song Radio (RD mix) found +{} tracks",
                extra.len()
            ));
            return extra;
        }
    }

    // 2. YouTube Music RDAMVM<vid> mix with cookies
    let ytm_url = format!(
        "https://music.youtube.com/watch?v={}&list=RDAMVM{}",
        seed_vid, seed_vid
    );
    let mut ytm_args = Vec::new();
    push_cookie_args(&mut ytm_args, cfg);
    ytm_args.extend(
        [
            "--flat-playlist",
            "--playlist-end",
            "25",
            "--dump-single-json",
            "--no-warnings",
            &ytm_url,
        ]
        .into_iter()
        .map(String::from),
    );
    if let Some(out) = run_ytdlp(&ytm_args, Duration::from_secs(20)) {
        let extra = parse_ytdlp_entries(&out, &mut seen);
        if !extra.is_empty() {
            log(&format!(
                "SEARCH Song Radio (RDAMVM mix) found +{} tracks",
                extra.len()
            ));
            return extra;
        }
    }

    Vec::new()
}

pub fn collect_cache_stats(sb_cache: &HashMap<String, (Vec<(f64, f64)>, f64)>) -> usize {
    sb_cache.len()
}
