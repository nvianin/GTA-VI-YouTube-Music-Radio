use rand::seq::SliceRandom;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::art::{ArtEntry, ArtManager};
use crate::audio::{PopResult, PrebufferedStream, build_ffmpeg_args};
use crate::config::{Config, FeedSpec, SAMPLE_RATE, log};
use crate::voice::{
    VoiceSession, clean_voice_query, normalize_pcm_to_wav, transcribe_google_web, transcribe_wav,
};
use crate::ytm::{
    Track, collect_cache_stats, fetch_feed_tracks, fetch_song_radio, fetch_sponsorblock,
    resolve_stream_url, ytm_fetch_home, ytm_search_song,
};

struct FeedSlot {
    spec: FeedSpec,
    tracks: Vec<Track>,
    saved_idx: usize,
    loaded: bool,
    loading: bool,
}

struct HistoryEntry {
    feed_idx: usize,
    custom_feed_label: Option<String>,
    queue: Vec<Track>,
    track_idx: usize,
}

struct RadioInner {
    feeds: Vec<FeedSlot>,
    feed_idx: usize,
    queue: Vec<Track>,
    track_idx: usize,
    play_history: Vec<HistoryEntry>,
    track_gen: u64,
    nav_seq: u64,
    last_nav_dir: i32,
    tuned: bool,
    paused: bool,
    last_tuned_ts: Option<Instant>,
    playing: bool,
    loading_feed: bool,
    custom_feed_label: Option<String>,
    voice_status: Option<(String, String)>,
    voice_status_until: Option<Instant>,
    recent_ring: VecDeque<Vec<u8>>,
    sb_cache: HashMap<String, (Vec<(f64, f64)>, f64)>,
    url_cache: HashMap<String, (String, Instant, String, String, Option<String>)>,
}

pub struct YtMusicRadio {
    pub cfg: Config,
    inner: Mutex<RadioInner>,
    wake_cv: Condvar,
    skip_flag: AtomicBool,
    stop_flag: AtomicBool,
    voice_listening: AtomicBool,
    voice_busy: AtomicBool,
    voice_gen: AtomicU64,
    voice_duck_bits: std::sync::atomic::AtomicU32,
    active_stream: Mutex<Option<Arc<PrebufferedStream>>>,
    prebuf: Mutex<HashMap<String, Arc<PrebufferedStream>>>,
    pcm_clients: Mutex<Vec<TcpStream>>,
    voice_session: Mutex<Option<(u64, VoiceSession)>>,
    pub art: Arc<ArtManager>,
}

struct VoiceBusyGuard(Arc<YtMusicRadio>);

impl Drop for VoiceBusyGuard {
    fn drop(&mut self) {
        self.0.voice_busy.store(false, Ordering::Release);
    }
}

impl YtMusicRadio {
    pub fn new(cfg: Config) -> Arc<Self> {
        let specs = cfg.build_feeds();
        let feeds: Vec<FeedSlot> = specs
            .into_iter()
            .map(|spec| FeedSlot {
                spec,
                tracks: Vec::new(),
                saved_idx: 0,
                loaded: false,
                loading: true,
            })
            .collect();

        let art = ArtManager::new(cfg.album_art, cfg.cache_dir.clone());

        let radio = Arc::new(Self {
            cfg,
            inner: Mutex::new(RadioInner {
                feeds,
                feed_idx: 0,
                queue: Vec::new(),
                track_idx: 0,
                play_history: Vec::new(),
                track_gen: 1,
                nav_seq: 1,
                last_nav_dir: 1,
                tuned: false,
                paused: false,
                last_tuned_ts: None,
                playing: false,
                loading_feed: true,
                custom_feed_label: None,
                voice_status: None,
                voice_status_until: None,
                recent_ring: VecDeque::with_capacity(8),
                sb_cache: HashMap::new(),
                url_cache: HashMap::new(),
            }),
            wake_cv: Condvar::new(),
            skip_flag: AtomicBool::new(false),
            stop_flag: AtomicBool::new(false),
            voice_listening: AtomicBool::new(false),
            voice_busy: AtomicBool::new(false),
            voice_gen: AtomicU64::new(0),
            voice_duck_bits: std::sync::atomic::AtomicU32::new(1.0_f32.to_bits()),
            active_stream: Mutex::new(None),
            prebuf: Mutex::new(HashMap::new()),
            pcm_clients: Mutex::new(Vec::new()),
            voice_session: Mutex::new(None),
            art,
        });

        // 1. Parallel startup preloader for ALL feeds + ALL album art!
        {
            let r = Arc::clone(&radio);
            let _ = thread::Builder::new()
                .name("preload-feeds".into())
                .spawn(move || r.preload_all_feeds());
        }
        // 2. Real-time PCM stream worker
        {
            let r = Arc::clone(&radio);
            let _ = thread::Builder::new()
                .name("stream-worker".into())
                .spawn(move || r.stream_worker());
        }
        // 3. Aggressive RAM PCM + URL + SponsorBlock prebuffer manager
        {
            let r = Arc::clone(&radio);
            let _ = thread::Builder::new()
                .name("prefetch-pcm".into())
                .spawn(move || r.prefetch_worker());
        }
        // 4. Background URL + SponsorBlock pre-resolver across current & other feeds
        {
            let r = Arc::clone(&radio);
            let _ = thread::Builder::new()
                .name("prefetch-urls".into())
                .spawn(move || r.url_preresolve_worker());
        }

        radio
    }

    pub fn shutdown(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.skip_flag.store(true, Ordering::SeqCst);
        self.wake_cv.notify_all();
        self.kill_active_stream();
        self.clear_all_prebufs();
        self.art.shutdown();
    }

    pub fn is_stopped(&self) -> bool {
        self.stop_flag.load(Ordering::Relaxed)
    }

    /// Preload ALL configured feeds in parallel right at daemon startup!
    fn preload_all_feeds(self: Arc<Self>) {
        let t_start = Instant::now();
        let specs: Vec<(usize, FeedSpec)> = {
            let st = self.inner.lock().unwrap();
            st.feeds
                .iter()
                .enumerate()
                .map(|(i, s)| (i, s.spec.clone()))
                .collect()
        };

        // Fetch FEmusic_home ONCE and share across Replay Mix & Listen Again!
        let home = Arc::new(ytm_fetch_home(&self.cfg));
        let mut handles = Vec::with_capacity(specs.len());

        for (idx, spec) in specs {
            let r = Arc::clone(&self);
            let h_ref = Arc::clone(&home);
            let handle = thread::spawn(move || {
                let tracks = fetch_feed_tracks(&r.cfg, &spec, h_ref.as_ref().as_ref());
                r.on_feed_preloaded(idx, tracks);
            });
            handles.push(handle);
        }

        for h in handles {
            let _ = h.join();
        }

        // If feed 0 came back empty (e.g. cookies missing), fall back to first non-empty feed
        {
            let mut st = self.inner.lock().unwrap();
            if st.queue.is_empty() {
                if let Some((fb_idx, fb_tracks)) = st
                    .feeds
                    .iter()
                    .enumerate()
                    .find(|(_, s)| !s.tracks.is_empty())
                    .map(|(i, s)| (i, s.tracks.clone()))
                {
                    st.feed_idx = fb_idx;
                    st.queue = fb_tracks;
                    st.track_idx = 0;
                    st.loading_feed = false;
                    st.track_gen += 1;
                    self.wake_cv.notify_all();
                } else {
                    st.loading_feed = false;
                }
            }
        }

        let (total_tracks, loaded_feeds) = {
            let st = self.inner.lock().unwrap();
            let lt = st.feeds.iter().filter(|f| !f.tracks.is_empty()).count();
            let tt: usize = st.feeds.iter().map(|f| f.tracks.len()).sum();
            (tt, lt)
        };
        log(&format!(
            "Startup feed preload complete: {}/{} feeds, {} total tracks queued in {:.1}s (art & PCM prebuffering in background)",
            loaded_feeds,
            self.inner.lock().unwrap().feeds.len(),
            total_tracks,
            t_start.elapsed().as_secs_f32()
        ));
    }

    fn on_feed_preloaded(&self, idx: usize, tracks: Vec<Track>) {
        // Immediately enqueue ALL thumbnails of this feed (track 0..2 high priority, rest normal)
        for (i, tr) in tracks.iter().enumerate() {
            let hi = (idx == 0 && i < 4) || i == 0;
            self.art.enqueue(&tr.video_id, tr.thumb_url.clone(), hi);
        }

        let mut st = self.inner.lock().unwrap();
        if idx >= st.feeds.len() {
            return;
        }
        st.feeds[idx].tracks = tracks.clone();
        st.feeds[idx].loaded = true;
        st.feeds[idx].loading = false;

        // If this is the currently selected feed and queue is empty, activate it immediately!
        if idx == st.feed_idx && st.custom_feed_label.is_none() && st.queue.is_empty() && !tracks.is_empty() {
            st.queue = tracks;
            st.track_idx = 0;
            st.loading_feed = false;
            st.track_gen += 1;
            self.wake_cv.notify_all();
        }
    }

    pub fn add_pcm_client(&self, sock: TcpStream) {
        self.set_tuned(true);
        let preroll: Vec<Vec<u8>> = {
            let st = self.inner.lock().unwrap();
            let len = st.recent_ring.len();
            st.recent_ring
                .iter()
                .skip(len.saturating_sub(2))
                .cloned()
                .collect()
        };
        let mut s = sock;
        for ch in preroll {
            if s.write_all(&ch).is_err() {
                return;
            }
        }
        self.pcm_clients.lock().unwrap().push(s);
    }

    pub fn remove_pcm_client(&self, peer_port: u16) {
        let still = {
            let mut clients = self.pcm_clients.lock().unwrap();
            clients.retain(|c| c.peer_addr().map(|a| a.port() != peer_port).unwrap_or(false));
            clients.len()
        };
        if still == 0 {
            self.set_tuned(false);
        }
    }

    pub fn set_tuned(&self, on: bool) {
        let mut st = self.inner.lock().unwrap();
        let was = st.tuned;
        st.tuned = on;
        if on {
            st.last_tuned_ts = Some(Instant::now());
            self.wake_cv.notify_all();
        } else if was {
            st.paused = false;
            st.last_tuned_ts = Some(Instant::now());
            self.wake_cv.notify_all();
        }
        drop(st);
        if on && !was {
            log("GTA VI tuned ON -> YT MUSIC");
        } else if !on && was {
            log("GTA VI tuned OFF (holding track paused on exact beat up to 90s)");
        }
    }

    pub fn set_paused(&self, paused: bool) {
        let changed = {
            let mut st = self.inner.lock().unwrap();
            let was = st.paused;
            st.paused = paused;
            self.wake_cv.notify_all();
            was != paused
        };
        if changed {
            log(if paused {
                "GTA VI paused (Map/Menu) -> YT MUSIC frozen on exact beat"
            } else {
                "GTA VI resumed -> YT MUSIC unpaused"
            });
        }
    }

    fn is_actively_tuned(&self) -> bool {
        let has_client = !self.pcm_clients.lock().unwrap().is_empty();
        if has_client {
            return true;
        }
        let st = self.inner.lock().unwrap();
        if st.tuned {
            return true;
        }
        st.last_tuned_ts
            .map(|t| t.elapsed() < Duration::from_secs(3))
            .unwrap_or(false)
    }

    pub fn cmd_next(self: &Arc<Self>) {
        let mut need_reload_feed: Option<usize> = None;
        let mut art_enq: Option<(String, Option<String>)> = None;
        {
            let mut st = self.inner.lock().unwrap();
            if st.queue.len() <= 1 {
                let fidx = st.feed_idx;
                if let Some(slot) = st.feeds.get(fidx) {
                    if slot.tracks.len() > 1 {
                        // Instant 0ms fallback from preloaded feed cache!
                        let cur_vid = st.queue.first().map(|t| t.video_id.clone());
                        let mut fresh = slot.tracks.clone();
                        if let Some(cv) = cur_vid {
                            fresh.retain(|t| t.video_id != cv);
                        }
                        if !fresh.is_empty() {
                            push_history_locked(&mut st);
                            st.custom_feed_label = None;
                            st.queue = fresh;
                            st.track_idx = 0;
                            st.track_gen += 1;
                            st.nav_seq += 1;
                            st.last_nav_dir = 1;
                            st.recent_ring.clear();
                            let tr = &st.queue[0];
                            art_enq = Some((tr.video_id.clone(), tr.thumb_url.clone()));
                            log(&format!(
                                "NEXT (from 1-track queue) -> instant cached '{}' [1/{}] {} - {}",
                                st.feeds[fidx].spec.name,
                                st.queue.len(),
                                tr.artist,
                                tr.title
                            ));
                        }
                    } else if !st.loading_feed {
                        need_reload_feed = Some(fidx);
                    }
                }
            } else {
                push_history_locked(&mut st);
                st.last_nav_dir = 1;
                if let Some((idx, len, vid, thumb, artist, title)) = step_index_locked(&mut st, 1) {
                    st.track_gen += 1;
                    st.nav_seq += 1;
                    st.recent_ring.clear();
                    if st.custom_feed_label.is_none() {
                        let fi = st.feed_idx;
                        if let Some(slot) = st.feeds.get_mut(fi) {
                            slot.saved_idx = idx;
                        }
                    }
                    art_enq = Some((vid, thumb));
                    log(&format!("NEXT -> [{}/{}] {} - {}", idx + 1, len, artist, title));
                }
            }
        }
        if let Some((vid, thumb)) = art_enq {
            self.art.enqueue(&vid, thumb, true);
            self.skip_flag.store(true, Ordering::SeqCst);
            self.kill_active_stream();
            self.wake_cv.notify_all();
        } else if let Some(fidx) = need_reload_feed {
            self.cmd_feed(Some(fidx));
        }
    }

    pub fn cmd_prev(&self) {
        let mut art_enq: Option<(String, Option<String>)> = None;
        {
            let mut st = self.inner.lock().unwrap();
            st.last_nav_dir = -1;
            let cur_vid = st.queue.get(st.track_idx).map(|t| t.video_id.clone());
            let mut restored_hist = false;
            while let Some(prev) = st.play_history.pop() {
                if prev.queue.is_empty() {
                    continue;
                }
                let pidx = prev.track_idx.min(prev.queue.len() - 1);
                if cur_vid.as_deref() == Some(prev.queue[pidx].video_id.as_str()) {
                    continue;
                }
                let tr = &prev.queue[pidx];
                let vid = tr.video_id.clone();
                let thumb = tr.thumb_url.clone();
                let artist = tr.artist.clone();
                let title = tr.title.clone();
                let len = prev.queue.len();
                st.feed_idx = prev.feed_idx.min(st.feeds.len().saturating_sub(1));
                st.custom_feed_label = prev.custom_feed_label;
                st.queue = prev.queue;
                st.track_idx = pidx;
                st.loading_feed = false;
                st.track_gen += 1;
                st.nav_seq += 1;
                st.recent_ring.clear();
                if st.custom_feed_label.is_none() {
                    let fi = st.feed_idx;
                    if let Some(slot) = st.feeds.get_mut(fi) {
                        slot.saved_idx = pidx;
                    }
                }
                art_enq = Some((vid, thumb));
                log(&format!(
                    "PREV (history) -> [{}/{}] {} - {}",
                    pidx + 1,
                    len,
                    artist,
                    title
                ));
                restored_hist = true;
                break;
            }
            if !restored_hist {
                if let Some((idx, len, vid, thumb, artist, title)) = step_index_locked(&mut st, -1) {
                    st.track_gen += 1;
                    st.nav_seq += 1;
                    st.recent_ring.clear();
                    if st.custom_feed_label.is_none() {
                        let fi = st.feed_idx;
                        if let Some(slot) = st.feeds.get_mut(fi) {
                            slot.saved_idx = idx;
                        }
                    }
                    art_enq = Some((vid, thumb));
                    log(&format!("PREV -> [{}/{}] {} - {}", idx + 1, len, artist, title));
                }
            }
        }
        if let Some((vid, thumb)) = art_enq {
            self.art.enqueue(&vid, thumb, true);
        }
        self.skip_flag.store(true, Ordering::SeqCst);
        self.kill_active_stream();
        self.wake_cv.notify_all();
    }

    pub fn cmd_feed(self: &Arc<Self>, idx_opt: Option<usize>) {
        let (target, cached_hit, feed_name, art_enq) = {
            let mut st = self.inner.lock().unwrap();
            push_history_locked(&mut st);
            let n = st.feeds.len().max(1);
            let target = match idx_opt {
                Some(i) => i % n,
                None => (st.feed_idx + 1) % n,
            };
            // Save current track position in previous feed
            if st.custom_feed_label.is_none() {
                let prev = st.feed_idx;
                let prev_tidx = st.track_idx;
                if let Some(slot) = st.feeds.get_mut(prev) {
                    slot.saved_idx = prev_tidx;
                }
            }

            st.custom_feed_label = None;
            st.feed_idx = target;
            let name = st.feeds[target].spec.name.clone();

            if !st.feeds[target].tracks.is_empty() {
                // INSTANT 0ms SWITCH FROM PRELOADED FEED CACHE!
                let tracks = st.feeds[target].tracks.clone();
                let start_idx = st.feeds[target].saved_idx.min(tracks.len() - 1);
                let first = &tracks[start_idx];
                let art_pair = (first.video_id.clone(), first.thumb_url.clone());
                st.queue = tracks;
                st.track_idx = start_idx;
                st.loading_feed = false;
                st.track_gen += 1;
                st.nav_seq += 1;
                st.last_nav_dir = 1;
                st.recent_ring.clear();
                (target, true, name, Some(art_pair))
            } else {
                st.loading_feed = true;
                st.track_gen += 1;
                (target, false, name, None)
            }
        };

        if let Some((vid, thumb)) = art_enq {
            self.art.enqueue(&vid, thumb, true);
        }

        if cached_hit {
            log(&format!("FEED -> '{}' [INSTANT 0ms cached switch]", feed_name));
            self.skip_flag.store(true, Ordering::SeqCst);
            self.kill_active_stream();
            self.wake_cv.notify_all();
        } else {
            log(&format!("FEED -> '{}' (fetching...)", feed_name));
            let r = Arc::clone(self);
            thread::spawn(move || {
                let spec = {
                    let st = r.inner.lock().unwrap();
                    st.feeds[target].spec.clone()
                };
                let home = ytm_fetch_home(&r.cfg);
                let tracks = fetch_feed_tracks(&r.cfg, &spec, home.as_ref());
                for (i, tr) in tracks.iter().enumerate() {
                    r.art.enqueue(&tr.video_id, tr.thumb_url.clone(), i < 3);
                }
                let mut st = r.inner.lock().unwrap();
                st.feeds[target].tracks = tracks.clone();
                st.feeds[target].loaded = true;
                st.feeds[target].loading = false;
                if st.feed_idx == target {
                    st.loading_feed = false;
                    if !tracks.is_empty() {
                        st.queue = tracks;
                        st.track_idx = 0;
                        st.track_gen += 1;
                        st.nav_seq += 1;
                        st.last_nav_dir = 1;
                        st.recent_ring.clear();
                    }
                }
                drop(st);
                r.skip_flag.store(true, Ordering::SeqCst);
                r.kill_active_stream();
                r.wake_cv.notify_all();
            });
        }
    }

    pub fn cmd_shuffle(&self) {
        let mut st = self.inner.lock().unwrap();
        if st.queue.len() > 2 {
            let tidx = st.track_idx;
            let cur = st.queue.remove(tidx);
            let mut rng = rand::rng();
            st.queue.shuffle(&mut rng);
            st.queue.insert(0, cur);
            st.track_idx = 0;
            st.track_gen += 1;
            let feed_name = st.feeds[st.feed_idx].spec.name.clone();
            let qlen = st.queue.len();
            if st.custom_feed_label.is_none() {
                let fi = st.feed_idx;
                st.feeds[fi].tracks = st.queue.clone();
                st.feeds[fi].saved_idx = 0;
            }
            log(&format!("Shuffled '{}' ({} tracks)", feed_name, qlen));
        }
    }

    pub fn cmd_voice_start(self: &Arc<Self>) {
        if !self.cfg.voice_search {
            self.set_voice_status("Voice Search disabled", "Enable in yt_music_radio.toml", 2.5);
            return;
        }
        let mut guard = self.voice_session.lock().unwrap();
        if guard.is_some()
            || self
                .voice_busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return;
        }
        match VoiceSession::start() {
            Ok(sess) => {
                let started_at = sess.started_at;
                let my_gen = self.voice_gen.fetch_add(1, Ordering::AcqRel) + 1;
                *guard = Some((my_gen, sess));
                self.voice_listening.store(true, Ordering::SeqCst);
                drop(guard);

                self.set_voice_status("Listening...", "Speak song name, then release", 0.0);
                self.broadcast_chime(&[(587.3, 0.045), (880.0, 0.055)]);
                log("VOICE PTT -> Listening...");

                // 10-second safety watchdog
                let r = Arc::clone(self);
                thread::spawn(move || {
                    thread::sleep(Duration::from_secs(10));
                    let still = r
                        .voice_session
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|(g, s)| *g == my_gen && s.started_at == started_at)
                        .unwrap_or(false);
                    if still {
                        r.cmd_voice_stop();
                    }
                });
            }
            Err(e) => {
                self.voice_busy.store(false, Ordering::Release);
                drop(guard);
                log(&e);
                #[cfg(windows)]
                let hint = "Check Windows mic privacy";
                #[cfg(not(windows))]
                let hint = "Install pw-record / arecord";
                self.set_voice_status("No mic recorder", hint, 3.0);
            }
        }
    }

    pub fn cmd_voice_stop(self: &Arc<Self>) {
        let sess = {
            let mut guard = self.voice_session.lock().unwrap();
            guard.take()
        };
        let Some((my_gen, session)) = sess else {
            return;
        };
        let busy_guard = VoiceBusyGuard(Arc::clone(self));

        // Ignore accidental micro-taps (< 320 ms) so tapping Start never flashes "Nothing heard"!
        if session.started_at.elapsed() < Duration::from_millis(320) {
            self.voice_listening.store(false, Ordering::SeqCst);
            thread::spawn(move || {
                let _busy = busy_guard;
                let _ = session.stop_and_collect(0);
            });
            if self.voice_gen.load(Ordering::Acquire) == my_gen {
                let mut st = self.inner.lock().unwrap();
                st.voice_status = None;
                st.voice_status_until = None;
                st.track_gen += 1;
            }
            return;
        }

        // Keep the music ducked and hold off the stop chime during the 450 ms post-release
        // grace tail so neither music nor chime bleeds into the final words!
        let r = Arc::clone(self);
        thread::spawn(move || {
            let raw_pcm = session.stop_and_collect(450);
            r.voice_listening.store(false, Ordering::SeqCst);
            drop(busy_guard);
            if r.voice_gen.load(Ordering::Acquire) != my_gen {
                return;
            }
            r.broadcast_chime(&[(784.0, 0.040), (523.3, 0.050)]);
            r.set_voice_status("Transcribing...", "YT MUSIC Voice Search", 0.0);

            let (wav_opt, loudest, gain) = normalize_pcm_to_wav(&raw_pcm, 16_000);
            let Some(wav_bytes) = wav_opt else {
                log(&format!(
                    "VOICE PTT -> nothing heard (rms={:.0}, bytes={})",
                    loudest,
                    raw_pcm.len()
                ));
                if r.voice_gen.load(Ordering::Acquire) == my_gen {
                    r.set_voice_status("Nothing heard", "Hold Start & speak", 2.2);
                }
                return;
            };
            let t0 = Instant::now();
            let (backend_name, raw_text) = if let Some(ref stt_url) = r.cfg.stt_url {
                ("custom-url", transcribe_wav(stt_url, &r.cfg.stt_lang, &wav_bytes))
            } else {
                ("google-web", transcribe_google_web(&r.cfg.stt_lang, &wav_bytes))
            };
            let query = clean_voice_query(&raw_text);
            log(&format!(
                "VOICE STT [{}] ({}ms, rms={:.0}, gain=x{:.1}): {:?} -> query={:?}",
                backend_name,
                t0.elapsed().as_millis(),
                loudest,
                gain,
                raw_text,
                query
            ));
            if r.voice_gen.load(Ordering::Acquire) != my_gen {
                return;
            }
            let qlow = query.to_ascii_lowercase();
            if query.is_empty()
                || matches!(qlow.as_str(), "you" | "thank you" | "silence" | "[blank_audio]")
            {
                r.set_voice_status("Didn't catch that", "Try holding Start again", 2.2);
                return;
            }
            r.cmd_search_inner(query, my_gen);
        });
    }

    pub fn cmd_search(self: &Arc<Self>, raw_query: String) {
        let my_gen = self.voice_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.cmd_search_inner(raw_query, my_gen);
    }

    fn cmd_search_inner(self: &Arc<Self>, raw_query: String, my_gen: u64) {
        let q = clean_voice_query(&raw_query);
        if q.is_empty() || self.voice_gen.load(Ordering::Acquire) != my_gen {
            return;
        }
        self.set_voice_status("Searching...", &q, 0.0);
        let Some(tr) = ytm_search_song(&q) else {
            log(&format!("SEARCH '{}' -> no results", q));
            if self.voice_gen.load(Ordering::Acquire) == my_gen {
                self.set_voice_status("No match", &q, 2.8);
            }
            return;
        };
        if self.voice_gen.load(Ordering::Acquire) != my_gen {
            return;
        }
        log(&format!(
            "SEARCH '{}' -> Prebuffering '{} - {}' ({}) before switching!",
            q, tr.artist, tr.title, tr.video_id
        ));
        self.art.enqueue(&tr.video_id, tr.thumb_url.clone(), true);
        self.set_voice_status(&tr.title, "Loading track...", 0.0);

        // Keep the current song playing seamlessly while we resolve + decode the first 150ms of
        // the searched track (with automatic non-403 fallback retry BEFORE cutting the current song!).
        let mut ready_pb: Option<Arc<PrebufferedStream>> = None;
        let sb_r = Arc::clone(self);
        let sb_vid = tr.video_id.clone();
        let sb_handle = thread::spawn(move || sb_r.get_sponsorblock_cached(&sb_vid));
        let mut stream_url_opt = self.resolve_track_url(&tr, false);
        let (skips, sb_dur) = sb_handle.join().unwrap_or_else(|_| (Vec::new(), 0.0));
        let eff_dur = if sb_dur > 0.0 { sb_dur } else { tr.duration };
        for attempt in 0..2 {
            if self.voice_gen.load(Ordering::Acquire) != my_gen {
                break;
            }
            let Some(ref u) = stream_url_opt else {
                break;
            };
            let (ff_args, sb_note) = build_ffmpeg_args(u, &skips, eff_dur);
            if let Ok(pb) = PrebufferedStream::spawn(tr.video_id.clone(), &ff_args, sb_note) {
                if pb.wait_ready(3, Duration::from_secs(5)) {
                    ready_pb = Some(pb);
                    break;
                }
                let err_hint = pb.err_text();
                pb.close();
                if err_hint.contains("403") {
                    // Direct googlevideo URL rejected raw ffmpeg with 403 -> jump straight to yt-dlp pipe
                    break;
                }
                if attempt == 0 {
                    log(&format!(
                        "SEARCH prebuffer retry ({}) -> switching to fallback client for '{}'",
                        if err_hint.is_empty() { "empty" } else { &err_hint },
                        tr.title
                    ));
                    self.inner.lock().unwrap().url_cache.remove(&tr.video_id);
                    stream_url_opt = self.resolve_track_url(&tr, true);
                }
            } else {
                break;
            }
        }
        if ready_pb.is_none() && self.voice_gen.load(Ordering::Acquire) == my_gen {
            log(&format!(
                "SEARCH direct URL failed -> piping via yt-dlp fallback for '{}'",
                tr.title
            ));
            let cargs = crate::ytm::cookie_args(&self.cfg);
            if let Ok(pb) = PrebufferedStream::spawn_ytdlp_pipe(
                tr.video_id.clone(),
                &cargs,
                "yt-dlp pipe".into(),
            ) {
                if pb.wait_ready(3, Duration::from_secs(16)) {
                    ready_pb = Some(pb);
                } else {
                    pb.close();
                }
            }
        }

        if self.voice_gen.load(Ordering::Acquire) != my_gen {
            if let Some(pb) = ready_pb {
                pb.close();
            }
            return;
        }

        let Some(pb) = ready_pb else {
            log(&format!("SEARCH '{}' -> track '{}' unavailable", q, tr.title));
            self.set_voice_status("Track unavailable", &tr.title, 2.8);
            return;
        };

        let seed_vid = tr.video_id.clone();
        let seed_title = tr.title.clone();
        let (my_seq_opt, displaced_pb) = {
            let mut st = self.inner.lock().unwrap();
            if self.voice_gen.load(Ordering::Acquire) != my_gen {
                (None, Some(pb))
            } else {
                push_history_locked(&mut st);
                st.voice_status = None;
                st.voice_status_until = None;
                let short_t: String = tr.title.chars().take(28).collect();
                st.custom_feed_label = Some(format!("Radio: {}", short_t));
                st.queue = vec![tr];
                st.track_idx = 0;
                st.track_gen += 1;
                st.nav_seq += 1;
                st.last_nav_dir = 1;
                st.recent_ring.clear();
                let old = self.prebuf.lock().unwrap().insert(seed_vid.clone(), pb);
                (Some(st.nav_seq), old)
            }
        };
        if let Some(old) = displaced_pb {
            old.close();
        }
        let Some(my_seq) = my_seq_opt else {
            return;
        };
        self.skip_flag.store(true, Ordering::SeqCst);
        self.kill_active_stream();
        self.wake_cv.notify_all();

        let r = Arc::clone(self);
        thread::spawn(move || {
            let mut extra = fetch_song_radio(&r.cfg, &seed_vid);
            if extra.is_empty() {
                // Guarantee a multi-track queue immediately from preloaded current feed!
                let st = r.inner.lock().unwrap();
                if let Some(slot) = st.feeds.get(st.feed_idx) {
                    extra = slot
                        .tracks
                        .iter()
                        .filter(|t| t.video_id != seed_vid)
                        .cloned()
                        .collect();
                    if !extra.is_empty() {
                        log(&format!(
                            "SEARCH Song Radio fallback appended +{} cached tracks from '{}'",
                            extra.len(),
                            slot.spec.name
                        ));
                    }
                }
            }
            if !extra.is_empty() {
                for (i, t) in extra.iter().enumerate() {
                    r.art.enqueue(&t.video_id, t.thumb_url.clone(), i < 3);
                }
                let mut st = r.inner.lock().unwrap();
                if st.nav_seq == my_seq
                    && st
                        .queue
                        .first()
                        .map(|t| t.video_id == seed_vid)
                        .unwrap_or(false)
                {
                    st.queue.extend(extra);
                    st.track_gen += 1;
                    log(&format!(
                        "Song Radio ready after '{}' ({} tracks queued)",
                        seed_title,
                        st.queue.len()
                    ));
                }
            }
        });
    }

    fn set_voice_status(&self, title: &str, artist: &str, ttl_s: f64) {
        let mut st = self.inner.lock().unwrap();
        st.voice_status = Some((title.to_string(), artist.to_string()));
        st.voice_status_until = if ttl_s > 0.0 {
            Some(Instant::now() + Duration::from_secs_f64(ttl_s))
        } else {
            None
        };
        st.track_gen += 1;
    }

    fn broadcast_pcm(&self, chunk: &[u8]) {
        let target_gain: f32 = if self.voice_listening.load(Ordering::Relaxed) {
            0.14
        } else {
            1.0
        };
        let mut cur_gain = f32::from_bits(self.voice_duck_bits.load(Ordering::Relaxed));
        if !cur_gain.is_finite() || !(0.0..=1.0).contains(&cur_gain) {
            cur_gain = target_gain;
        }
        let payload: Vec<u8> = if (cur_gain - 1.0).abs() > 0.002 || (target_gain - 1.0).abs() > 0.002 {
            // Smooth per-frame CarPlay-style ramp (~45ms attack, ~90ms release @ 48 kHz)
            let alpha = if target_gain < cur_gain { 0.0014_f32 } else { 0.0007_f32 };
            let mut out = Vec::with_capacity(chunk.len());
            for frame in chunk.chunks_exact(4) {
                cur_gain += (target_gain - cur_gain) * alpha;
                let l = (i16::from_le_bytes([frame[0], frame[1]]) as f32 * cur_gain) as i16;
                let r = (i16::from_le_bytes([frame[2], frame[3]]) as f32 * cur_gain) as i16;
                out.extend_from_slice(&l.to_le_bytes());
                out.extend_from_slice(&r.to_le_bytes());
            }
            if (target_gain - cur_gain).abs() < 0.002 {
                cur_gain = target_gain;
            }
            self.voice_duck_bits.store(cur_gain.to_bits(), Ordering::Relaxed);
            out
        } else {
            chunk.to_vec()
        };

        {
            let mut st = self.inner.lock().unwrap();
            if st.recent_ring.len() >= 8 {
                st.recent_ring.pop_front();
            }
            st.recent_ring.push_back(payload.clone());
        }

        let mut clients = self.pcm_clients.lock().unwrap();
        clients.retain_mut(|c| c.write_all(&payload).is_ok());
    }

    fn broadcast_chime(&self, tones: &[(f64, f64)]) {
        let mut raw = Vec::new();
        let amp = 5200.0_f64;
        for &(freq, dur_s) in tones {
            let n = ((SAMPLE_RATE as f64) * dur_s).round().max(1.0) as usize;
            for i in 0..n {
                let env = (std::f64::consts::PI * (i as f64) / (n as f64)).sin();
                let v = (amp
                    * env
                    * (2.0 * std::f64::consts::PI * freq * (i as f64) / (SAMPLE_RATE as f64)).sin())
                    as i16;
                let b = v.to_le_bytes();
                raw.extend_from_slice(&b);
                raw.extend_from_slice(&b);
            }
        }
        let mut clients = self.pcm_clients.lock().unwrap();
        clients.retain_mut(|c| c.write_all(&raw).is_ok());
    }

    fn kill_active_stream(&self) {
        let st = self.active_stream.lock().unwrap().take();
        if let Some(s) = st {
            s.close();
        }
    }

    fn clear_all_prebufs(&self) {
        let drained: Vec<Arc<PrebufferedStream>> = {
            let mut map = self.prebuf.lock().unwrap();
            map.drain().map(|(_, v)| v).collect()
        };
        for pb in drained {
            pb.close();
        }
    }

    fn take_prebuf(&self, video_id: &str) -> Option<Arc<PrebufferedStream>> {
        let pb = self.prebuf.lock().unwrap().remove(video_id)?;
        if pb.is_dead_empty() {
            pb.close();
            return None;
        }
        Some(pb)
    }

    fn get_sponsorblock_cached(&self, video_id: &str) -> (Vec<(f64, f64)>, f64) {
        if !self.cfg.sponsorblock {
            return (Vec::new(), 0.0);
        }
        if let Some(cached) = self.inner.lock().unwrap().sb_cache.get(video_id).cloned() {
            return cached;
        }
        let res = fetch_sponsorblock(video_id);
        let mut st = self.inner.lock().unwrap();
        if st.sb_cache.len() > 1024 {
            st.sb_cache.clear();
        }
        st.sb_cache.insert(video_id.to_string(), res.clone());
        res
    }

    fn resolve_track_url(&self, tr: &Track, force_cookies: bool) -> Option<String> {
        if !force_cookies {
            if let Some((url, ts, _, _, _)) = self.inner.lock().unwrap().url_cache.get(&tr.video_id) {
                if ts.elapsed() < Duration::from_secs(5400) {
                    return Some(url.clone());
                }
            }
        }

        let resolved = resolve_stream_url(
            &self.cfg,
            &tr.video_id,
            &tr.title,
            &tr.artist,
            force_cookies,
        )?;

        {
            let mut st = self.inner.lock().unwrap();
            st.url_cache.insert(
                tr.video_id.clone(),
                (
                    resolved.stream_url.clone(),
                    Instant::now(),
                    resolved.title.clone(),
                    resolved.artist.clone(),
                    resolved.thumb_url.clone(),
                ),
            );
            // Update live track metadata if present in queue or cached feeds
            let mut cur_updated = false;
            let cur_idx = st.track_idx;
            for (i, qt) in st.queue.iter_mut().enumerate() {
                if qt.video_id == tr.video_id {
                    qt.title = resolved.title.clone();
                    qt.artist = resolved.artist.clone();
                    qt.stream_url = Some(resolved.stream_url.clone());
                    qt.url_ts = Some(Instant::now());
                    if qt.thumb_url.is_none() {
                        qt.thumb_url = resolved.thumb_url.clone();
                    }
                    if i == cur_idx {
                        cur_updated = true;
                    }
                }
            }
            if cur_updated {
                st.track_gen += 1;
            }
        }
        self.art.enqueue(&tr.video_id, resolved.thumb_url.or_else(|| tr.thumb_url.clone()), false);
        Some(resolved.stream_url)
    }

    fn ensure_prebuf_for(&self, tr: &Track) {
        let mut died_once = false;
        {
            let mut map = self.prebuf.lock().unwrap();
            if let Some(existing) = map.get(&tr.video_id) {
                if existing.is_dead_empty() {
                    if let Some(old) = map.remove(&tr.video_id) {
                        drop(map);
                        old.close();
                        self.inner.lock().unwrap().url_cache.remove(&tr.video_id);
                        died_once = true;
                    }
                } else {
                    return;
                }
            }
        }

        let Some(stream_url) = self.resolve_track_url(tr, died_once) else {
            self.mark_track_failed(&tr.video_id);
            return;
        };
        let (skips, sb_dur) = self.get_sponsorblock_cached(&tr.video_id);
        let eff_dur = if sb_dur > 0.0 { sb_dur } else { tr.duration };
        let (ff_args, sb_note) = build_ffmpeg_args(&stream_url, &skips, eff_dur);
        let Ok(pb) = PrebufferedStream::spawn(tr.video_id.clone(), &ff_args, sb_note) else {
            return;
        };
        let mut map = self.prebuf.lock().unwrap();
        if map.contains_key(&tr.video_id) {
            drop(map);
            pb.close();
        } else {
            map.insert(tr.video_id.clone(), pb);
        }
    }

    fn mark_track_failed(&self, video_id: &str) {
        let mut st = self.inner.lock().unwrap();
        st.url_cache.remove(video_id);
        for t in &mut st.queue {
            if t.video_id == video_id {
                t.failed_ts = Some(Instant::now());
                t.stream_url = None;
            }
        }
    }

    /// Pre-decodes up to 5.0s PCM in RAM for:
    ///   - Tuned:   next (+1), prev (-1), next (+2), AND track #0 of the NEXT feed!
    ///   - Untuned: current (0), next (+1), AND track #0 of the NEXT feed!
    fn prefetch_worker(self: Arc<Self>) {
        while !self.stop_flag.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(350));

            let tuned = self.is_actively_tuned();
            let (targets, cur_tr) = {
                let st = self.inner.lock().unwrap();
                let n = st.queue.len();
                if n == 0 {
                    continue;
                }
                let cur_idx = st.track_idx.min(n - 1);
                let cur = st.queue[cur_idx].clone();
                let mut tlist: Vec<Track> = Vec::with_capacity(4);
                let mut seen: HashSet<String> = HashSet::new();

                if tuned {
                    seen.insert(cur.video_id.clone());
                    for off in [1isize, -1isize, 2isize] {
                        for step in 1..=n.min(5) {
                            let idx = ((cur_idx as isize) + off * (step as isize))
                                .rem_euclid(n as isize) as usize;
                            let cand = &st.queue[idx];
                            if cand.is_healthy() && seen.insert(cand.video_id.clone()) {
                                tlist.push(cand.clone());
                                break;
                            }
                        }
                    }
                } else {
                    if cur.is_healthy() && seen.insert(cur.video_id.clone()) {
                        tlist.push(cur.clone());
                    }
                    if n > 1 {
                        let cand1 = &st.queue[(cur_idx + 1) % n];
                        if cand1.is_healthy() && seen.insert(cand1.video_id.clone()) {
                            tlist.push(cand1.clone());
                        }
                    }
                }

                // ALSO pre-decode the entry track of the NEXT feed so Switch Feed starts in <15ms!
                let nf = st.feeds.len();
                if nf > 1 {
                    let next_feed = (st.feed_idx + 1) % nf;
                    if let Some(slot) = st.feeds.get(next_feed) {
                        if !slot.tracks.is_empty() {
                            let idx = slot.saved_idx.min(slot.tracks.len() - 1);
                            let cand = &slot.tracks[idx];
                            if cand.is_healthy() && seen.insert(cand.video_id.clone()) {
                                tlist.push(cand.clone());
                            }
                        }
                    }
                }

                (tlist, cur)
            };

            let mut keep_vids: HashSet<String> = targets.iter().map(|t| t.video_id.clone()).collect();
            keep_vids.insert(cur_tr.video_id.clone());
            let to_close: Vec<Arc<PrebufferedStream>> = {
                let mut map = self.prebuf.lock().unwrap();
                let stale_keys: Vec<String> = map
                    .keys()
                    .filter(|k| !keep_vids.contains(*k))
                    .cloned()
                    .collect();
                stale_keys
                    .into_iter()
                    .filter_map(|k| map.remove(&k))
                    .collect()
            };
            for pb in to_close {
                pb.close();
            }

            self.art.enqueue(&cur_tr.video_id, cur_tr.thumb_url.clone(), true);
            for t in &targets {
                if self.stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                self.art.enqueue(&t.video_id, t.thumb_url.clone(), true);
                self.ensure_prebuf_for(t);
            }
        }
    }

    /// Background URL + SponsorBlock pre-resolver:
    /// Keeps yt-dlp stream URLs + SponsorBlock hot for +1..+6, -1..-2 in current feed
    /// AND track #0..#1 of EVERY other loaded feed so rapid skipping & feed cycling never stalls!
    fn url_preresolve_worker(self: Arc<Self>) {
        while !self.stop_flag.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(800));

            let candidates: Vec<Track> = {
                let st = self.inner.lock().unwrap();
                let mut out = Vec::new();
                let mut seen = HashSet::new();

                let n = st.queue.len();
                if n > 0 {
                    let cur = st.track_idx.min(n - 1);
                    for off in [1isize, 2, 3, -1, 4, 5, 6, -2] {
                        let idx = ((cur as isize) + off).rem_euclid(n as isize) as usize;
                        let tr = &st.queue[idx];
                        if tr.is_healthy() && !tr.has_fresh_url() && seen.insert(tr.video_id.clone())
                        {
                            let already = st
                                .url_cache
                                .get(&tr.video_id)
                                .map(|(_, ts, _, _, _)| ts.elapsed() < Duration::from_secs(5000))
                                .unwrap_or(false);
                            if !already {
                                out.push(tr.clone());
                            }
                        }
                    }
                }

                // Also pre-resolve entry tracks (#0 and #1) of ALL other feeds!
                for (fi, slot) in st.feeds.iter().enumerate() {
                    if fi == st.feed_idx || slot.tracks.is_empty() {
                        continue;
                    }
                    let base = slot.saved_idx.min(slot.tracks.len() - 1);
                    for off in 0..2usize {
                        let idx = (base + off) % slot.tracks.len();
                        let tr = &slot.tracks[idx];
                        if tr.is_healthy() && seen.insert(tr.video_id.clone()) {
                            let already = st
                                .url_cache
                                .get(&tr.video_id)
                                .map(|(_, ts, _, _, _)| ts.elapsed() < Duration::from_secs(5000))
                                .unwrap_or(false);
                            if !already {
                                out.push(tr.clone());
                            }
                        }
                    }
                }
                out
            };

            // Resolve up to 2 tracks per tick to keep CPU & network silky smooth while gaming
            for tr in candidates.into_iter().take(2) {
                if self.stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                let _ = self.resolve_track_url(&tr, false);
                let _ = self.get_sponsorblock_cached(&tr.video_id);
            }
        }
    }

    fn stream_worker(self: Arc<Self>) {
        while !self.stop_flag.load(Ordering::Relaxed) {
            if !self.is_actively_tuned() {
                {
                    let mut st = self.inner.lock().unwrap();
                    st.playing = false;
                }
                self.kill_active_stream();
                let guard = self.inner.lock().unwrap();
                let _ = self.wake_cv.wait_timeout(guard, Duration::from_millis(250));
                continue;
            }

            let (track, my_seq, nav_dir, feed_name, track_pos, q_len) = {
                let st = self.inner.lock().unwrap();
                self.skip_flag.store(false, Ordering::SeqCst);
                if st.queue.is_empty() {
                    drop(st);
                    thread::sleep(Duration::from_millis(150));
                    continue;
                }
                let idx = st.track_idx.min(st.queue.len() - 1);
                let tr = st.queue[idx].clone();
                let fname = st
                    .custom_feed_label
                    .clone()
                    .unwrap_or_else(|| st.feeds[st.feed_idx].spec.name.clone());
                (tr, st.nav_seq, st.last_nav_dir, fname, idx, st.queue.len())
            };

            // 1. FAST PATH: promote already-decoded RAM prebuffer in <1 ms!
            let mut stream_opt = self.take_prebuf(&track.video_id);
            let used_prebuf = stream_opt.is_some();
            let mut tried_cookie_retry = false;
            let mut tried_pipe_retry = false;

            if stream_opt.is_none() {
                // Cold path: fetch SponsorBlock in parallel with yt-dlp URL resolve
                let r_sb = Arc::clone(&self);
                let vid_sb = track.video_id.clone();
                let sb_handle = thread::spawn(move || r_sb.get_sponsorblock_cached(&vid_sb));

                let url_opt = self.resolve_track_url(&track, false);
                let stale = self.inner.lock().unwrap().nav_seq != my_seq
                    || self.skip_flag.load(Ordering::Relaxed);
                if stale {
                    continue;
                }
                let Some(stream_url) = url_opt else {
                    self.mark_track_failed(&track.video_id);
                    {
                        let mut st = self.inner.lock().unwrap();
                        if st.nav_seq == my_seq {
                            let _ = step_index_locked(&mut st, nav_dir);
                            st.track_gen += 1;
                            st.nav_seq += 1;
                        }
                    }
                    thread::sleep(Duration::from_millis(120));
                    continue;
                };
                let (skips, sb_dur) = sb_handle.join().unwrap_or_else(|_| (Vec::new(), 0.0));
                let eff_dur = if sb_dur > 0.0 { sb_dur } else { track.duration };
                let (ff_args, sb_note) = build_ffmpeg_args(&stream_url, &skips, eff_dur);
                match PrebufferedStream::spawn(track.video_id.clone(), &ff_args, sb_note) {
                    Ok(pb) => stream_opt = Some(pb),
                    Err(e) => {
                        log(&format!("ffmpeg spawn error: {}", e));
                        thread::sleep(Duration::from_millis(400));
                        continue;
                    }
                }
            }

            let mut stream = stream_opt.unwrap();
            let sb_tag = if !stream.sb_note.is_empty() {
                format!(" [SponsorBlock: {}]", stream.sb_note)
            } else {
                String::new()
            };
            let pb_tag = if used_prebuf {
                format!(" [INSTANT prebuf={}ms]", stream.ready_chunks() * 50)
            } else {
                String::new()
            };
            self.art.enqueue(&track.video_id, track.thumb_url.clone(), true);
            log(&format!(
                "Playing [{} {}/{}]: {} - {}{}{}",
                feed_name,
                track_pos + 1,
                q_len,
                track.artist,
                track.title,
                sb_tag,
                pb_tag
            ));

            *self.active_stream.lock().unwrap() = Some(Arc::clone(&stream));
            self.inner.lock().unwrap().playing = true;

            let mut next_tick = Instant::now();
            let mut skipped_or_idle = false;
            let mut chunks_sent = 0usize;
            let mut untuned_since: Option<Instant> = None;

            while !self.stop_flag.load(Ordering::Relaxed) {
                if self.skip_flag.load(Ordering::Relaxed)
                    || self.inner.lock().unwrap().nav_seq != my_seq
                {
                    skipped_or_idle = true;
                    break;
                }

                if !self.is_actively_tuned() {
                    if untuned_since.is_none() {
                        untuned_since = Some(Instant::now());
                        self.inner.lock().unwrap().recent_ring.clear();
                        log(&format!(
                            "Untuned -> holding '{}' paused on exact beat (up to 90s)",
                            track.title
                        ));
                    }
                    if untuned_since.unwrap().elapsed() >= Duration::from_secs(90) {
                        skipped_or_idle = true;
                        break;
                    }
                    let g = self.inner.lock().unwrap();
                    let _ = self.wake_cv.wait_timeout(g, Duration::from_millis(120));
                    next_tick = Instant::now();
                    continue;
                } else if let Some(since) = untuned_since.take() {
                    log(&format!(
                        "Resumed '{}' on exact beat after {:.1}s",
                        track.title,
                        since.elapsed().as_secs_f32()
                    ));
                    next_tick = Instant::now();
                }

                if self.inner.lock().unwrap().paused {
                    let g = self.inner.lock().unwrap();
                    let _ = self.wake_cv.wait_timeout(g, Duration::from_millis(120));
                    next_tick = Instant::now();
                    continue;
                }

                match stream.pop_chunk(Duration::from_millis(100)) {
                    PopResult::Timeout => continue,
                    PopResult::Eof => {
                        if chunks_sent < 20
                            && !self.skip_flag.load(Ordering::Relaxed)
                            && self.inner.lock().unwrap().nav_seq == my_seq
                        {
                            if !tried_cookie_retry {
                                let err_hint = stream.err_text();
                                let err_disp = if err_hint.is_empty() { "0 bytes" } else { &err_hint };
                                tried_cookie_retry = true;
                                if !err_hint.contains("403") {
                                    log(&format!(
                                        "Track failed early ({} chunks, {}) -> retrying fresh client/cookies: {}",
                                        chunks_sent, err_disp, track.title
                                    ));
                                    stream.close();
                                    self.inner.lock().unwrap().url_cache.remove(&track.video_id);
                                    if let Some(retry_url) = self.resolve_track_url(&track, true) {
                                        if !self.skip_flag.load(Ordering::Relaxed)
                                            && self.inner.lock().unwrap().nav_seq == my_seq
                                        {
                                            let (skips, sb_dur) =
                                                self.get_sponsorblock_cached(&track.video_id);
                                            let eff_dur =
                                                if sb_dur > 0.0 { sb_dur } else { track.duration };
                                            let (ff_args, sb_note) =
                                                build_ffmpeg_args(&retry_url, &skips, eff_dur);
                                            if let Ok(pb) = PrebufferedStream::spawn(
                                                track.video_id.clone(),
                                                &ff_args,
                                                sb_note,
                                            ) {
                                                stream = pb;
                                                *self.active_stream.lock().unwrap() =
                                                    Some(Arc::clone(&stream));
                                                next_tick = Instant::now();
                                                continue;
                                            }
                                        }
                                    }
                                }
                            }
                            if !tried_pipe_retry
                                && !self.skip_flag.load(Ordering::Relaxed)
                                && self.inner.lock().unwrap().nav_seq == my_seq
                            {
                                log(&format!(
                                    "Track direct retry failed -> piping via yt-dlp fallback: {}",
                                    track.title
                                ));
                                stream.close();
                                tried_pipe_retry = true;
                                let cargs = crate::ytm::cookie_args(&self.cfg);
                                if let Ok(pb) = PrebufferedStream::spawn_ytdlp_pipe(
                                    track.video_id.clone(),
                                    &cargs,
                                    "yt-dlp pipe".into(),
                                ) {
                                    stream = pb;
                                    *self.active_stream.lock().unwrap() =
                                        Some(Arc::clone(&stream));
                                    next_tick = Instant::now();
                                    continue;
                                }
                            }
                        }
                        break;
                    }
                    PopResult::Chunk(mut chunk) => {
                        if self.skip_flag.load(Ordering::Relaxed) {
                            skipped_or_idle = true;
                            break;
                        }
                        // Silky 15ms micro fade-in on chunk 0 so every track start/skip/search is 100% click-free!
                        if chunks_sent == 0 {
                            let fade_frames = 720usize.min(chunk.len() / 4);
                            for fi in 0..fade_frames {
                                let g = (fi as f32) / (fade_frames as f32);
                                let off = fi * 4;
                                let l = (i16::from_le_bytes([chunk[off], chunk[off + 1]]) as f32 * g) as i16;
                                let r = (i16::from_le_bytes([chunk[off + 2], chunk[off + 3]]) as f32 * g) as i16;
                                chunk[off..off + 2].copy_from_slice(&l.to_le_bytes());
                                chunk[off + 2..off + 4].copy_from_slice(&r.to_le_bytes());
                            }
                        }
                        self.broadcast_pcm(&chunk);
                        chunks_sent += 1;

                        // Burst first 10 chunks (500ms) immediately from our 5s RAM prebuffer:
                        // primes GTA VI's ring in <15ms AND gives a 500ms shock-absorber cushion against game hitches!
                        if chunks_sent <= 10 {
                            next_tick = Instant::now();
                            continue;
                        }

                        // Pace strictly to real-time 48 kHz (50 ms per chunk)
                        next_tick += Duration::from_millis(50);
                        let now = Instant::now();
                        if next_tick > now + Duration::from_millis(1) {
                            thread::sleep(next_tick - now);
                        } else if now.saturating_duration_since(next_tick)
                            > Duration::from_millis(250)
                        {
                            next_tick = now;
                        }
                    }
                }
            }

            self.kill_active_stream();
            self.inner.lock().unwrap().playing = false;

            if !skipped_or_idle && self.is_actively_tuned() {
                let mut st = self.inner.lock().unwrap();
                if st.nav_seq == my_seq && !st.queue.is_empty() {
                    if chunks_sent < 20 {
                        st.url_cache.remove(&track.video_id);
                        for t in &mut st.queue {
                            if t.video_id == track.video_id {
                                t.failed_ts = Some(Instant::now());
                                t.stream_url = None;
                            }
                        }
                        log(&format!(
                            "Skipping broken track ({} - {}) in dir={:+}",
                            track.artist, track.title, nav_dir
                        ));
                        let _ = step_index_locked(&mut st, nav_dir);
                    } else {
                        push_history_locked(&mut st);
                        st.last_nav_dir = 1;
                        let _ = step_index_locked(&mut st, 1);
                        if st.custom_feed_label.is_none() {
                            let fi = st.feed_idx;
                            let tidx = st.track_idx;
                            if let Some(slot) = st.feeds.get_mut(fi) {
                                slot.saved_idx = tidx;
                            }
                        }
                    }
                    st.track_gen += 1;
                    st.nav_seq += 1;
                }
            }
        }
    }

    pub fn current_art(&self) -> Option<ArtEntry> {
        let (vid, thumb) = {
            let st = self.inner.lock().unwrap();
            let tr = st.queue.get(st.track_idx)?;
            (tr.video_id.clone(), tr.thumb_url.clone())
        };
        let res = self.art.get(&vid);
        if res.is_none() {
            self.art.enqueue(&vid, thumb, true);
        }
        res
    }

    /// Exact 6-line protocol for zero-allocation GTA VI ASI parsing:
    ///   title\nartist\nfeed\ngen\nplaying\nart_hash\n
    pub fn meta_text(&self) -> String {
        let mut st = self.inner.lock().unwrap();
        if let Some(until) = st.voice_status_until {
            if Instant::now() >= until {
                st.voice_status = None;
                st.voice_status_until = None;
            }
        }
        let feed = st
            .custom_feed_label
            .clone()
            .unwrap_or_else(|| st.feeds[st.feed_idx].spec.name.clone());
        let tr_opt = st.queue.get(st.track_idx).cloned();
        let (title, artist) = if let Some((ref vt, ref va)) = st.voice_status {
            (vt.clone(), va.clone())
        } else if st.loading_feed {
            (format!("Loading {}...", feed), "YT MUSIC".to_string())
        } else if let Some(ref tr) = tr_opt {
            (tr.title.clone(), format!("{} ({})", tr.artist, feed))
        } else {
            ("YT MUSIC".to_string(), feed.clone())
        };
        let track_gen = st.track_gen;
        let pl = if st.playing { 1 } else { 0 };
        let loading = st.loading_feed;
        drop(st);

        let mut art_hash = String::new();
        if !loading {
            if let Some(ref tr) = tr_opt {
                if let Some(entry) = self.art.get(&tr.video_id) {
                    art_hash = entry.0.clone();
                } else {
                    self.art.enqueue(&tr.video_id, tr.thumb_url.clone(), true);
                }
            }
        }

        let clean = |s: &str| s.replace(['\n', '\r'], " ");
        format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n",
            clean(&title),
            clean(&artist),
            clean(&feed),
            track_gen,
            pl,
            art_hash
        )
    }

    pub fn state_json(&self) -> Value {
        let clients = self.pcm_clients.lock().unwrap().len();
        let prebuf_ready: Vec<String> = self
            .prebuf
            .lock()
            .unwrap()
            .iter()
            .map(|(k, pb)| format!("{}:{}ms", k, pb.ready_chunks() * 50))
            .collect();
        let st = self.inner.lock().unwrap();
        let tr = st.queue.get(st.track_idx);
        let feeds_loaded = st.feeds.iter().filter(|f| f.loaded).count();
        let feed_counts: Vec<usize> = st.feeds.iter().map(|f| f.tracks.len()).collect();

        json!({
            "title": tr.map(|t| t.title.as_str()).unwrap_or(""),
            "artist": tr.map(|t| t.artist.as_str()).unwrap_or(""),
            "video_id": tr.map(|t| t.video_id.as_str()).unwrap_or(""),
            "feed": st.custom_feed_label.as_deref().unwrap_or(&st.feeds[st.feed_idx].spec.name),
            "feed_idx": st.feed_idx,
            "feeds": st.feeds.iter().map(|f| f.spec.name.as_str()).collect::<Vec<_>>(),
            "feed_counts": feed_counts,
            "feeds_loaded": feeds_loaded,
            "feeds_total": st.feeds.len(),
            "track_idx": st.track_idx,
            "queue_len": st.queue.len(),
            "track_gen": st.track_gen,
            "tuned": st.tuned,
            "playing": st.playing,
            "clients": clients,
            "art_cached": self.art.cached_count(),
            "urls_resolved": st.url_cache.len(),
            "sb_cached": collect_cache_stats(&st.sb_cache),
            "prebuf_ready": prebuf_ready,
            "engine": "rust"
        })
    }
}

fn push_history_locked(st: &mut RadioInner) {
    let Some(cur) = st.queue.get(st.track_idx) else {
        return;
    };
    if let Some(last) = st.play_history.last() {
        if let Some(lt) = last.queue.get(last.track_idx) {
            if lt.video_id == cur.video_id {
                return;
            }
        }
    }
    if st.play_history.len() >= 64 {
        st.play_history.remove(0);
    }
    st.play_history.push(HistoryEntry {
        feed_idx: st.feed_idx,
        custom_feed_label: st.custom_feed_label.clone(),
        queue: st.queue.clone(),
        track_idx: st.track_idx,
    });
}

fn step_index_locked(
    st: &mut RadioInner,
    direction: i32,
) -> Option<(usize, usize, String, Option<String>, String, String)> {
    let n = st.queue.len();
    if n == 0 {
        return None;
    }
    let step: isize = if direction < 0 { -1 } else { 1 };
    for _ in 0..n {
        st.track_idx = ((st.track_idx as isize) + step).rem_euclid(n as isize) as usize;
        if st.queue[st.track_idx].is_healthy() {
            let t = &st.queue[st.track_idx];
            return Some((
                st.track_idx,
                n,
                t.video_id.clone(),
                t.thumb_url.clone(),
                t.artist.clone(),
                t.title.clone(),
            ));
        }
    }
    for t in &mut st.queue {
        t.failed_ts = None;
    }
    st.track_idx = ((st.track_idx as isize) + step).rem_euclid(n as isize) as usize;
    let t = &st.queue[st.track_idx];
    Some((
        st.track_idx,
        n,
        t.video_id.clone(),
        t.thumb_url.clone(),
        t.artist.clone(),
        t.title.clone(),
    ))
}
