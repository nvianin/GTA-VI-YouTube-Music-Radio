use regex::Regex;
use serde_json::Value;
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::log;

pub struct VoiceSession {
    child: Child,
    buf: Arc<Mutex<Vec<u8>>>,
    reader: Option<JoinHandle<()>>,
    pub started_at: Instant,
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

    pub fn stop_and_collect(mut self) -> Vec<u8> {
        // Keep 200ms release tail so the last syllable is never clipped (same as stt-ptt)
        thread::sleep(Duration::from_millis(200));
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
        let guard = self.buf.lock().unwrap();
        guard.clone()
    }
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

/// 50 ms windowed 95th-percentile RMS normalization matching stt-ptt (immune to click spikes!)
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
