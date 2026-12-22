//! GTA VI YouTube Music Radio (`yt_music_radio.asi`)
//! Standalone ASI plugin for GTA VI (Xbox Series build 1.0.2.1 under VODKA / Larp / ViceHook).

mod cover;
mod daemon_launch;
mod mem;
mod prompts;
mod radio;

use std::ffi::c_void;
use std::path::PathBuf;

use windows_sys::Win32::Foundation::{CloseHandle, HMODULE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W, TH32CS_SNAPMODULE,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_PIN,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcessId, Sleep};

const DLL_PROCESS_ATTACH: u32 = 1;
const DLL_PROCESS_DETACH: u32 = 0;

/// Scans loaded process modules for GTA VI 1.0.2.1 (`game_scarlett_master.exe`, `larp-image-*.dll`,
/// `vodka-image-*.dll`, etc.) and verifies its 1.0.2.1 signature (`VT_TEXT_OBJ` / `VT_WAVE_PLAYER`).
fn find_gtavi_image_base() -> usize {
    const RVA_VT_TEXT_OBJ: usize = 0x0650_1A20;
    const RVA_VT_TEXT_FIRST: usize = 0x0375_6740;
    const RVA_VT_WAVE_PLAYER: usize = 0x065F_4E20;
    const RVA_FN_GENERATE_FRAME: usize = 0x0003_4EB0;

    let pid = unsafe { GetCurrentProcessId() };
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, pid) };
    if snap.is_null() || snap == INVALID_HANDLE_VALUE {
        return 0;
    }
    let mut me: MODULEENTRY32W = unsafe { std::mem::zeroed() };
    me.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
    let mut found = 0usize;
    if unsafe { Module32FirstW(snap, &mut me) } != 0 {
        loop {
            let base = me.modBaseAddr as usize;
            let size = me.modBaseSize as usize;
            if size >= 0x0700_0000
                && mem::is_readable(base, 0x1000)
                && unsafe { std::ptr::read_unaligned(base as *const u16) } == 0x5A4D
            {
                let text_ok = mem::is_readable(base + RVA_VT_TEXT_OBJ, 8)
                    && unsafe { *((base + RVA_VT_TEXT_OBJ) as *const usize) } == base + RVA_VT_TEXT_FIRST;
                let wp_ok = mem::is_readable(base + RVA_VT_WAVE_PLAYER, 8)
                    && unsafe { *((base + RVA_VT_WAVE_PLAYER) as *const usize) } == base + RVA_FN_GENERATE_FRAME;
                if text_ok || wp_ok {
                    found = base;
                    break;
                }
            }
            if unsafe { Module32NextW(snap, &mut me) } == 0 {
                break;
            }
        }
    }
    unsafe { CloseHandle(snap) };
    found
}

#[derive(Clone, Debug)]
pub struct Config {
    pub pcm_port: u16,
    pub http_port: u16,
    pub album_art: bool,
    pub native_prompts: bool,
    pub dance_groove: bool,
    pub volume_db: f32,
    pub dialogue_dip_db: f32,
    pub car_to_earbuds: bool,
    pub auto_resume_secs: u32,
    pub auto_start_daemon: bool,
    pub voice_search: bool,
    pub mod_dir: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            pcm_port: 8793,
            http_port: 8794,
            album_art: true,
            native_prompts: true,
            dance_groove: true,
            volume_db: 0.0,
            dialogue_dip_db: -6.0,
            car_to_earbuds: true,
            auto_resume_secs: 20,
            auto_start_daemon: true,
            voice_search: true,
            mod_dir: PathBuf::from("."),
        }
    }
}

fn module_dir(hmod: HMODULE) -> PathBuf {
    let mut buf = [0u16; 1024];
    let len = unsafe { GetModuleFileNameW(hmod, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len > 0 && len < buf.len() {
        let p = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
        if let Some(parent) = p.parent() {
            return parent.to_path_buf();
        }
    }
    PathBuf::from(".")
}

fn load_config(dir: &PathBuf) -> Config {
    let mut cfg = Config {
        mod_dir: dir.clone(),
        ..Config::default()
    };
    let path = dir.join("yt_music_radio.toml");
    let Ok(raw) = std::fs::read_to_string(path) else {
        return cfg;
    };
    for line in raw.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim().trim_matches('"').trim_matches('\'');
        match k {
            "pcm_port" => {
                if let Ok(p) = v.parse() {
                    cfg.pcm_port = p;
                }
            }
            "http_port" => {
                if let Ok(p) = v.parse() {
                    cfg.http_port = p;
                }
            }
            "album_art" => cfg.album_art = !matches!(v, "false" | "0" | "no" | "off"),
            "native_prompts" => cfg.native_prompts = !matches!(v, "false" | "0" | "no" | "off"),
            "dance_groove" => cfg.dance_groove = !matches!(v, "false" | "0" | "no" | "off"),
            "volume_db" => {
                if let Ok(db) = v.parse() {
                    cfg.volume_db = db;
                }
            }
            "dialogue_dip_db" => {
                if let Ok(db) = v.parse::<f32>() {
                    cfg.dialogue_dip_db = db.clamp(-18.0, 0.0);
                }
            }
            "car_to_earbuds" => cfg.car_to_earbuds = !matches!(v, "false" | "0" | "no" | "off"),
            "auto_resume_secs" | "auto_retune_secs" => {
                if let Ok(s) = v.parse::<u32>() {
                    cfg.auto_resume_secs = s.min(600);
                }
            }
            "auto_start_daemon" => cfg.auto_start_daemon = !matches!(v, "false" | "0" | "no" | "off"),
            "voice_search" => cfg.voice_search = !matches!(v, "false" | "0" | "no" | "off"),
            _ => {}
        }
    }
    cfg
}

#[no_mangle]
pub unsafe extern "system" fn DllMain(hmod: HMODULE, reason: u32, reserved: *mut c_void) -> i32 {
    match reason {
        DLL_PROCESS_ATTACH => {
            // Pin module so active hooks/caves can never be unmapped underneath live game threads.
            let mut pinned: HMODULE = std::ptr::null_mut();
            let _ = unsafe {
                GetModuleHandleExW(
                    GET_MODULE_HANDLE_EX_FLAG_PIN | GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                    hmod as *const u16,
                    &mut pinned,
                )
            };
            let dir = module_dir(hmod);
            mem::init_log(dir.join("yt_music_radio.log"));
            let cfg = load_config(&dir);
            let _ = std::thread::Builder::new()
                .name("yt_music_init".to_string())
                .spawn(move || {
                    let probe_ok = mem::install_probe_handler();
                    mem::log_line(&format!(
                        "[init] GTA VI YouTube Music Radio v1.1.2 starting (veh_read_probe={probe_ok})..."
                    ));
                    let mut base = 0usize;
                    for _ in 0..300 {
                        base = find_gtavi_image_base();
                        if mem::is_canon_ptr(base) {
                            break;
                        }
                        unsafe { Sleep(250) };
                    }
                    if !mem::is_canon_ptr(base) {
                        mem::log_line("[init] Timed out waiting for GTA VI 1.0.2.1 image module");
                        return;
                    }
                    mem::log_line(&format!("[init] Found GTA VI 1.0.2.1 image base = {base:#x}, cfg={cfg:?}"));
                    radio::run_main_loop(base, cfg);
                });
        }
        DLL_PROCESS_DETACH => {
            radio::shutdown(!reserved.is_null());
            mem::remove_probe_handler();
        }
        _ => {}
    }
    1
}
