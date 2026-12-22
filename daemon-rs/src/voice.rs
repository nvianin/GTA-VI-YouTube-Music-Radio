use regex::Regex;
use serde_json::Value;
use std::io::Write;
use std::sync::OnceLock;
use std::time::Duration;

use crate::config::log;

/// Default public Chromium Web Speech v2 key (same zero-setup backend as Python's SpeechRecognition).
const GOOGLE_SPEECH_V2_KEY: &str = "AIzaSyBOti4mM-6x9WDnZIjIeyEU21OpBXqWBgw";

#[cfg(not(windows))]
mod capture {
    use std::io::Read;
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    pub struct VoiceSession {
        child: Child,
        buf: Arc<Mutex<Vec<u8>>>,
        reader: Option<JoinHandle<()>>,
        pub started_at: Instant,
    }

    fn find_in_path(bin: &str) -> bool {
        if let Ok(path_var) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_var) {
                if dir.join(bin).is_file() {
                    return true;
                }
            }
        }
        false
    }

    fn find_recorder_command() -> Option<Command> {
        if find_in_path("pw-record") {
            let mut c = Command::new("pw-record");
            c.args([
                "--rate",
                "16000",
                "--channels",
                "1",
                "--format",
                "s16",
                "--raw",
                "--latency",
                "50ms",
                "-",
            ]);
            return Some(c);
        }
        if find_in_path("parecord") {
            let mut c = Command::new("parecord");
            c.args([
                "--format=s16le",
                "--rate=16000",
                "--channels=1",
                "--raw",
            ]);
            return Some(c);
        }
        if find_in_path("arecord") {
            let mut c = Command::new("arecord");
            c.args(["-q", "-t", "raw", "-f", "S16_LE", "-r", "16000", "-c", "1", "-"]);
            return Some(c);
        }
        None
    }

    impl VoiceSession {
        pub fn start() -> Result<Self, String> {
            let mut cmd = find_recorder_command()
                .ok_or_else(|| "No mic recorder (install pw-record / parecord / arecord)".to_string())?;
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("Voice record spawn error: {}", e))?;
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| "No stdout pipe from recorder".to_string())?;
            let buf = Arc::new(Mutex::new(Vec::<u8>::with_capacity(64 * 1024)));
            let buf_clone = Arc::clone(&buf);
            let reader = thread::spawn(move || {
                let mut chunk = [0u8; 1600];
                loop {
                    match stdout.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut b = buf_clone.lock().unwrap();
                            if b.len() < 16000 * 2 * 15 {
                                b.extend_from_slice(&chunk[..n]);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            });

            Ok(Self {
                child,
                buf,
                reader: Some(reader),
                started_at: Instant::now(),
            })
        }

        pub fn stop_and_collect(mut self, grace_ms: u64) -> Vec<u8> {
            // Keep a post-release grace tail so the last word/syllable is never clipped
            if grace_ms > 0 {
                thread::sleep(Duration::from_millis(grace_ms));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
            if let Some(r) = self.reader.take() {
                let _ = r.join();
            }
            let guard = self.buf.lock().unwrap();
            guard.clone()
        }
    }
}

#[cfg(windows)]
mod capture {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    const WAVE_MAPPER: u32 = 0xFFFF_FFFF;
    const WAVE_FORMAT_PCM: u16 = 1;
    const CALLBACK_NULL: u32 = 0;
    const WHDR_DONE: u32 = 0x0000_0001;
    const MAX_CAPTURE_BYTES: usize = 16000 * 2 * 15;

    #[repr(C)]
    struct WaveFormatEx {
        w_format_tag: u16,
        n_channels: u16,
        n_samples_per_sec: u32,
        n_avg_bytes_per_sec: u32,
        n_block_align: u16,
        w_bits_per_sample: u16,
        cb_size: u16,
    }

    #[repr(C)]
    struct WaveHdr {
        lp_data: *mut u8,
        dw_buffer_length: u32,
        dw_bytes_recorded: u32,
        dw_user: usize,
        dw_flags: u32,
        dw_loops: u32,
        lp_next: *mut WaveHdr,
        reserved: usize,
    }

    #[link(name = "winmm")]
    unsafe extern "system" {
        fn waveInOpen(
            phwi: *mut *mut c_void,
            u_device_id: u32,
            pwfx: *const WaveFormatEx,
            dw_callback: usize,
            dw_instance: usize,
            fdw_open: u32,
        ) -> u32;
        fn waveInPrepareHeader(hwi: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveInUnprepareHeader(hwi: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveInAddBuffer(hwi: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveInStart(hwi: *mut c_void) -> u32;
        fn waveInReset(hwi: *mut c_void) -> u32;
        fn waveInClose(hwi: *mut c_void) -> u32;
    }

    pub struct VoiceSession {
        stop_flag: Arc<AtomicBool>,
        buf: Arc<Mutex<Vec<u8>>>,
        worker: Option<JoinHandle<()>>,
        pub started_at: Instant,
    }

    impl VoiceSession {
        pub fn start() -> Result<Self, String> {
            let stop_flag = Arc::new(AtomicBool::new(false));
            let buf = Arc::new(Mutex::new(Vec::<u8>::with_capacity(64 * 1024)));
            let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();

            let stop_c = Arc::clone(&stop_flag);
            let buf_c = Arc::clone(&buf);
            let worker = thread::spawn(move || {
                let fmt = WaveFormatEx {
                    w_format_tag: WAVE_FORMAT_PCM,
                    n_channels: 1,
                    n_samples_per_sec: 16_000,
                    n_avg_bytes_per_sec: 32_000,
                    n_block_align: 2,
                    w_bits_per_sample: 16,
                    cb_size: 0,
                };
                let mut hwi: *mut c_void = std::ptr::null_mut();
                let rc = unsafe {
                    waveInOpen(&mut hwi, WAVE_MAPPER, &fmt, 0, 0, CALLBACK_NULL)
                };
                if rc != 0 || hwi.is_null() {
                    let _ = tx.send(Err(format!("Windows mic waveInOpen failed (err={rc})")));
                    return;
                }

                // 4 x 50ms ring buffers (1600 bytes each)
                const N_BUFS: usize = 4;
                const BUF_LEN: usize = 1600;
                let mut storage: Vec<Vec<u8>> = (0..N_BUFS).map(|_| vec![0u8; BUF_LEN]).collect();
                let mut hdrs: Vec<WaveHdr> = storage
                    .iter_mut()
                    .map(|b| WaveHdr {
                        lp_data: b.as_mut_ptr(),
                        dw_buffer_length: BUF_LEN as u32,
                        dw_bytes_recorded: 0,
                        dw_user: 0,
                        dw_flags: 0,
                        dw_loops: 0,
                        lp_next: std::ptr::null_mut(),
                        reserved: 0,
                    })
                    .collect();

                let hdr_sz = std::mem::size_of::<WaveHdr>() as u32;
                for h in &mut hdrs {
                    unsafe {
                        waveInPrepareHeader(hwi, h, hdr_sz);
                        waveInAddBuffer(hwi, h, hdr_sz);
                    }
                }
                let rc_start = unsafe { waveInStart(hwi) };
                if rc_start != 0 {
                    unsafe {
                        waveInReset(hwi);
                        for h in &mut hdrs {
                            waveInUnprepareHeader(hwi, h, hdr_sz);
                        }
                        waveInClose(hwi);
                    }
                    let _ = tx.send(Err(format!("Windows mic waveInStart failed (err={rc_start})")));
                    return;
                }
                let _ = tx.send(Ok(()));

                let mut next_idx = 0usize;
                while !stop_c.load(Ordering::Acquire) {
                    let mut got_any = false;
                    let start = next_idx;
                    for k in 0..N_BUFS {
                        let idx = (start + k) % N_BUFS;
                        let h = &mut hdrs[idx];
                        let flags = unsafe { std::ptr::read_volatile(&h.dw_flags) };
                        if (flags & WHDR_DONE) == 0 {
                            break;
                        }
                        std::sync::atomic::fence(Ordering::Acquire);
                        got_any = true;
                        let n = (unsafe { std::ptr::read_volatile(&h.dw_bytes_recorded) } as usize)
                            .min(BUF_LEN);
                        if n > 0 {
                            let mut out = buf_c.lock().unwrap();
                            if out.len() < MAX_CAPTURE_BYTES {
                                out.extend_from_slice(&storage[idx][..n]);
                            }
                        }
                        unsafe {
                            std::ptr::write_volatile(&mut h.dw_bytes_recorded, 0);
                            std::ptr::write_volatile(&mut h.dw_flags, flags & !WHDR_DONE);
                            waveInAddBuffer(hwi, h, hdr_sz);
                        }
                        next_idx = (idx + 1) % N_BUFS;
                    }
                    if !got_any {
                        thread::sleep(Duration::from_millis(10));
                    }
                }

                unsafe {
                    waveInReset(hwi);
                }
                std::sync::atomic::fence(Ordering::Acquire);
                for k in 0..N_BUFS {
                    let idx = (next_idx + k) % N_BUFS;
                    let h = &mut hdrs[idx];
                    let n = (unsafe { std::ptr::read_volatile(&h.dw_bytes_recorded) } as usize)
                        .min(BUF_LEN);
                    if n > 0 {
                        let mut out = buf_c.lock().unwrap();
                        if out.len() < MAX_CAPTURE_BYTES {
                            out.extend_from_slice(&storage[idx][..n]);
                        }
                    }
                    unsafe {
                        waveInUnprepareHeader(hwi, h, hdr_sz);
                    }
                }
                unsafe {
                    waveInClose(hwi);
                }
            });

            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(())) => Ok(Self {
                    stop_flag,
                    buf,
                    worker: Some(worker),
                    started_at: Instant::now(),
                }),
                Ok(Err(e)) => {
                    let _ = worker.join();
                    Err(e)
                }
                Err(_) => {
                    stop_flag.store(true, Ordering::Release);
                    let _ = worker.join();
                    Err("Windows mic open timed out".to_string())
                }
            }
        }

        pub fn stop_and_collect(mut self, grace_ms: u64) -> Vec<u8> {
            // Keep a post-release grace tail so the last word/syllable is never clipped
            if grace_ms > 0 {
                thread::sleep(Duration::from_millis(grace_ms));
            }
            self.stop_flag.store(true, Ordering::Release);
            if let Some(w) = self.worker.take() {
                let _ = w.join();
            }
            let guard = self.buf.lock().unwrap();
            guard.clone()
        }
    }
}

pub use capture::VoiceSession;

/// 50 ms windowed 95th-percentile RMS normalization (immune to click spikes!)
/// Returns `(Option<wav_bytes>, loudest_rms, gain)` — PCM payload starts at byte 44 of `wav_bytes`.
pub fn normalize_pcm_to_wav(raw_pcm: &[u8], sr: u32) -> (Option<Vec<u8>>, f64, f64) {
    let n_even = (raw_pcm.len() / 2) * 2;
    let min_bytes = ((sr as usize) / 4) * 2;
    if n_even < min_bytes {
        return (None, 0.0, 1.0);
    }
    let mut samples: Vec<i16> = Vec::with_capacity(n_even / 2);
    for pair in raw_pcm[..n_even].chunks_exact(2) {
        samples.push(i16::from_le_bytes([pair[0], pair[1]]));
    }

    let win = ((sr as usize) * 50 / 1000).max(1);
    let n_win = samples.len() / win;
    if n_win == 0 {
        return (None, 0.0, 1.0);
    }

    let mut rms_vals: Vec<f64> = Vec::with_capacity(n_win);
    for w in 0..n_win {
        let seg = &samples[w * win..(w + 1) * win];
        let mut acc = 0.0_f64;
        for &v in seg {
            let fv = v as f64;
            acc += fv * fv;
        }
        rms_vals.push((acc / (win as f64)).sqrt());
    }
    rms_vals.sort_by(|a, b| a.total_cmp(b));
    let loudest = *rms_vals.last().unwrap_or(&0.0);
    if loudest < 190.0 {
        return (None, loudest, 1.0);
    }

    let p95_idx = ((rms_vals.len() as f64) * 0.95) as usize;
    let p95 = rms_vals[p95_idx.min(rms_vals.len() - 1)];
    let max_gain = if loudest >= 260.0 { 10.0 } else { 5.0 };
    let gain = if p95 > 120.0 {
        (2500.0 / p95).min(max_gain)
    } else {
        1.0
    };

    if gain > 1.05 {
        for s in &mut samples {
            let v = ((*s as f64) * gain).round();
            *s = v.clamp(-32768.0, 32767.0) as i16;
        }
    }

    let data_bytes = (samples.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    let _ = wav.write_all(b"RIFF");
    let _ = wav.write_all(&(36 + data_bytes).to_le_bytes());
    let _ = wav.write_all(b"WAVE");
    let _ = wav.write_all(b"fmt ");
    let _ = wav.write_all(&16u32.to_le_bytes());
    let _ = wav.write_all(&1u16.to_le_bytes()); // PCM
    let _ = wav.write_all(&1u16.to_le_bytes()); // mono
    let _ = wav.write_all(&sr.to_le_bytes());
    let _ = wav.write_all(&(sr * 2).to_le_bytes()); // byte rate
    let _ = wav.write_all(&2u16.to_le_bytes()); // block align
    let _ = wav.write_all(&16u16.to_le_bytes()); // bits per sample
    let _ = wav.write_all(b"data");
    let _ = wav.write_all(&data_bytes.to_le_bytes());
    for s in samples {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    (Some(wav), loudest, gain)
}

/// Out-of-the-box zero-key STT using Google Web Speech v2 with raw 16 kHz S16LE PCM (`audio/l16; rate=16000`).
pub fn transcribe_google_web(stt_lang: &str, wav_bytes: &[u8]) -> String {
    if wav_bytes.len() <= 44 {
        return String::new();
    }
    let pcm = &wav_bytes[44..];
    let lang = if stt_lang.trim().is_empty() {
        "en-US"
    } else {
        stt_lang.trim()
    };
    let url = format!(
        "https://www.google.com/speech-api/v2/recognize?client=chromium&lang={}&key={}",
        lang, GOOGLE_SPEECH_V2_KEY
    );
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(4))
        .timeout_read(Duration::from_secs(10))
        .build();
    match agent
        .post(&url)
        .set("Content-Type", "audio/l16; rate=16000")
        .send_bytes(pcm)
    {
        Ok(resp) => match resp.into_string() {
            Ok(body) => {
                // Collect every recognized segment (keyed by result_index) so a brief pause
                // between song title and artist never drops the second half.
                let mut segments: std::collections::BTreeMap<usize, String> =
                    std::collections::BTreeMap::new();
                for line in body.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                        let base_idx = v
                            .get("result_index")
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0) as usize;
                        if let Some(arr) = v.get("result").and_then(|r| r.as_array()) {
                            if !arr.is_empty() {
                                segments.split_off(&(base_idx + arr.len()));
                            }
                            for (offset, item) in arr.iter().enumerate() {
                                if let Some(t) = item
                                    .get("alternative")
                                    .and_then(|a| a.as_array())
                                    .and_then(|a| a.first())
                                    .and_then(|a| a.get("transcript"))
                                    .and_then(|t| t.as_str())
                                {
                                    let s = t.trim();
                                    if !s.is_empty() {
                                        segments.insert(base_idx + offset, s.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
                segments.into_values().collect::<Vec<_>>().join(" ")
            }
            Err(e) => {
                log(&format!("Google Web Speech read error: {}", e));
                String::new()
            }
        },
        Err(e) => {
            log(&format!("Google Web Speech HTTP error: {}", e));
            String::new()
        }
    }
}

pub fn transcribe_wav(stt_url: &str, stt_lang: &str, wav_bytes: &[u8]) -> String {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(4))
        .timeout_read(Duration::from_secs(12))
        .build();

    let is_multipart = stt_url.ends_with("/transcriptions") || stt_url.ends_with("/inference");

    let resp = if is_multipart {
        let boundary = "----GTAVIYTMusicBoundary9f2a";
        let mut body = Vec::with_capacity(wav_bytes.len() + 512);
        let _ = write!(
            body,
            "--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"voice.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
            b = boundary
        );
        body.extend_from_slice(wav_bytes);
        body.extend_from_slice(b"\r\n");
        if stt_url.ends_with("/transcriptions") {
            let _ = write!(
                body,
                "--{b}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nwhisper-1\r\n",
                b = boundary
            );
        }
        if !stt_lang.is_empty() {
            let _ = write!(
                body,
                "--{b}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n{l}\r\n",
                b = boundary,
                l = stt_lang
            );
        }
        let _ = write!(body, "--{b}--\r\n", b = boundary);
        agent
            .post(stt_url)
            .set(
                "Content-Type",
                &format!("multipart/form-data; boundary={}", boundary),
            )
            .send_bytes(&body)
    } else {
        agent
            .post(stt_url)
            .set("Content-Type", "audio/wav")
            .send_bytes(wav_bytes)
    };

    match resp {
        Ok(r) => match r.into_json::<Value>() {
            Ok(v) => v
                .get("text")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .trim()
                .to_string(),
            Err(e) => {
                log(&format!("STT JSON decode error ({}): {}", stt_url, e));
                String::new()
            }
        },
        Err(e) => {
            log(&format!("STT HTTP error ({}): {}", stt_url, e));
            String::new()
        }
    }
}

pub fn clean_voice_query(raw: &str) -> String {
    static RE_PHON: OnceLock<Regex> = OnceLock::new();
    static RE_LEAD: OnceLock<Regex> = OnceLock::new();
    let re_phon = RE_PHON.get_or_init(|| Regex::new(r"\(~[^)]*\)").unwrap());
    let re_lead = RE_LEAD.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:hey\s+|ok\s+|okay\s+)?(?:play|put\s+on|search|find|mets|met|joue|lance|cherche|ecoute|écoute)\s+",
        )
        .unwrap()
    });
    let s1 = re_phon.replace_all(raw, "");
    let s2 = re_lead.replace(s1.trim(), "");
    s2.trim_matches(|c: char| matches!(c, ' ' | '.' | ',' | '?' | '!' | '"' | '\''))
        .to_string()
}
