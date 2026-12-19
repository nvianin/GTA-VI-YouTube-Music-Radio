use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView};
use regex::Regex;
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use crate::config::log;
use crate::cookies::hex_lower;

pub const ART_SIZE: u32 = 256;
pub const ART_INSET: u32 = 8;
pub const ART_INNER: u32 = ART_SIZE - ART_INSET * 2; // 240x240 centered inside 256x256
pub const ART_RADIUS: f32 = 26.0;
pub const ART_BYTES: usize = (ART_SIZE * ART_SIZE * 4) as usize; // 262,144 bytes

const MAX_RAM_COVERS: usize = 512;
const ART_WORKERS: usize = 6;

pub type ArtEntry = Arc<(String, Vec<u8>)>;

#[derive(Clone)]
struct ArtJob {
    video_id: String,
    thumb_url: Option<String>,
}

struct ArtQueue {
    high: VecDeque<ArtJob>,
    normal: VecDeque<ArtJob>,
    pending: HashSet<String>,
    shutdown: bool,
}

pub struct ArtManager {
    enabled: bool,
    disk_dir: PathBuf,
    cache: Mutex<HashMap<String, ArtEntry>>,
    order: Mutex<VecDeque<String>>,
    queue: Mutex<ArtQueue>,
    cv: Condvar,
}

impl ArtManager {
    pub fn new(enabled: bool, cache_root: PathBuf) -> Arc<Self> {
        let disk_dir = cache_root.join("art");
        if enabled {
            let _ = fs::create_dir_all(&disk_dir);
        }
        // Pre-warm rounded-square alpha mask once
        let _ = rounded_square_mask();

        let mgr = Arc::new(Self {
            enabled,
            disk_dir,
            cache: Mutex::new(HashMap::new()),
            order: Mutex::new(VecDeque::new()),
            queue: Mutex::new(ArtQueue {
                high: VecDeque::new(),
                normal: VecDeque::new(),
                pending: HashSet::new(),
                shutdown: false,
            }),
            cv: Condvar::new(),
        });

        if enabled {
            for i in 0..ART_WORKERS {
                let m = Arc::clone(&mgr);
                let _ = thread::Builder::new()
                    .name(format!("art-worker-{}", i))
                    .spawn(move || m.worker_loop());
            }
        }
        mgr
    }

    pub fn shutdown(&self) {
        let mut q = self.queue.lock().unwrap();
        q.shutdown = true;
        q.high.clear();
        q.normal.clear();
        self.cv.notify_all();
    }

    pub fn cached_count(&self) -> usize {
        self.cache.lock().unwrap().len()
    }

    pub fn get(&self, video_id: &str) -> Option<ArtEntry> {
        if !self.enabled || video_id.is_empty() {
            return None;
        }
        if let Some(entry) = self.cache.lock().unwrap().get(video_id).cloned() {
            return Some(entry);
        }
        // Fast synchronous disk-cache hit (<0.5ms) so restarted daemon renders cover immediately!
        if let Some(entry) = self.load_from_disk(video_id) {
            self.insert_ram(video_id.to_string(), Arc::clone(&entry));
            return Some(entry);
        }
        None
    }

    pub fn enqueue(&self, video_id: &str, thumb_url: Option<String>, high_priority: bool) {
        if !self.enabled || video_id.is_empty() {
            return;
        }
        if self.cache.lock().unwrap().contains_key(video_id) {
            return;
        }
        let mut q = self.queue.lock().unwrap();
        if q.shutdown || q.pending.contains(video_id) {
            return;
        }
        q.pending.insert(video_id.to_string());
        let job = ArtJob {
            video_id: video_id.to_string(),
            thumb_url,
        };
        if high_priority {
            q.high.push_back(job);
        } else {
            q.normal.push_back(job);
        }
        self.cv.notify_one();
    }

    fn worker_loop(self: Arc<Self>) {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(4))
            .timeout_read(Duration::from_secs(6))
            .user_agent("Mozilla/5.0")
            .build();

        loop {
            let job = {
                let mut q = self.queue.lock().unwrap();
                loop {
                    if q.shutdown {
                        return;
                    }
                    if let Some(j) = q.high.pop_front().or_else(|| q.normal.pop_front()) {
                        break j;
                    }
                    q = self.cv.wait(q).unwrap();
                }
            };

            let loaded = self
                .load_from_disk(&job.video_id)
                .or_else(|| {
                    let res = fetch_album_art_rgba(&agent, &job.video_id, job.thumb_url.as_deref())?;
                    let entry = Arc::new(res);
                    self.save_to_disk(&job.video_id, &entry.1);
                    Some(entry)
                });

            if let Some(entry) = loaded {
                self.insert_ram(job.video_id.clone(), entry);
            }

            let mut q = self.queue.lock().unwrap();
            q.pending.remove(&job.video_id);
        }
    }

    fn insert_ram(&self, video_id: String, entry: ArtEntry) {
        let mut cache = self.cache.lock().unwrap();
        let mut order = self.order.lock().unwrap();
        if !cache.contains_key(&video_id) {
            order.push_back(video_id.clone());
        }
        cache.insert(video_id, entry);
        while cache.len() > MAX_RAM_COVERS {
            if let Some(oldest) = order.pop_front() {
                cache.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn disk_path(&self, video_id: &str) -> Option<PathBuf> {
        // Strict video ID sanitation so no path traversal is ever possible
        if video_id.len() != 11
            || !video_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return None;
        }
        Some(self.disk_dir.join(format!("{}.rgba", video_id)))
    }

    fn load_from_disk(&self, video_id: &str) -> Option<ArtEntry> {
        let p = self.disk_path(video_id)?;
        let data = fs::read(&p).ok()?;
        if data.len() != ART_BYTES {
            let _ = fs::remove_file(&p);
            return None;
        }
        let hash = art_hash_hex16(&data);
        Some(Arc::new((hash, data)))
    }

    fn save_to_disk(&self, video_id: &str, rgba: &[u8]) {
        if rgba.len() != ART_BYTES {
            return;
        }
        if let Some(p) = self.disk_path(video_id) {
            let tmp = p.with_extension("rgba.tmp");
            if fs::write(&tmp, rgba).is_ok() {
                let _ = fs::rename(&tmp, &p);
            } else {
                let _ = fs::remove_file(&tmp);
            }
        }
    }
}

fn art_hash_hex16(rgba: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(rgba);
    hex_lower(&hasher.finalize())[..16].to_string()
}

/// 4x4 supersampled rounded-square anti-aliased alpha mask (240x240)
fn rounded_square_mask() -> &'static [u8] {
    static MASK: OnceLock<Vec<u8>> = OnceLock::new();
    MASK.get_or_init(|| {
        let n = ART_INNER as usize;
        let half = (ART_INNER as f32) * 0.5;
        let r = ART_RADIUS;
        let inner_half = half - r;
        let mut out = vec![0u8; n * n];
        const SUB: usize = 4;
        for y in 0..n {
            for x in 0..n {
                let mut inside = 0u32;
                for sy in 0..SUB {
                    let py = (y as f32) + ((sy as f32) + 0.5) / (SUB as f32);
                    let dy = (py - half).abs() - inner_half;
                    let qy = dy.max(0.0);
                    for sx in 0..SUB {
                        let px = (x as f32) + ((sx as f32) + 0.5) / (SUB as f32);
                        let dx = (px - half).abs() - inner_half;
                        let qx = dx.max(0.0);
                        if qx * qx + qy * qy <= r * r {
                            inside += 1;
                        }
                    }
                }
                out[y * n + x] = ((inside * 255 + 8) / 16) as u8;
            }
        }
        out
    })
}

fn trim_letterbox(img: DynamicImage) -> DynamicImage {
    let (w, h) = img.dimensions();
    if w < 64 || h < 64 || w <= h {
        return img;
    }
    let gray = img.to_luma8();
    let max_trim = h / 5;
    let samples = ((w + 3) / 4).max(1) as f32;

    let mut top = 0u32;
    while top < max_trim {
        let mut row_sum = 0u32;
        let mut x = 0u32;
        while x < w {
            row_sum += gray.get_pixel(x, top)[0] as u32;
            x += 4;
        }
        if (row_sum as f32) / samples > 12.0 {
            break;
        }
        top += 1;
    }

    let mut bot = 0u32;
    while bot < max_trim {
        let y = h - 1 - bot;
        let mut row_sum = 0u32;
        let mut x = 0u32;
        while x < w {
            row_sum += gray.get_pixel(x, y)[0] as u32;
            x += 4;
        }
        if (row_sum as f32) / samples > 12.0 {
            break;
        }
        bot += 1;
    }

    let trim = top.min(bot);
    if trim >= 8 && h.saturating_sub(2 * trim) >= 64 {
        img.crop_imm(0, trim, w, h - 2 * trim)
    } else {
        img
    }
}

fn fetch_album_art_rgba(
    agent: &ureq::Agent,
    video_id: &str,
    thumb_url: Option<&str>,
) -> Option<(String, Vec<u8>)> {
    static RE_GIMG: OnceLock<Regex> = OnceLock::new();
    let re_gimg = RE_GIMG.get_or_init(|| Regex::new(r"=w\d+-h\d+[^&?]*").unwrap());

    let mut urls: Vec<String> = Vec::with_capacity(5);
    if let Some(tu) = thumb_url {
        if tu.starts_with("http") {
            if tu.contains("googleusercontent.com") {
                let hi = re_gimg.replace(tu, "=w512-h512-l90-rj").into_owned();
                urls.push(hi.clone());
                if hi != tu {
                    urls.push(tu.to_string());
                }
            } else {
                urls.push(tu.to_string());
            }
        }
    }
    urls.push(format!("https://i.ytimg.com/vi/{}/sddefault.jpg", video_id));
    urls.push(format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", video_id));
    urls.push(format!("https://i.ytimg.com/vi/{}/mqdefault.jpg", video_id));

    let mut raw_bytes: Option<Vec<u8>> = None;
    for u in &urls {
        let resp = match agent.get(u).call() {
            Ok(r) if r.status() == 200 => r,
            _ => continue,
        };
        let mut buf = Vec::with_capacity(65536);
        let mut reader = resp.into_reader().take(4 * 1024 * 1024);
        if reader.read_to_end(&mut buf).is_ok() && buf.len() >= 2048 {
            raw_bytes = Some(buf);
            break;
        }
    }

    let raw = raw_bytes?;
    let im = match image::load_from_memory(&raw) {
        Ok(i) => i,
        Err(e) => {
            log(&format!("Art decode failed for {}: {}", video_id, e));
            return None;
        }
    };
    let (w0, h0) = im.dimensions();
    // YouTube returns a 120x90 grey placeholder when sddefault/maxres is missing
    if w0 <= 120 && h0 <= 90 {
        return None;
    }

    let trimmed = trim_letterbox(im);
    let (w, h) = trimmed.dimensions();
    let side = w.min(h);
    let left = (w - side) / 2;
    let top = (h - side) / 2;
    let cropped = trimmed.crop_imm(left, top, side, side).to_rgb8();
    let resized = image::imageops::resize(&cropped, ART_INNER, ART_INNER, FilterType::Lanczos3);

    let mask = rounded_square_mask();
    let mut canvas = vec![0u8; ART_BYTES];
    let inner = ART_INNER as usize;
    let inset = ART_INSET as usize;
    let size = ART_SIZE as usize;

    for y in 0..inner {
        let dst_row = (y + inset) * size;
        let mask_row = y * inner;
        for x in 0..inner {
            let a = mask[mask_row + x];
            if a == 0 {
                continue;
            }
            let p = resized.get_pixel(x as u32, y as u32);
            let dst = (dst_row + x + inset) * 4;
            canvas[dst] = p[0];
            canvas[dst + 1] = p[1];
            canvas[dst + 2] = p[2];
            canvas[dst + 3] = a;
        }
    }

    let h_hex = art_hash_hex16(&canvas);
    Some((h_hex, canvas))
}
