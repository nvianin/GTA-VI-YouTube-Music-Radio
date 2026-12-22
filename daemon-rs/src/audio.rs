use std::collections::VecDeque;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{CHANNELS, CHUNK_BYTES, SAMPLE_RATE};

/// 5.0 seconds of pre-decoded 48 kHz stereo S16LE PCM (~960 KB per stream)
pub const MAX_PREBUF_CHUNKS: usize = 100;

pub fn build_ffmpeg_args(
    stream_url: &str,
    skips: &[(f64, f64)],
    video_dur: f64,
) -> (Vec<String>, String) {
    let mut seek_start = 0.0_f64;
    let mut clip_end: Option<f64> = None;
    let mut rem: Vec<(f64, f64)> = skips.to_vec();
    let mut notes: Vec<String> = Vec::new();

    // 1. Fast HTTP range seek past leading intro/skit (0 ms overhead!)
    if !rem.is_empty() && rem[0].0 <= 2.5 && rem[0].1 > 1.0 {
        let cand = rem[0].1;
        if video_dur <= 0.0 || (video_dur - cand) >= 15.0 {
            seek_start = cand;
            notes.push(format!("intro 0-{:.1}s", cand));
            rem.remove(0);
        }
    }

    // Shift remaining skip segments into post-seek coordinates
    let mut shifted: Vec<(f64, f64)> = Vec::new();
    for (s, e) in rem {
        let ns = (s - seek_start).max(0.0);
        let ne = e - seek_start;
        if ne > ns + 0.4 {
            shifted.push((ns, ne));
        }
    }

    let eff_dur = if video_dur > seek_start {
        video_dur - seek_start
    } else {
        0.0
    };

    // 2. Trim trailing outro/skit cleanly with gentle fade-out
    if let Some(&(last_s, last_e)) = shifted.last() {
        if eff_dur > 20.0 && last_e >= (eff_dur - 5.0) && last_s >= 12.0 {
            clip_end = Some(last_s);
            notes.push(format!("outro @{:.1}s", seek_start + last_s));
            shifted.pop();
        }
    }

    // Keep only mid-song cuts strictly inside (0, clip_end)
    let mut mid_cuts: Vec<(f64, f64)> = Vec::new();
    for (s, e) in shifted {
        if let Some(ce) = clip_end {
            if s >= ce - 0.5 {
                continue;
            }
            if e >= ce - 0.5 {
                clip_end = Some(s);
                notes.push(format!("outro @{:.1}s", seek_start + s));
                continue;
            }
        }
        mid_cuts.push((s, e));
    }

    // Fast-start broadcast dynamics + soft peak limiter (`f=50:g=5` = 250ms lookahead instead of
    // `f=100:g=13` 1.3s cold-start buffer — saves >1.0s on every single track load!).
    let norm_chain = "dynaudnorm=f=50:g=5:p=0.90:m=4.5:s=10.0,alimiter=limit=0.93:attack=5:release=50";
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-probesize".into(),
        "32768".into(),
        "-analyzeduration".into(),
        "200000".into(),
        "-reconnect".into(),
        "1".into(),
        "-reconnect_streamed".into(),
        "1".into(),
        "-reconnect_delay_max".into(),
        "5".into(),
    ];

    if seek_start > 0.0 {
        args.push("-ss".into());
        args.push(format!("{:.3}", seek_start));
    }
    args.push("-i".into());
    args.push(stream_url.to_string());
    args.push("-vn".into());

    if !mid_cuts.is_empty() {
        notes.push(format!("{} mid cut(s)", mid_cuts.len()));
        let mut parts: Vec<String> = Vec::new();
        let mut labels: Vec<String> = Vec::new();
        let mut cur = 0.0_f64;
        let mut idx = 0usize;
        for (s, e) in mid_cuts {
            if s > cur + 0.25 {
                let lbl = format!("p{}", idx);
                parts.push(format!(
                    "[0:a]atrim=start={:.3}:end={:.3},asetpts=PTS-STARTPTS[{}]",
                    cur, s, lbl
                ));
                labels.push(format!("[{}]", lbl));
                idx += 1;
            }
            cur = cur.max(e);
        }
        if clip_end.map(|ce| ce > cur + 0.25).unwrap_or(true) {
            let lbl = format!("p{}", idx);
            if let Some(ce) = clip_end {
                parts.push(format!(
                    "[0:a]atrim=start={:.3}:end={:.3},asetpts=PTS-STARTPTS[{}]",
                    cur, ce, lbl
                ));
            } else {
                parts.push(format!(
                    "[0:a]atrim=start={:.3},asetpts=PTS-STARTPTS[{}]",
                    cur, lbl
                ));
            }
            labels.push(format!("[{}]", lbl));
        }
        let fc = if labels.len() == 1 {
            format!("{}; {}afade=t=in:d=0.02,{}[out]", parts[0], labels[0], norm_chain)
        } else {
            format!(
                "{}; {}concat=n={}:v=0:a=1,afade=t=in:d=0.02,{}[out]",
                parts.join("; "),
                labels.join(""),
                labels.len(),
                norm_chain
            )
        };
        args.push("-filter_complex".into());
        args.push(fc);
        args.push("-map".into());
        args.push("[out]".into());
    } else {
        let mut af_steps: Vec<String> = Vec::new();
        if seek_start <= 0.0 {
            // Only trim true digital dead-air (-65 dB); never clip soft acoustic/ambient intros!
            af_steps.push(
                "silenceremove=start_periods=1:start_duration=0:start_threshold=-65dB".into(),
            );
        } else {
            // 20ms micro fade-in after fast range-seek past a SponsorBlock skit so there is zero click!
            af_steps.push("afade=t=in:d=0.02".into());
        }
        if let Some(ce) = clip_end {
            args.push("-t".into());
            args.push(format!("{:.3}", ce));
            if ce > 2.0 {
                af_steps.push(format!("afade=t=out:st={:.3}:d=0.35", ce - 0.35));
            }
        }
        af_steps.push(norm_chain.into());
        args.push("-af".into());
        args.push(af_steps.join(","));
    }

    args.push("-f".into());
    args.push("s16le".into());
    args.push("-ac".into());
    args.push(CHANNELS.to_string());
    args.push("-ar".into());
    args.push(SAMPLE_RATE.to_string());
    args.push("pipe:1".into());

    (args, notes.join(", "))
}

struct StreamState {
    chunks: VecDeque<Vec<u8>>,
    eof: bool,
    closed: bool,
    err_text: String,
}

pub enum PopResult {
    Chunk(Vec<u8>),
    Timeout,
    Eof,
}

pub struct PrebufferedStream {
    #[allow(dead_code)]
    pub video_id: String,
    pub sb_note: String,
    state: Arc<(Mutex<StreamState>, Condvar)>,
    child: Mutex<Option<Child>>,
    ytdlp_child: Mutex<Option<Child>>,
}

impl PrebufferedStream {
    pub fn spawn(video_id: String, ff_args: &[String], sb_note: String) -> std::io::Result<Arc<Self>> {
        let mut cmd = spawn_ffmpeg_command(ff_args);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let state = Arc::new((
            Mutex::new(StreamState {
                chunks: VecDeque::with_capacity(MAX_PREBUF_CHUNKS),
                eof: false,
                closed: false,
                err_text: String::new(),
            }),
            Condvar::new(),
        ));

        let st_clone = Arc::clone(&state);
        let _ = thread::Builder::new()
            .name(format!("ff-read-{}", &video_id[..video_id.len().min(6)]))
            .spawn(move || {
                read_loop(stdout, stderr, st_clone);
            });

        Ok(Arc::new(Self {
            video_id,
            sb_note,
            state,
            child: Mutex::new(Some(child)),
            ytdlp_child: Mutex::new(None),
        }))
    }

    /// Fallback pipeline for tracks whose direct `googlevideo.com` URL returns 403 to raw ffmpeg:
    /// streams audio directly through `yt-dlp -o -` piped into `ffmpeg -i pipe:0`.
    pub fn spawn_ytdlp_pipe(
        video_id: String,
        cookie_args: &[String],
        sb_note: String,
    ) -> std::io::Result<Arc<Self>> {
        let url = format!("https://music.youtube.com/watch?v={}", video_id);
        let mut yargs: Vec<String> = Vec::new();
        yargs.extend(cookie_args.iter().cloned());
        yargs.extend(
            [
                "--extractor-args",
                "youtube:player_client=tv_simply,web_music,web",
                "-f",
                "bestaudio/best",
                "--no-playlist",
                "--no-warnings",
                "--quiet",
                "-o",
                "-",
                &url,
            ]
            .into_iter()
            .map(String::from),
        );
        let mut ycmd = spawn_ytdlp_command(&yargs);
        ycmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut ychild = ycmd.spawn()?;
        let ystdout = ychild.stdout.take().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "yt-dlp stdout unavailable")
        })?;

        let norm_chain = "silenceremove=start_periods=1:start_duration=0:start_threshold=-65dB,dynaudnorm=f=50:g=5:p=0.90:m=4.5:s=10.0,alimiter=limit=0.93:attack=5:release=50";
        let ff_args: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-i".into(),
            "pipe:0".into(),
            "-vn".into(),
            "-af".into(),
            norm_chain.into(),
            "-f".into(),
            "s16le".into(),
            "-ac".into(),
            CHANNELS.to_string(),
            "-ar".into(),
            SAMPLE_RATE.to_string(),
            "pipe:1".into(),
        ];

        let mut fcmd = spawn_ffmpeg_command(&ff_args);
        fcmd.stdin(Stdio::from(ystdout))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut fchild = match fcmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = ychild.kill();
                let _ = ychild.wait();
                return Err(e);
            }
        };
        let stdout = fchild.stdout.take();
        let stderr = fchild.stderr.take();

        let state = Arc::new((
            Mutex::new(StreamState {
                chunks: VecDeque::with_capacity(MAX_PREBUF_CHUNKS),
                eof: false,
                closed: false,
                err_text: String::new(),
            }),
            Condvar::new(),
        ));

        let st_clone = Arc::clone(&state);
        let _ = thread::Builder::new()
            .name(format!("ff-pipe-{}", &video_id[..video_id.len().min(6)]))
            .spawn(move || {
                read_loop(stdout, stderr, st_clone);
            });

        Ok(Arc::new(Self {
            video_id,
            sb_note,
            state,
            child: Mutex::new(Some(fchild)),
            ytdlp_child: Mutex::new(Some(ychild)),
        }))
    }

    pub fn pop_chunk(&self, timeout: Duration) -> PopResult {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap();
        while st.chunks.is_empty() && !st.eof && !st.closed {
            let now = Instant::now();
            if now >= deadline {
                return PopResult::Timeout;
            }
            let (guard, _) = cv.wait_timeout(st, deadline - now).unwrap();
            st = guard;
        }
        if let Some(ch) = st.chunks.pop_front() {
            cv.notify_all();
            PopResult::Chunk(ch)
        } else {
            PopResult::Eof
        }
    }

    pub fn ready_chunks(&self) -> usize {
        self.state.0.lock().unwrap().chunks.len()
    }

    /// Blocks until at least `min_chunks` PCM chunks are decoded in RAM, EOF is reached,
    /// or `timeout` elapses. Returns `true` if audio is ready (non-empty).
    pub fn wait_ready(&self, min_chunks: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap();
        while st.chunks.len() < min_chunks && !st.eof && !st.closed {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (guard, _) = cv.wait_timeout(st, deadline - now).unwrap();
            st = guard;
        }
        !st.chunks.is_empty()
    }

    pub fn is_dead_empty(&self) -> bool {
        let st = self.state.0.lock().unwrap();
        (st.eof || st.closed) && st.chunks.is_empty()
    }

    pub fn err_text(&self) -> String {
        self.state.0.lock().unwrap().err_text.clone()
    }

    pub fn close(&self) {
        {
            let (lock, cv) = &*self.state;
            let mut st = lock.lock().unwrap();
            st.closed = true;
            cv.notify_all();
        }
        let mut guard = self.child.lock().unwrap();
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let mut yguard = self.ytdlp_child.lock().unwrap();
        if let Some(mut ychild) = yguard.take() {
            let _ = ychild.kill();
            let _ = ychild.wait();
        }
    }
}

impl Drop for PrebufferedStream {
    fn drop(&mut self) {
        self.close();
    }
}

fn read_loop(
    stdout: Option<std::process::ChildStdout>,
    mut stderr: Option<std::process::ChildStderr>,
    state: Arc<(Mutex<StreamState>, Condvar)>,
) {
    let (lock, cv) = &*state;
    if let Some(mut out) = stdout {
        let mut read_err = String::new();
        loop {
            {
                let mut st = lock.lock().unwrap();
                while st.chunks.len() >= MAX_PREBUF_CHUNKS && !st.closed {
                    let (g, _) = cv.wait_timeout(st, Duration::from_millis(200)).unwrap();
                    st = g;
                }
                if st.closed {
                    break;
                }
            }

            let mut buf = vec![0u8; CHUNK_BYTES];
            let mut filled = 0usize;
            while filled < CHUNK_BYTES {
                match out.read(&mut buf[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        read_err = e.to_string();
                        break;
                    }
                }
            }
            if filled == 0 {
                break;
            }
            // Remaining bytes in buf[filled..] are already 0
            let mut st = lock.lock().unwrap();
            if st.closed {
                break;
            }
            st.chunks.push_back(buf);
            cv.notify_all();
        }

        if !read_err.is_empty() {
            let mut st = lock.lock().unwrap();
            if st.err_text.is_empty() {
                st.err_text = read_err;
            }
        }
    }

    if let Some(ref mut err_pipe) = stderr {
        let mut raw = Vec::new();
        let _ = err_pipe.take(4096).read_to_end(&mut raw);
        let text = String::from_utf8_lossy(&raw);
        if let Some(last) = text.lines().map(str::trim).filter(|l| !l.is_empty()).last() {
            let mut st = lock.lock().unwrap();
            st.err_text = last.to_string();
        }
    }

    let mut st = lock.lock().unwrap();
    st.eof = true;
    cv.notify_all();
}

fn spawn_ytdlp_command(args: &[String]) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = Command::new("yt-dlp");
        cmd.args(args).creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("yt-dlp");
        cmd.args(args);
        cmd
    }
}

fn spawn_ffmpeg_command(ff_args: &[String]) -> Command {
    // Run ffmpeg at normal OS priority (never `nice 19`!): real-time audio decode uses <0.5% CPU,
    // and starving it under `nice 19` during game shader/CPU spikes causes immediate radio stutter.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = Command::new("ffmpeg");
        cmd.args(ff_args).creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(ff_args);
        cmd
    }
}
