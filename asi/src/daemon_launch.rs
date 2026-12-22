//! Automatic companion daemon bootstrap for both native Windows and Linux/Proton.
//!
//! - On native Windows: spawns `gtavi-ytmusic-daemon.exe` (falling back to `yt_music_daemon.py`)
//!   with `CREATE_NO_WINDOW`.
//! - Under Wine / Proton: delegates to the native Linux host OS via Wine's
//!   `C:\windows\system32\start.exe /unix /bin/sh -c ...`, escaping the Steam Linux Runtime
//!   container with `steam-runtime-launch-client --host` when present (pattern inspired by
//!   `vantajem`'s `linux_host.rs` in `GTA-VI-Spotify-Radio-Linux`), and unsetting Proton's
//!   `LD_LIBRARY_PATH` / `LD_PRELOAD` so host binaries (`gtavi-ytmusic-daemon`, `yt-dlp`,
//!   `ffmpeg`, `pw-record`) run cleanly with host system libraries and browser cookies.

use std::ffi::{c_char, CStr, OsStr};
use std::fs::OpenOptions;
use std::net::{SocketAddr, TcpStream};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapFree};

use crate::mem::log_line;
use crate::Config;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Returns `true` when running inside Wine or Proton.
pub fn is_wine_or_proton() -> bool {
    unsafe {
        let ntdll = GetModuleHandleA(b"ntdll.dll\0".as_ptr());
        if !ntdll.is_null() && GetProcAddress(ntdll, b"wine_get_version\0".as_ptr()).is_some() {
            return true;
        }
    }
    std::env::var_os("WINEPREFIX").is_some()
        || std::env::var_os("STEAM_COMPAT_DATA_PATH").is_some()
        || std::env::var_os("LARP_LINUX_DATA").is_some()
}

/// Converts a Windows/Wine path (e.g. `Z:\home\user\...` or `C:\...`) to a native Unix path.
pub fn wine_path_to_unix(path: &Path) -> Option<String> {
    // 1. Authoritative Wine API: kernel32!wine_get_unix_file_name(LPCWSTR) -> LPSTR
    unsafe {
        let k32 = GetModuleHandleA(b"kernel32.dll\0".as_ptr());
        if !k32.is_null() {
            if let Some(sym) = GetProcAddress(k32, b"wine_get_unix_file_name\0".as_ptr()) {
                type WineGetUnixFn = unsafe extern "system" fn(*const u16) -> *mut c_char;
                let func: WineGetUnixFn = std::mem::transmute(sym);
                let wide: Vec<u16> = OsStr::new(path).encode_wide().chain(Some(0)).collect();
                let ptr = func(wide.as_ptr());
                if !ptr.is_null() {
                    let s = CStr::from_ptr(ptr).to_string_lossy().into_owned();
                    HeapFree(GetProcessHeap(), 0, ptr as *const _);
                    if s.starts_with('/') {
                        return Some(s);
                    }
                }
            }
        }
    }

    // 2. Deterministic fallback for Z:\ (host root) and C:\ ($WINEPREFIX/drive_c)
    let raw = path.to_string_lossy();
    let trimmed = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 3 && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/') {
        let drive = bytes[0].to_ascii_lowercase();
        let rest = trimmed[2..].replace('\\', "/");
        if drive == b'z' {
            return Some(rest);
        }
        if drive == b'c' {
            if let Ok(prefix) = std::env::var("WINEPREFIX") {
                if prefix.starts_with('/') {
                    let p = prefix.trim_end_matches('/');
                    return Some(format!("{p}/drive_c{rest}"));
                }
            }
        }
    }
    None
}

fn daemon_listening(http_port: u16) -> bool {
    let addr: SocketAddr = ([127, 0, 0, 1], http_port).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok()
}

fn wait_for_daemon(http_port: u16, log_hint: &str) {
    let started = Instant::now();
    let deadline = started + Duration::from_secs(3);
    while Instant::now() < deadline {
        if daemon_listening(http_port) {
            log_line(&format!(
                "[daemon] Native daemon ready on 127.0.0.1:{http_port} in {} ms",
                started.elapsed().as_millis()
            ));
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    log_line(&format!(
        "[daemon] Spawned daemon; still starting after 3s (check {log_hint})"
    ));
}

fn find_toml_config(mod_dir: &Path) -> Option<PathBuf> {
    let p = mod_dir.join("yt_music_radio.toml");
    p.is_file().then_some(p)
}

fn spawn_linux_host(cfg: &Config) -> bool {
    let rust_candidates = [
        cfg.mod_dir.join("gtavi-ytmusic-daemon"),
        cfg.mod_dir.join("daemon").join("gtavi-ytmusic-daemon"),
        cfg.mod_dir
            .join("daemon-rs")
            .join("target")
            .join("release")
            .join("gtavi-ytmusic-daemon"),
    ];
    let py_candidates = [
        cfg.mod_dir.join("yt_music_daemon.py"),
        cfg.mod_dir.join("daemon").join("yt_music_daemon.py"),
    ];

    let (target_win, is_python) = if let Some(bin) = rust_candidates.into_iter().find(|p| p.is_file()) {
        (bin, false)
    } else if let Some(py) = py_candidates.into_iter().find(|p| p.is_file()) {
        (py, true)
    } else {
        log_line(&format!(
            "[daemon] Proton/Wine detected, but neither gtavi-ytmusic-daemon nor yt_music_daemon.py found in {}",
            cfg.mod_dir.display()
        ));
        return false;
    };

    let Some(unix_target) = wine_path_to_unix(&target_win) else {
        log_line(&format!(
            "[daemon] Could not map Wine path to Unix: {}",
            target_win.display()
        ));
        return false;
    };

    let unix_cfg = find_toml_config(&cfg.mod_dir)
        .and_then(|p| wine_path_to_unix(&p))
        .unwrap_or_default();

    let log_win = cfg.mod_dir.join("gtavi_ytmusic_daemon.log");
    let unix_log = wine_path_to_unix(&log_win).unwrap_or_else(|| "/tmp/gtavi_ytmusic_daemon.log".to_string());

    // All paths are passed strictly as positional shell arguments ($1..$4), never interpolated.
    // Unsetting LD_LIBRARY_PATH / LD_PRELOAD avoids Proton runtime library conflicts on the host.
    let shell_script = if is_python {
        r#"unset LD_LIBRARY_PATH LD_PRELOAD
export PATH="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin${PATH:+:$PATH}"
target="$1"; cfg="$2"; log="$3"
if [ -n "$cfg" ]; then
  set -- -u "$target" --config "$cfg"
else
  set -- -u "$target"
fi
if command -v steam-runtime-launch-client >/dev/null 2>&1; then
  nohup steam-runtime-launch-client --host -- python3 "$@" </dev/null >>"$log" 2>&1 &
else
  nohup python3 "$@" </dev/null >>"$log" 2>&1 &
fi"#
    } else {
        r#"chmod +x "$1" 2>/dev/null || true
unset LD_LIBRARY_PATH LD_PRELOAD
export PATH="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin${PATH:+:$PATH}"
target="$1"; cfg="$2"; log="$3"
if [ -n "$cfg" ]; then
  set -- --config "$cfg"
else
  set --
fi
if command -v steam-runtime-launch-client >/dev/null 2>&1; then
  nohup steam-runtime-launch-client --host -- "$target" "$@" </dev/null >>"$log" 2>&1 &
else
  nohup "$target" "$@" </dev/null >>"$log" 2>&1 &
fi"#
    };

    let mut cmd = Command::new(r"C:\windows\system32\start.exe");
    cmd.args([
        "/unix",
        "/bin/sh",
        "-c",
        shell_script,
        "gtavi-ytmusic-launcher",
        &unix_target,
        &unix_cfg,
        &unix_log,
    ])
    .creation_flags(CREATE_NO_WINDOW);

    match cmd.status() {
        Ok(st) if st.success() => {
            log_line(&format!(
                "[daemon] Auto-started Linux host daemon via start.exe /unix: {} (log: {})",
                unix_target, unix_log
            ));
            wait_for_daemon(cfg.http_port, &unix_log);
            true
        }
        Ok(st) => {
            log_line(&format!(
                "[daemon] start.exe /unix exited with {st} for {unix_target}"
            ));
            false
        }
        Err(e) => {
            log_line(&format!("[daemon] Failed to invoke start.exe /unix: {e}"));
            false
        }
    }
}

fn spawn_windows_native(cfg: &Config) -> bool {
    let rust_candidates = [
        cfg.mod_dir.join("gtavi-ytmusic-daemon.exe"),
        cfg.mod_dir.join("daemon").join("gtavi-ytmusic-daemon.exe"),
        cfg.mod_dir
            .join("daemon-rs")
            .join("target")
            .join("release")
            .join("gtavi-ytmusic-daemon.exe"),
    ];
    let toml_cfg = find_toml_config(&cfg.mod_dir);
    let log_path = cfg.mod_dir.join("gtavi_ytmusic_daemon.log");

    if let Some(exe) = rust_candidates.into_iter().find(|p| p.is_file()) {
        let mut cmd = Command::new(&exe);
        if let Some(ref c) = toml_cfg {
            cmd.arg("--config").arg(c);
        }
        cmd.current_dir(&cfg.mod_dir)
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        if let Ok(f) = OpenOptions::new().create(true).append(true).open(&log_path) {
            if let Ok(f2) = f.try_clone() {
                cmd.stdout(Stdio::from(f)).stderr(Stdio::from(f2));
            }
        }
        if let Ok(_) = cmd.spawn() {
            log_line(&format!(
                "[daemon] Auto-started Windows Rust daemon: {} (log: {})",
                exe.display(),
                log_path.display()
            ));
            wait_for_daemon(cfg.http_port, &log_path.display().to_string());
            return true;
        }
    }

    // Fallback: legacy Python daemon
    let py_candidates = [
        cfg.mod_dir.join("yt_music_daemon.py"),
        cfg.mod_dir.join("daemon").join("yt_music_daemon.py"),
    ];
    let Some(script) = py_candidates.into_iter().find(|p| p.is_file()) else {
        return false;
    };
    for py in ["pyw.exe", "pythonw.exe", "python.exe", "py.exe"] {
        let mut cmd = Command::new(py);
        if py == "py.exe" || py == "pyw.exe" {
            cmd.arg("-3");
        }
        cmd.arg(&script);
        if let Some(ref c) = toml_cfg {
            cmd.arg("--config").arg(c);
        }
        cmd.current_dir(&cfg.mod_dir)
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        if cmd.spawn().is_ok() {
            log_line(&format!(
                "[daemon] Auto-started Python daemon via {py}: {}",
                script.display()
            ));
            wait_for_daemon(cfg.http_port, &log_path.display().to_string());
            return true;
        }
    }
    false
}

/// Ensures the companion daemon is listening on `127.0.0.1:http_port`, auto-launching it if needed.
pub fn try_auto_start_daemon(cfg: &Config) {
    if !cfg.auto_start_daemon {
        return;
    }
    if daemon_listening(cfg.http_port) {
        log_line(&format!(
            "[daemon] Already listening on 127.0.0.1:{}",
            cfg.http_port
        ));
        return;
    }
    if is_wine_or_proton() {
        let _ = spawn_linux_host(cfg);
    } else {
        let _ = spawn_windows_native(cfg);
    }
}
