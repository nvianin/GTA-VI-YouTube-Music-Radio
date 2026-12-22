//! Native GTA VI YouTube Music 3D Radio Station ("YT MUSIC").
//!
//! Injects a full-citizen radio station into `g_RadioAudioEntity` (GTA VI Xbox 1.0.2.1):
//! - Native 48 kHz 3D mixer injection via `audWavePlayer::GenerateFrame` vtable hook
//! - Station name ("YT MUSIC") via `CText::Get` cave
//! - Live Song Title & Artist on Car, Earbuds, and World/Apartment Radio wheels
//! - Live 256x256 RGBA8 Album Art on the Radio Wheel (`cover.rs`)
//! - Native GTA VI bottom-right `CUiPrompt` wheel controls (`prompts.rs`)
//! - Optional In-Car Dance Groove hooks
//! - Exact-beat Pause/Map freeze (`RVA_TIMER_PAUSE_COUNTS`)

use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThread, SetThreadPriority, Sleep,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows_sys::Win32::UI::Input::XboxController::{XInputGetState, XINPUT_STATE};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use crate::cover::{self, COVER_BYTES, YT_MUSIC_ICON_KEY};
use crate::mem::{
    alloc_near_2gb_cave, is_canon_ptr, is_readable, is_writable, log_line, patch_bytes,
    wall_now_ms, write_vtable_slot, IMAGE_BASE,
};
use crate::prompts;
use crate::Config;

const RVA_G_RADIO_AUDIO_ENTITY: usize = 0x0AB5_CDF8;
const RVA_GET_VEH_RADIO_EMITTER: usize = 0x04FD_45C0;
const RVA_GET_EARBUDS_EMITTER: usize = 0x0064_3E00;
const RVA_RADIO_REQ_INIT: usize = 0x014E_4890;
const RVA_APPLY_RADIO_REQ: usize = 0x014E_4FC0;
const RVA_QOL_E8_SITE: usize = 0x00BF_117B;
const RVA_QOL_E8_ORIG: usize = 0x0245_D6A0;
const ORIG_QOL_E8: [u8; 5] = [0xE8, 0x20, 0xC5, 0x86, 0x01];
const RVA_IS_ANY_CONVERSATION_PLAYING: usize = 0x0214_67E0;
const RVA_TIMER_PAUSE_COUNTS: usize = 0x0744_62F0;
const RVA_VT_WAVE_PLAYER: usize = 0x065F_4E20;
const RVA_FN_GENERATE_FRAME: usize = 0x0003_4EB0;
const RVA_G_MIXER_OUT: usize = 0x0A92_3120;
const RVA_G_MIXER_AUDIO: usize = 0x0A92_4088;

const RVA_CTEXT_E8_LOOKUP: usize = 0x00B8_5D1D;
const RVA_CTEXT_LOOKUP_ORIG: usize = 0x0375_D280;
const ORIG_CTEXT_E8: [u8; 5] = [0xE8, 0x5E, 0x75, 0xBD, 0x02];

const RVA_FN_TITLE_KEY: usize = 0x04C0_BBD0;
const RVA_FN_ARTIST_KEY: usize = 0x04C0_BD00;
const RVA_FN_TITLE_STREAM_KEY: usize = 0x04C0_BC70;
const RVA_FN_ARTIST_STREAM_KEY: usize = 0x04C0_BDA0;
const RVA_FN_TEXT_RESOLVE: usize = 0x0375_80D0;
const RVA_VT_TEXT_OBJ: usize = 0x0650_1A20;
const RVA_VT_TEXT_FIRST: usize = 0x0375_6740;
const RVA_FN_ROW_SCAN: usize = 0x0246_2970;

const PRO_KEY5: [u8; 5] = [0x56, 0x48, 0x83, 0xEC, 0x50];
const PRO_STREAM_KEY6: [u8; 6] = [0x56, 0x57, 0x48, 0x83, 0xEC, 0x38];
const PRO_RESOLVE6: [u8; 6] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55];
const ROW_SCAN_ORIG_57: [u8; 57] = [
    0x66, 0x85, 0xD2, 0x74, 0x11, 0x0F, 0xB7, 0xC2, 0x44, 0x39, 0x01, 0x74, 0x12, 0x48, 0x83, 0xC1,
    0x18, 0x48, 0xFF, 0xC8, 0x75, 0xF2, 0x41, 0xC7, 0x41, 0x04, 0x87, 0x44, 0xCB, 0xA4, 0xC3, 0x45,
    0x89, 0x01, 0x8B, 0x41, 0x04, 0x41, 0x89, 0x41, 0x04, 0x48, 0x8B, 0x41, 0x08, 0x49, 0x89, 0x41,
    0x08, 0x8B, 0x41, 0x10, 0x41, 0x89, 0x41, 0x10, 0xC3,
];

const RVA_FN_DANCE_STREAM_FOR: usize = 0x0177_5AB0;
const RVA_FN_DANCE_STATION_FOR: usize = 0x0510_3010;
const RVA_FN_DANCE_STATION_STREAM: usize = 0x0510_3000;
const DANCE_SITES: [usize; 10] = [
    0x0177_5609, 0x0177_5912, 0x0433_0683, 0x020C_4BDC, 0x020C_4D0C,
    0x0245_DB60, 0x0433_081E, 0x0433_1A6B, 0x0434_2EBF, 0x043E_2D25,
];
const DANCE_DIRECT: [usize; 2] = [0x00FB_BB52, 0x008D_C1DD];

const YT_MUSIC_HASH: u32 = 0xC1A7_9B46; // joaat("audio_mix_vyb_01") -> preloaded 256x256 wheel icon tile
const YT_MUSIC_ORDER: u32 = 25_000;
const YT_STATION_FLAGS: u32 = 0xAAAA_A100;
const VCRR_TEMPLATE_HASH: u32 = 0xA7E5_57A1;
const ST_CLONE_SIZE: usize = 0x670;
const ST_ASSET_OFF: usize = 0x700;
const ST_ASSET_MAX: usize = 0x400;
const ST_SOUND_ID_OFF: usize = 0x08;
const WP_SLOTS_OFF: usize = 0x08;
const WP_SOUND_ID_OFF: usize = 0x34;
const WP_CHANNELS_OFF: usize = 0x78;
const WP_HEADROOM_OFF: usize = 0xEC;
const MIXER_FRAMES: usize = 256;
const RING_FRAMES: usize = 1 << 18; // 5.46s stereo f32 @ 48kHz (absorbs heavy shader/CPU hitches!)
const RING_PREROLL: usize = 4_800;  // 100ms preroll (daemon bursts 500ms -> <15ms start, 500ms cushion!)
const RING_HIGH: usize = 144_000;   // 3.0s max queue (never drops audio on brief shader freezes!)
const RING_TRIM_TARGET: usize = 24_000; // 500ms steady-state cushion after overflow resync

const META_NKEYS: u32 = 64;
const META_TITLE_KEY_BASE: u32 = 0x62E1_B100;
const META_ARTIST_KEY_BASE: u32 = 0x62E1_B200;
const ROW_SCAN_NO_TEXT: u32 = 0xA4CB_4487;
const YT_NAME_BYTES: &[u8] = b"YT MUSIC\0";

static SHUTDOWN: AtomicBool = AtomicBool::new(false);
static CFG_PCM_PORT: AtomicU32 = AtomicU32::new(8793);
static CFG_HTTP_PORT: AtomicU32 = AtomicU32::new(8794);
static CFG_ALBUM_ART: AtomicBool = AtomicBool::new(true);
static CFG_NATIVE_PROMPTS: AtomicBool = AtomicBool::new(true);
static CFG_DANCE_GROOVE: AtomicBool = AtomicBool::new(true);
static CFG_VOL_GAIN_BITS: AtomicU32 = AtomicU32::new(0x3F80_0000); // 1.0f32
static CFG_DIALOGUE_COMP_BITS: AtomicU32 = AtomicU32::new(0x3F80_0000); // 1.0f32 (never boost > 1.0x on non-ducked distant speech!)
static CFG_CAR_TO_EARBUDS: AtomicBool = AtomicBool::new(true);
static CFG_AUTO_RESUME_SECS: AtomicU32 = AtomicU32::new(20);
static CFG_VOICE_SEARCH: AtomicBool = AtomicBool::new(true);
static YT_EARBUDS_TUNED: AtomicBool = AtomicBool::new(false);
static DIALOGUE_ACTIVE: AtomicBool = AtomicBool::new(false);
static YT_DUCK_CUR: AtomicU32 = AtomicU32::new(0x3F80_0000); // 1.0f32

static QOL_PREV_VEH: AtomicUsize = AtomicUsize::new(0);
static QOL_LAST_YT_VEH_MS: AtomicU64 = AtomicU64::new(0);
static QOL_LAST_YT_EB_MS: AtomicU64 = AtomicU64::new(0);
static QOL_VEH_OFF_SINCE_MS: AtomicU64 = AtomicU64::new(0);
static QOL_EB_OFF_SINCE_MS: AtomicU64 = AtomicU64::new(0);
static QOL_PREV_EB_YT: AtomicBool = AtomicBool::new(false);
static QOL_PREV_EB_EQUIPPED: AtomicBool = AtomicBool::new(false);
static QOL_PEND_EB_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
static QOL_PEND_EB_NEXT_TRY_MS: AtomicU64 = AtomicU64::new(0);
static QOL_PEND_EB_TRIES: AtomicU32 = AtomicU32::new(0);
static QOL_PEND_EB_YT_HITS: AtomicU32 = AtomicU32::new(0);
static QOL_PEND_VEH: AtomicUsize = AtomicUsize::new(0);
static QOL_PEND_VEH_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
static QOL_PEND_VEH_NEXT_TRY_MS: AtomicU64 = AtomicU64::new(0);
static QOL_PEND_VEH_TRIES: AtomicU32 = AtomicU32::new(0);

static YT_STATION_PTR: AtomicUsize = AtomicUsize::new(0);
static YT_WP_INSTALLED: AtomicBool = AtomicBool::new(false);
static YT_WP_INFLIGHT: AtomicU32 = AtomicU32::new(0);
static YT_LAST_HIT_MS: AtomicU64 = AtomicU64::new(0);
static YT_WORLD_WHEEL_OPEN_MS: AtomicU64 = AtomicU64::new(0);
static YT_WAS_TUNED: AtomicBool = AtomicBool::new(false);
static YT_CMD_QUEUE: Mutex<VecDeque<u32>> = Mutex::new(VecDeque::new());
static YT_VOICE_LISTENING: AtomicBool = AtomicBool::new(false);
static YT_LAST_ART_HASH: AtomicU64 = AtomicU64::new(0);

fn push_cmd(cmd: u32) {
    if let Ok(mut q) = YT_CMD_QUEUE.lock() {
        if q.len() >= 16 {
            let _ = q.pop_front();
        }
        q.push_back(cmd);
    }
}

fn pop_cmd() -> Option<u32> {
    YT_CMD_QUEUE.lock().ok()?.pop_front()
}

#[inline]
fn rel32_checked(target: usize, next_ip: usize) -> Option<i32> {
    let diff = (target as i128) - (next_ip as i128);
    i32::try_from(diff).ok()
}

static YT_RING: [AtomicU32; RING_FRAMES * 2] = [const { AtomicU32::new(0) }; RING_FRAMES * 2];
static YT_RING_W: AtomicU32 = AtomicU32::new(0);
static YT_RING_R: AtomicU32 = AtomicU32::new(0);
static YT_PRIMED: AtomicBool = AtomicBool::new(false);
static YT_FLUSH_TO: AtomicU32 = AtomicU32::new(0);
static YT_FLUSH_PENDING: AtomicBool = AtomicBool::new(false);

#[inline]
fn request_ring_flush() {
    let w = YT_RING_W.load(Ordering::Acquire);
    YT_FLUSH_TO.store(w, Ordering::Release);
    YT_FLUSH_PENDING.store(true, Ordering::Release);
}
static YT_CONNECTED: AtomicBool = AtomicBool::new(false);
static YT_CONNECTED_AT_MS: AtomicU64 = AtomicU64::new(0);
static YT_CTRL_TUNED_OFF: AtomicBool = AtomicBool::new(false);
static YT_JUMP_REQ: AtomicBool = AtomicBool::new(false);
static YT_CLOCK: AtomicU32 = AtomicU32::new(u32::MAX);
static YT_READY: AtomicU32 = AtomicU32::new(u32::MAX);
static YT_TICK_AT: AtomicU32 = AtomicU32::new(u32::MAX);
static YT_TICK_N: AtomicU32 = AtomicU32::new(0);
static YT_TICK_WP: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
static YT_TICK_H: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];
static YT_SOLO_WP: AtomicUsize = AtomicUsize::new(0);
static YT_MUTE_WP: AtomicUsize = AtomicUsize::new(0);

struct NativeBlocks(UnsafeCell<[[f32; MIXER_FRAMES * 3]; 2]>);
unsafe impl Sync for NativeBlocks {}
static YT_BLK: NativeBlocks = NativeBlocks(UnsafeCell::new([[0.0; MIXER_FRAMES * 3]; 2]));
static SILENT_BLK: [f32; MIXER_FRAMES * 3] = [0.0; MIXER_FRAMES * 3];

static ORIG_CTEXT: AtomicUsize = AtomicUsize::new(0);
static META_ORIG_TITLE: AtomicUsize = AtomicUsize::new(0);
static META_ORIG_ARTIST: AtomicUsize = AtomicUsize::new(0);
static META_ORIG_RESOLVE: AtomicUsize = AtomicUsize::new(0);
static META_TITLE_OBJ: AtomicUsize = AtomicUsize::new(0);
static META_ARTIST_OBJ: AtomicUsize = AtomicUsize::new(0);
static META_TITLE_BUF: AtomicUsize = AtomicUsize::new(0);
static META_ARTIST_BUF: AtomicUsize = AtomicUsize::new(0);
static META_SONG_GEN: AtomicU32 = AtomicU32::new(1);
static STREAM_ORIG_TITLE: AtomicUsize = AtomicUsize::new(0);
static STREAM_ORIG_ARTIST: AtomicUsize = AtomicUsize::new(0);
static ROW_TPL_F10: AtomicU32 = AtomicU32::new(u32::MAX);
static DANCE_CAVE: AtomicUsize = AtomicUsize::new(0);

static META_STATE: Mutex<(String, String, String)> = Mutex::new((String::new(), String::new(), String::new()));

#[inline]
pub fn is_game_paused(base: usize) -> bool {
    is_canon_ptr(base)
        && is_readable(base + RVA_TIMER_PAUSE_COUNTS, 8)
        && unsafe { *((base + RVA_TIMER_PAUSE_COUNTS) as *const u64) } != 0
}

fn is_game_focused() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, &mut pid);
        pid == GetCurrentProcessId()
    }
}

fn read_iopad_state(base: usize) -> (u16, bool) {
    const RVA_IOPAD_ARRAY: usize = 0x09AB_1CE0;
    const IOPAD_STRIDE: usize = 0x04B0;
    if !is_canon_ptr(base) || !is_readable(base + RVA_IOPAD_ARRAY, 4 * IOPAD_STRIDE) {
        return (0, false);
    }
    let mut mask = 0u16;
    let mut rt = false;
    for i in 0..4usize {
        let pad = base + RVA_IOPAD_ARRAY + i * IOPAD_STRIDE;
        let conn = unsafe { *((pad + 0x28) as *const u8) };
        if conn != 1 {
            continue;
        }
        let bits = unsafe { *((pad + 0x4A8) as *const u32) };
        if (bits & (1 << 2)) != 0 { mask |= 0x0100; }  // LB
        if (bits & (1 << 3)) != 0 { mask |= 0x0200; }  // RB
        if (bits & (1 << 4)) != 0 { mask |= 0x8000; }  // Y
        if (bits & (1 << 5)) != 0 { mask |= 0x2000; }  // B
        if (bits & (1 << 6)) != 0 { mask |= 0x1000; }  // A
        if (bits & (1 << 7)) != 0 { mask |= 0x4000; }  // X
        if (bits & (1 << 8)) != 0 { mask |= 0x0020; }  // Back / View
        if (bits & (1 << 9)) != 0 { mask |= 0x0040; }  // L3
        if (bits & (1 << 10)) != 0 { mask |= 0x0080; } // R3
        if (bits & (1 << 11)) != 0 { mask |= 0x0010; } // Start / Menu
        if (bits & (1 << 12)) != 0 { mask |= 0x0001; } // D-Pad Up
        if (bits & (1 << 13)) != 0 { mask |= 0x0008; } // D-Pad Right
        if (bits & (1 << 14)) != 0 { mask |= 0x0002; } // D-Pad Down
        if (bits & (1 << 15)) != 0 { mask |= 0x0004; } // D-Pad Left
        let rt_f = unsafe { *((pad + 0x4C) as *const f32) };
        if rt_f.is_finite() && rt_f > 0.45 {
            rt = true;
        }
    }
    (mask, rt)
}

fn read_xinput_state(base: usize) -> (u16, bool, bool) {
    let mut phys_mask = 0u16;
    let mut phys_rt = false;
    for idx in 0..4u32 {
        let mut st: XINPUT_STATE = unsafe { std::mem::zeroed() };
        if unsafe { XInputGetState(idx, &mut st) } == 0 {
            phys_mask |= st.Gamepad.wButtons;
            if st.Gamepad.bRightTrigger > 110 {
                phys_rt = true;
            }
        }
    }
    let phys_active = phys_mask != 0 || phys_rt;
    let (io_mask, io_rt) = read_iopad_state(base);
    (phys_mask | io_mask, phys_rt || io_rt, phys_active)
}

#[inline]
fn vk_down(focused: bool, vk: i32) -> bool {
    focused && unsafe { GetAsyncKeyState(vk) } < 0
}

#[inline]
fn ctrl_down(focused: bool) -> bool {
    vk_down(focused, 0x11) || vk_down(focused, 0xA2) || vk_down(focused, 0xA3)
}

#[inline]
fn alt_down(focused: bool) -> bool {
    vk_down(focused, 0x12) || vk_down(focused, 0xA4) || vk_down(focused, 0xA5)
}

// =========================================================================
// 1. NATIVE 3D MIXER HOOK (`audWavePlayer::GenerateFrame`)
// =========================================================================

unsafe fn build_pcm_block(blk: &mut [f32; MIXER_FRAMES * 3]) {
    let mut r = YT_RING_R.load(Ordering::Relaxed);
    if YT_FLUSH_PENDING.swap(false, Ordering::AcqRel) {
        let flush_to = YT_FLUSH_TO.load(Ordering::Acquire);
        if (flush_to.wrapping_sub(r) as i32) > 0 {
            r = flush_to;
        }
        YT_PRIMED.store(false, Ordering::Relaxed);
    }
    let w = YT_RING_W.load(Ordering::Acquire);
    let mut avail = w.wrapping_sub(r) as usize;
    if avail > RING_FRAMES {
        r = w;
        avail = 0;
        YT_PRIMED.store(false, Ordering::Relaxed);
    } else if avail > RING_HIGH {
        r = w.wrapping_sub(RING_TRIM_TARGET as u32);
        avail = RING_TRIM_TARGET;
    }
    let mut primed = YT_PRIMED.load(Ordering::Relaxed);
    if !primed && avail >= RING_PREROLL {
        primed = true;
        YT_PRIMED.store(true, Ordering::Relaxed);
    } else if primed && avail < MIXER_FRAMES {
        primed = false;
        YT_PRIMED.store(false, Ordering::Relaxed);
    }
    if primed && avail >= MIXER_FRAMES {
        let base_gain = f32::from_bits(CFG_VOL_GAIN_BITS.load(Ordering::Relaxed)).clamp(0.0, 2.5);
        let speech_mult = if DIALOGUE_ACTIVE.load(Ordering::Relaxed) {
            f32::from_bits(CFG_DIALOGUE_COMP_BITS.load(Ordering::Relaxed)).clamp(0.25, 1.0)
        } else {
            1.0f32
        };
        let target_gain = base_gain * speech_mult;
        let mut cur_gain = f32::from_bits(YT_DUCK_CUR.load(Ordering::Relaxed));
        if !cur_gain.is_finite() || cur_gain < 0.0 || cur_gain > 9.0 {
            cur_gain = target_gain;
        }
        let alpha = if target_gain < cur_gain { 0.00010f32 } else { 0.00016f32 };
        for k in 0..MIXER_FRAMES {
            cur_gain += (target_gain - cur_gain) * alpha;
            let at = ((r as usize + k) & (RING_FRAMES - 1)) * 2;
            let in_l = f32::from_bits(YT_RING[at].load(Ordering::Relaxed));
            let in_r = f32::from_bits(YT_RING[at + 1].load(Ordering::Relaxed));
            let lim_l = if in_l.abs() > 0.96 {
                in_l.signum() * (0.96 + 0.08 * ((in_l.abs() - 0.96) / 0.08).tanh())
            } else {
                in_l
            };
            let lim_r = if in_r.abs() > 0.96 {
                in_r.signum() * (0.96 + 0.08 * ((in_r.abs() - 0.96) / 0.08).tanh())
            } else {
                in_r
            };
            let l = lim_l * cur_gain;
            let rr = lim_r * cur_gain;
            blk[k] = l;
            blk[MIXER_FRAMES + k] = rr;
            blk[2 * MIXER_FRAMES + k] = (l + rr) * 0.5;
        }
        YT_DUCK_CUR.store(cur_gain.to_bits(), Ordering::Relaxed);
        r = r.wrapping_add(MIXER_FRAMES as u32);
    } else {
        blk.fill(0.0);
    }
    YT_RING_R.store(r, Ordering::Relaxed);
}

unsafe fn replace_wave_player(wp: usize) {
    let base = IMAGE_BASE.load(Ordering::Relaxed);
    let st_yt = YT_STATION_PTR.load(Ordering::Relaxed);
    if !is_canon_ptr(base) || !is_canon_ptr(st_yt) {
        return;
    }
    let wp_sid = unsafe { std::ptr::read_unaligned((wp + WP_SOUND_ID_OFF) as *const u16) };
    let target = unsafe { std::ptr::read_unaligned((st_yt + ST_SOUND_ID_OFF) as *const u16) };
    if wp_sid == 0xFFFF || target == 0xFFFF || wp_sid != target {
        return;
    }
    let g_out = unsafe { *((base + RVA_G_MIXER_OUT) as *const usize) };
    let g_aud = unsafe { *((base + RVA_G_MIXER_AUDIO) as *const usize) };
    if !is_canon_ptr(g_out) || !is_canon_ptr(g_aud) {
        return;
    }
    let ob = unsafe { *((g_out + 0x28) as *const usize) };
    if !is_canon_ptr(ob) {
        return;
    }
    let tick = unsafe { *((g_aud + 0x1548) as *const u32) };
    YT_LAST_HIT_MS.store(wall_now_ms(), Ordering::Relaxed);

    let cell = YT_BLK.0.get();
    let par = (tick & 1) as usize;
    let old = YT_CLOCK.load(Ordering::Acquire);
    let mut lost = false;
    if old != tick && YT_CLOCK.compare_exchange(old, tick, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
        let prev_tick = YT_TICK_AT.swap(tick, Ordering::Relaxed);
        let prev_n = YT_TICK_N.swap(0, Ordering::Relaxed);
        let gap = tick.wrapping_sub(prev_tick) > 1;
        let wp0 = YT_TICK_WP[0].load(Ordering::Relaxed);
        let wp1 = YT_TICK_WP[1].load(Ordering::Relaxed);
        let h0 = f32::from_bits(YT_TICK_H[0].load(Ordering::Relaxed));
        let h1 = f32::from_bits(YT_TICK_H[1].load(Ordering::Relaxed));
        let solo = YT_SOLO_WP.load(Ordering::Relaxed);
        let mute_next = if !gap
            && prev_n == 2
            && solo != 0
            && wp0 != wp1
            && h0.to_bits() != h1.to_bits()
            && h0.is_finite()
            && h1.is_finite()
            && h0.abs() <= 24.0
            && h1.abs() <= 24.0
        {
            if wp0 == solo { wp0 } else if wp1 == solo { wp1 } else { 0 }
        } else {
            0
        };
        YT_MUTE_WP.store(mute_next, Ordering::Relaxed);
        if gap {
            YT_SOLO_WP.store(0, Ordering::Relaxed);
        } else if prev_n == 1 {
            YT_SOLO_WP.store(wp0, Ordering::Relaxed);
        }
        unsafe { build_pcm_block(&mut (*cell)[par]) };
        YT_READY.store(tick, Ordering::Release);
    } else {
        let mut spins = 0u32;
        while YT_READY.load(Ordering::Acquire) != tick {
            spins += 1;
            if spins > 20_000 {
                lost = true;
                break;
            }
            std::hint::spin_loop();
        }
    }

    let muted = !lost && wp == YT_MUTE_WP.load(Ordering::Relaxed);
    let blk: &[f32; MIXER_FRAMES * 3] = if lost || muted { &SILENT_BLK } else { unsafe { &(*cell)[par] } };
    let h = unsafe { std::ptr::read_unaligned((wp + WP_HEADROOM_OFF) as *const f32) };
    let hg = if h.is_finite() && h.abs() <= 24.0 {
        // Exact GTA VI headroom cancellation (`file_loudness - headroom = -14 LUFS`)
        10.0f32.powf(h / 20.0)
    } else {
        1.0
    };
    let idx = if lost { usize::MAX } else { YT_TICK_N.fetch_add(1, Ordering::Relaxed) as usize };
    if idx < 2 {
        YT_TICK_WP[idx].store(wp, Ordering::Relaxed);
        YT_TICK_H[idx].store(h.to_bits(), Ordering::Relaxed);
    }
    let ch = (unsafe { std::ptr::read_unaligned((wp + WP_CHANNELS_OFF) as *const u16) } as usize).min(8);
    for c in 0..ch {
        let slot = unsafe { std::ptr::read_unaligned((wp + WP_SLOTS_OFF + 2 * c) as *const u16) };
        if slot == 0xFFFF {
            continue;
        }
        let src = if ch == 1 {
            &blk[2 * MIXER_FRAMES..3 * MIXER_FRAMES]
        } else {
            &blk[(c & 1) * MIXER_FRAMES..(c & 1) * MIXER_FRAMES + MIXER_FRAMES]
        };
        let dst = (ob + (slot as usize) * 0x400) as *mut f32;
        for (k, &v) in src.iter().enumerate() {
            unsafe { *dst.add(k) = v * hg };
        }
    }
}

unsafe extern "system" fn hk_wave_player_generate(wp: usize) -> usize {
    YT_WP_INFLIGHT.fetch_add(1, Ordering::SeqCst);
    let base = IMAGE_BASE.load(Ordering::Relaxed);
    let orig: unsafe extern "system" fn(usize) -> usize =
        unsafe { std::mem::transmute(base + RVA_FN_GENERATE_FRAME) };
    let r = unsafe { orig(wp) };
    if (r & 0xFF) != 0 && !SHUTDOWN.load(Ordering::Relaxed) {
        unsafe { replace_wave_player(wp) };
    }
    YT_WP_INFLIGHT.fetch_sub(1, Ordering::SeqCst);
    r
}

unsafe fn install_wave_player_hook(base: usize) -> bool {
    if YT_WP_INSTALLED.load(Ordering::Acquire) {
        return true;
    }
    if !is_readable(base + RVA_VT_WAVE_PLAYER, 8) {
        return false;
    }
    let cur = unsafe { *((base + RVA_VT_WAVE_PLAYER) as *const usize) };
    if cur != base + RVA_FN_GENERATE_FRAME {
        log_line(&format!("[radio] VT_WAVE_PLAYER mismatch ({cur:#x})"));
        return false;
    }
    if !unsafe { write_vtable_slot(base + RVA_VT_WAVE_PLAYER, hk_wave_player_generate as *const () as usize) } {
        return false;
    }
    YT_WP_INSTALLED.store(true, Ordering::Release);
    log_line("[radio] Hooked audWavePlayer::GenerateFrame");
    true
}

// =========================================================================
// 2. STATION NAME (`CText::Get`), WHEEL METADATA, STREAM-KEY & ROW SCAN
// =========================================================================

unsafe extern "C" fn hk_ctext_lookup(hash: u32, flag: u8) -> *const u8 {
    if !SHUTDOWN.load(Ordering::Relaxed) && hash == YT_MUSIC_HASH {
        return YT_NAME_BYTES.as_ptr();
    }
    let orig: unsafe extern "C" fn(u32, u8) -> *const u8 =
        unsafe { std::mem::transmute(ORIG_CTEXT.load(Ordering::Relaxed)) };
    unsafe { orig(hash, flag) }
}

unsafe fn install_ctext_hook(base: usize) -> bool {
    let site = base + RVA_CTEXT_E8_LOOKUP;
    if !is_readable(site, 5) || unsafe { *(site as *const [u8; 5]) } != ORIG_CTEXT_E8 {
        return false;
    }
    ORIG_CTEXT.store(base + RVA_CTEXT_LOOKUP_ORIG, Ordering::Release);
    let cave = alloc_near_2gb_cave(base, site);
    if cave == 0 {
        return false;
    }
    let cb = hk_ctext_lookup as *const () as usize;
    let stub: [u8; 6] = [0xFF, 0x25, 0x0A, 0x00, 0x00, 0x00]; // jmp [rip+0x0A] -> cave+0x10
    unsafe {
        std::ptr::write_bytes(cave as *mut u8, 0xCC, 0x20);
        std::ptr::copy_nonoverlapping(stub.as_ptr(), cave as *mut u8, stub.len());
        *((cave + 0x10) as *mut usize) = cb;
        let _ = FlushInstructionCache(GetCurrentProcess(), cave as *const c_void, 0x40);
    }
    let Some(rel) = rel32_checked(cave, site + 5) else {
        return false;
    };
    let mut patch = [0xE8u8; 5];
    patch[1..5].copy_from_slice(&rel.to_le_bytes());
    unsafe { patch_bytes(base, RVA_CTEXT_E8_LOOKUP, &ORIG_CTEXT_E8, &patch) }
}

#[inline]
unsafe fn is_ours_tuned_for_wheel() -> bool {
    let base = IMAGE_BASE.load(Ordering::Relaxed);
    let st = YT_STATION_PTR.load(Ordering::Relaxed);
    if !is_canon_ptr(base) || !is_canon_ptr(st) {
        return false;
    }
    let g_radio = if is_readable(base + RVA_G_RADIO_AUDIO_ENTITY, 8) {
        unsafe { *((base + RVA_G_RADIO_AUDIO_ENTITY) as *const usize) }
    } else {
        0
    };
    if !is_canon_ptr(g_radio) || !is_readable(g_radio + 0xF60, 0x38) {
        return false;
    }
    let cur_veh = unsafe { *((g_radio + 0xF90) as *const usize) };
    let cur = if is_canon_ptr(cur_veh) {
        unsafe { *((g_radio + 0xF80) as *const usize) }
    } else {
        unsafe { *((g_radio + 0xF60) as *const usize) }
    };
    cur == st
}

#[inline]
unsafe fn is_our_stream(stream: usize) -> bool {
    let st = YT_STATION_PTR.load(Ordering::Acquire);
    if !is_canon_ptr(st) || !is_canon_ptr(stream) || !is_readable(st, 0x120) {
        return false;
    }
    let arr = unsafe { *((st + 0x18) as *const usize) };
    if arr != st + 0x20 {
        return false;
    }
    let cnt = unsafe { *((st + 0x14) as *const u32) } as usize;
    if cnt == 0 || cnt > 32 {
        return false;
    }
    for i in 0..cnt {
        if unsafe { *((arr + i * 8) as *const usize) } == stream {
            return true;
        }
    }
    false
}

unsafe extern "system" fn hk_title_key(handle: usize) -> u32 {
    let orig: unsafe extern "system" fn(usize) -> u32 =
        unsafe { std::mem::transmute(META_ORIG_TITLE.load(Ordering::Relaxed)) };
    let k = unsafe { orig(handle) };
    if !SHUTDOWN.load(Ordering::Relaxed) && unsafe { is_ours_tuned_for_wheel() } {
        META_TITLE_KEY_BASE.wrapping_add(META_SONG_GEN.load(Ordering::Relaxed) % META_NKEYS)
    } else {
        k
    }
}

unsafe extern "system" fn hk_artist_key(handle: usize) -> u32 {
    let orig: unsafe extern "system" fn(usize) -> u32 =
        unsafe { std::mem::transmute(META_ORIG_ARTIST.load(Ordering::Relaxed)) };
    let k = unsafe { orig(handle) };
    if !SHUTDOWN.load(Ordering::Relaxed) && unsafe { is_ours_tuned_for_wheel() } {
        META_ARTIST_KEY_BASE.wrapping_add(META_SONG_GEN.load(Ordering::Relaxed) % META_NKEYS)
    } else {
        k
    }
}

unsafe extern "system" fn hk_text_resolve(ctx: usize, key: u32, flag: usize, out: usize) -> usize {
    if !SHUTDOWN.load(Ordering::Relaxed) {
        if key.wrapping_sub(META_TITLE_KEY_BASE) < META_NKEYS {
            let obj = META_TITLE_OBJ.load(Ordering::Acquire);
            if is_canon_ptr(obj) {
                return obj;
            }
        }
        if key.wrapping_sub(META_ARTIST_KEY_BASE) < META_NKEYS {
            let obj = META_ARTIST_OBJ.load(Ordering::Acquire);
            if is_canon_ptr(obj) {
                return obj;
            }
        }
    }
    let orig: unsafe extern "system" fn(usize, u32, usize, usize) -> usize =
        unsafe { std::mem::transmute(META_ORIG_RESOLVE.load(Ordering::Relaxed)) };
    unsafe { orig(ctx, key, flag, out) }
}

unsafe extern "system" fn hk_world_title_stream(out: *mut u32, stream: usize) {
    let orig: unsafe extern "system" fn(*mut u32, usize) =
        unsafe { std::mem::transmute(STREAM_ORIG_TITLE.load(Ordering::Relaxed)) };
    unsafe { orig(out, stream) };
    if !SHUTDOWN.load(Ordering::Relaxed) && !out.is_null() && unsafe { is_our_stream(stream) } {
        YT_WORLD_WHEEL_OPEN_MS.store(wall_now_ms(), Ordering::Relaxed);
        unsafe { *out = META_TITLE_KEY_BASE.wrapping_add(META_SONG_GEN.load(Ordering::Relaxed) % META_NKEYS) };
    }
}

unsafe extern "system" fn hk_world_artist_stream(out: *mut u32, stream: usize) {
    let orig: unsafe extern "system" fn(*mut u32, usize) =
        unsafe { std::mem::transmute(STREAM_ORIG_ARTIST.load(Ordering::Relaxed)) };
    unsafe { orig(out, stream) };
    if !SHUTDOWN.load(Ordering::Relaxed) && !out.is_null() && unsafe { is_our_stream(stream) } {
        unsafe { *out = META_ARTIST_KEY_BASE.wrapping_add(META_SONG_GEN.load(Ordering::Relaxed) % META_NKEYS) };
    }
}

fn update_wheel_metadata(title: &str, artist: &str) {
    let tbuf = META_TITLE_BUF.load(Ordering::Acquire);
    let abuf = META_ARTIST_BUF.load(Ordering::Acquire);
    if !is_canon_ptr(tbuf) || !is_canon_ptr(abuf) {
        return;
    }
    let write_cstr = |dst: usize, s: &str| {
        let mut n = s.len().min(190);
        while n > 0 && !s.is_char_boundary(n) {
            n -= 1;
        }
        let b = s.as_bytes();
        unsafe {
            std::ptr::copy_nonoverlapping(b.as_ptr(), dst as *mut u8, n);
            std::ptr::write_bytes((dst + n) as *mut u8, 0, 192 - n);
        }
    };
    write_cstr(tbuf, title);
    write_cstr(abuf, artist);
    META_SONG_GEN.fetch_add(1, Ordering::Release);
}

unsafe fn install_detour_in_cave(
    base: usize,
    cave: usize,
    off_stub: usize,
    off_tramp: usize,
    off_slot: usize,
    rva: usize,
    prologue: &[u8],
    cb: usize,
    orig_out: &AtomicUsize,
) -> bool {
    let site = base + rva;
    if !is_readable(site, prologue.len())
        || unsafe { std::slice::from_raw_parts(site as *const u8, prologue.len()) } != prologue
    {
        return false;
    }
    let cont = site + prologue.len();
    let tr = cave + off_tramp;
    let st = cave + off_stub;
    let slot_cb = cave + off_slot;
    let slot_cont = cave + off_slot + 8;
    unsafe {
        *(slot_cb as *mut usize) = cb;
        *(slot_cont as *mut usize) = cont;
        std::ptr::copy_nonoverlapping(prologue.as_ptr(), tr as *mut u8, prologue.len());
        let j_tr = tr + prologue.len();
        *(j_tr as *mut u8) = 0xFF;
        *((j_tr + 1) as *mut u8) = 0x25;
        let d_cont = (slot_cont as i64 - (j_tr + 6) as i64) as i32;
        std::ptr::write_unaligned((j_tr + 2) as *mut i32, d_cont);

        *(st as *mut u8) = 0xFF;
        *((st + 1) as *mut u8) = 0x25;
        let d_cb = (slot_cb as i64 - (st + 6) as i64) as i32;
        std::ptr::write_unaligned((st + 2) as *mut i32, d_cb);
        let _ = FlushInstructionCache(GetCurrentProcess(), cave as *const c_void, 0x400);
    }
    let Some(rel) = rel32_checked(st, site + 5) else {
        return false;
    };
    orig_out.store(tr, Ordering::SeqCst);
    let mut patch = vec![0x90u8; prologue.len()];
    patch[0] = 0xE9;
    patch[1..5].copy_from_slice(&rel.to_le_bytes());
    unsafe { patch_bytes(base, rva, prologue, &patch) }
}

unsafe fn install_metadata_hooks(base: usize) -> bool {
    let vt_addr = base + RVA_VT_TEXT_OBJ;
    if !is_readable(vt_addr, 8) || unsafe { *(vt_addr as *const usize) } != base + RVA_VT_TEXT_FIRST {
        return false;
    }
    let cave = alloc_near_2gb_cave(base, base + RVA_FN_TITLE_KEY);
    if cave == 0 {
        return false;
    }
    unsafe {
        std::ptr::write_bytes(cave as *mut u8, 0, 0x1000);
        *((cave + 0x040) as *mut usize) = vt_addr;
        *((cave + 0x048) as *mut usize) = cave + 0x300;
        *((cave + 0x050) as *mut usize) = vt_addr;
        *((cave + 0x058) as *mut usize) = cave + 0x400;
    }
    META_TITLE_OBJ.store(cave + 0x040, Ordering::SeqCst);
    META_ARTIST_OBJ.store(cave + 0x050, Ordering::SeqCst);
    META_TITLE_BUF.store(cave + 0x300, Ordering::SeqCst);
    META_ARTIST_BUF.store(cave + 0x400, Ordering::SeqCst);
    update_wheel_metadata("YT MUSIC", "YouTube Music");

    let ok0 = unsafe {
        install_detour_in_cave(base, cave, 0x080, 0x0A0, 0x008, RVA_FN_TITLE_KEY, &PRO_KEY5, hk_title_key as *const () as usize, &META_ORIG_TITLE)
    };
    let ok1 = unsafe {
        install_detour_in_cave(base, cave, 0x0E0, 0x100, 0x018, RVA_FN_ARTIST_KEY, &PRO_KEY5, hk_artist_key as *const () as usize, &META_ORIG_ARTIST)
    };
    let ok2 = unsafe {
        install_detour_in_cave(base, cave, 0x140, 0x160, 0x028, RVA_FN_TEXT_RESOLVE, &PRO_RESOLVE6, hk_text_resolve as *const () as usize, &META_ORIG_RESOLVE)
    };
    let ok3 = unsafe {
        install_detour_in_cave(base, cave, 0x1A0, 0x1C0, 0x200, RVA_FN_TITLE_STREAM_KEY, &PRO_STREAM_KEY6, hk_world_title_stream as *const () as usize, &STREAM_ORIG_TITLE)
    };
    let ok4 = unsafe {
        install_detour_in_cave(base, cave, 0x220, 0x240, 0x210, RVA_FN_ARTIST_STREAM_KEY, &PRO_STREAM_KEY6, hk_world_artist_stream as *const () as usize, &STREAM_ORIG_ARTIST)
    };
    log_line(&format!("[radio] Metadata hooks: title={ok0} artist={ok1} resolve={ok2} world_title={ok3} world_artist={ok4}"));
    ok0 && ok1 && ok2
}

unsafe extern "system" fn hk_row_scan(rows: usize, count: u16, hash: u32, out: usize) {
    let n = count as usize;
    let mut e = rows;
    let mut vcrr_f10: Option<u32> = None;
    if is_canon_ptr(rows) {
        for _ in 0..n {
            let rh = unsafe { std::ptr::read_unaligned(e as *const u32) };
            if rh == VCRR_TEMPLATE_HASH {
                vcrr_f10 = Some(unsafe { std::ptr::read_unaligned((e + 0x10) as *const u32) });
            }
            if rh == hash {
                unsafe {
                    std::ptr::write_unaligned(out as *mut u32, rh);
                    std::ptr::write_unaligned((out + 4) as *mut u32, std::ptr::read_unaligned((e + 4) as *const u32));
                    std::ptr::write_unaligned((out + 8) as *mut u64, std::ptr::read_unaligned((e + 8) as *const u64));
                    std::ptr::write_unaligned((out + 0x10) as *mut u32, std::ptr::read_unaligned((e + 0x10) as *const u32));
                }
                return;
            }
            e += 0x18;
        }
    }
    if let Some(v) = vcrr_f10 {
        ROW_TPL_F10.store(v, Ordering::Relaxed);
    }
    if !SHUTDOWN.load(Ordering::Relaxed) && hash == YT_MUSIC_HASH {
        let f10 = vcrr_f10.unwrap_or_else(|| {
            let c = ROW_TPL_F10.load(Ordering::Relaxed);
            if c == u32::MAX { 0 } else { c }
        });
        unsafe {
            std::ptr::write_unaligned(out as *mut u32, YT_MUSIC_HASH);
            std::ptr::write_unaligned((out + 4) as *mut u32, YT_MUSIC_HASH);
            std::ptr::write_unaligned((out + 8) as *mut u64, YT_MUSIC_ICON_KEY);
            std::ptr::write_unaligned((out + 0x10) as *mut u32, f10);
        }
        return;
    }
    unsafe { std::ptr::write_unaligned((out + 4) as *mut u32, ROW_SCAN_NO_TEXT) };
}

unsafe fn install_row_scan_hook(base: usize) -> bool {
    let site = base + RVA_FN_ROW_SCAN;
    if !is_readable(site, 57) || unsafe { std::slice::from_raw_parts(site as *const u8, 57) } != ROW_SCAN_ORIG_57 {
        return false;
    }
    let cave = alloc_near_2gb_cave(base, site);
    if cave == 0 {
        return false;
    }
    unsafe {
        std::ptr::write_bytes(cave as *mut u8, 0, 0x100);
        *((cave + 0x10) as *mut usize) = hk_row_scan as *const () as usize;
        *(cave as *mut u8) = 0xFF;
        *((cave + 1) as *mut u8) = 0x25;
        std::ptr::write_unaligned((cave + 2) as *mut i32, 0x0A);
        let _ = FlushInstructionCache(GetCurrentProcess(), cave as *const c_void, 0x40);
    }
    let Some(rel) = rel32_checked(cave, site + 5) else {
        return false;
    };
    let mut patch = [0xE9u8; 5];
    patch[1..5].copy_from_slice(&rel.to_le_bytes());
    let ok = unsafe { patch_bytes(base, RVA_FN_ROW_SCAN, &ROW_SCAN_ORIG_57[..5], &patch) };
    if ok {
        log_line("[radio] Hooked FN_ROW_SCAN (0x02462970)");
    }
    ok
}

// =========================================================================
// 3. OPTIONAL IN-CAR DANCE GROOVE HOOKS
// =========================================================================

unsafe fn dance_fake_or(st: usize, real_stream: usize) -> usize {
    let page = DANCE_CAVE.load(Ordering::Acquire);
    let ours = YT_STATION_PTR.load(Ordering::Acquire);
    if page == 0 || ours == 0 || st != ours || SHUTDOWN.load(Ordering::Relaxed) || !CFG_DANCE_GROOVE.load(Ordering::Relaxed) {
        return real_stream;
    }
    let t_sec = ((wall_now_ms() % 3_600_000) as f64) * 0.001 + 1.0;
    unsafe {
        std::ptr::write_unaligned((page + 0x78) as *mut u64, st as u64);
        std::ptr::write_unaligned((page + 0x3E0) as *mut f64, t_sec);
    }
    page
}

unsafe extern "win64" fn hk_dance_stream_for(global: usize, query: usize) -> usize {
    let base = IMAGE_BASE.load(Ordering::Acquire);
    if !is_canon_ptr(base) {
        return 0;
    }
    let station_for: unsafe extern "win64" fn(usize, usize) -> usize =
        unsafe { std::mem::transmute(base + RVA_FN_DANCE_STATION_FOR) };
    let st = unsafe { station_for(global, query) };
    if st == 0 {
        return 0;
    }
    let station_stream: unsafe extern "win64" fn(usize) -> usize =
        unsafe { std::mem::transmute(base + RVA_FN_DANCE_STATION_STREAM) };
    unsafe { dance_fake_or(st, station_stream(st)) }
}

unsafe extern "win64" fn hk_dance_station_stream(st: usize) -> usize {
    let base = IMAGE_BASE.load(Ordering::Acquire);
    if !is_canon_ptr(base) || st == 0 {
        return 0;
    }
    let orig: unsafe extern "win64" fn(usize) -> usize =
        unsafe { std::mem::transmute(base + RVA_FN_DANCE_STATION_STREAM) };
    unsafe { dance_fake_or(st, orig(st)) }
}

unsafe fn install_dance_hooks(base: usize) -> usize {
    if !CFG_DANCE_GROOVE.load(Ordering::Relaxed) {
        return 0;
    }
    let page = alloc_near_2gb_cave(base, base + DANCE_SITES[0]);
    if page == 0 {
        return 0;
    }
    unsafe {
        std::ptr::write_bytes(page as *mut u8, 0, 0x800);
        std::ptr::write_unaligned(page as *mut u64, (page + 0x400) as u64);
        std::ptr::write_unaligned((page + 0x54) as *mut u32, 5);
        std::ptr::write_unaligned((page + 0xA8) as *mut u32, 1);
        std::ptr::write_unaligned((page + 0xAC) as *mut u32, 1);
        std::ptr::write_unaligned((page + 0xB0) as *mut u64, (page + 0x3A0) as u64);
        std::ptr::write_unaligned((page + 0xC0) as *mut u64, (page + 0x3C0) as u64);
        std::ptr::write_unaligned((page + 0xC8) as *mut u32, 1);
        std::ptr::write_unaligned((page + 0xCC) as *mut u32, 1);
        std::ptr::write_unaligned((page + 0xD0) as *mut u64, (page + 0x3C0) as u64);
        std::ptr::write_unaligned((page + 0x2F0) as *mut u64, (page + 0x380) as u64);
        std::ptr::write_unaligned((page + 0x360) as *mut f32, 118.0);
        std::ptr::write_unaligned((page + 0x36C) as *mut u32, 4);
        std::ptr::write_unaligned((page + 0x380 + 0x18) as *mut u32, 0x0D);
        std::ptr::write_unaligned((page + 0x3A0 + 4) as *mut u32, 0x7FFF_FFFF);
        std::ptr::write_unaligned((page + 0x3A0 + 8) as *mut u32, 3);
        std::ptr::write_unaligned((page + 0x3C0 + 4) as *mut u32, 4);
        std::ptr::write_unaligned((page + 0x3E0) as *mut f64, 1.0);

        std::ptr::copy_nonoverlapping([0x31u8, 0xC0, 0xC3].as_ptr(), (page + 0x600) as *mut u8, 3);
        let disp_t = ((page + 0x3E0) as i64 - (page + 0x610 + 8) as i64) as i32;
        let mut tf = [0xF2u8, 0x0F, 0x10, 0x05, 0, 0, 0, 0, 0xC3];
        tf[4..8].copy_from_slice(&disp_t.to_le_bytes());
        std::ptr::copy_nonoverlapping(tf.as_ptr(), (page + 0x610) as *mut u8, tf.len());
        for i in 0..64usize {
            let fn_addr = page + if i == 0x88 / 8 { 0x610 } else { 0x600 };
            std::ptr::write_unaligned((page + 0x400 + i * 8) as *mut u64, fn_addr as u64);
        }

        *((page + 0x708) as *mut usize) = hk_dance_stream_for as *const () as usize;
        *((page + 0x710) as *mut usize) = hk_dance_station_stream as *const () as usize;
        for (th, slot) in [(0x620usize, 0x708usize), (0x660usize, 0x710usize)] {
            *((page + th) as *mut u8) = 0xFF;
            *((page + th + 1) as *mut u8) = 0x25;
            let disp = ((page + slot) as i64 - (page + th + 6) as i64) as i32;
            std::ptr::write_unaligned((page + th + 2) as *mut i32, disp);
        }
        let _ = FlushInstructionCache(GetCurrentProcess(), page as *const c_void, 0x800);
    }
    DANCE_CAVE.store(page, Ordering::Release);

    let mut patched = 0usize;
    for &rva in &DANCE_SITES {
        let s = base + rva;
        let Some(expect_rel) = rel32_checked(base + RVA_FN_DANCE_STREAM_FOR, s + 5) else { continue };
        let Some(new_rel) = rel32_checked(page + 0x620, s + 5) else { continue };
        let mut exp = [0xE8u8; 5];
        exp[1..5].copy_from_slice(&expect_rel.to_le_bytes());
        let mut rep = [0xE8u8; 5];
        rep[1..5].copy_from_slice(&new_rel.to_le_bytes());
        if unsafe { patch_bytes(base, rva, &exp, &rep) } {
            patched += 1;
        }
    }
    for &rva in &DANCE_DIRECT {
        let s = base + rva;
        let Some(expect_rel) = rel32_checked(base + RVA_FN_DANCE_STATION_STREAM, s + 5) else { continue };
        let Some(new_rel) = rel32_checked(page + 0x660, s + 5) else { continue };
        let mut exp = [0xE8u8; 5];
        exp[1..5].copy_from_slice(&expect_rel.to_le_bytes());
        let mut rep = [0xE8u8; 5];
        rep[1..5].copy_from_slice(&new_rel.to_le_bytes());
        if unsafe { patch_bytes(base, rva, &exp, &rep) } {
            patched += 1;
        }
    }
    log_line(&format!("[radio] Installed dance groove hooks ({patched}/12)"));
    patched
}

// =========================================================================
// 3B. SEAMLESS QoL RADIO CONTINUITY (CAR -> EARBUDS & ENTER-VEHICLE RETUNE)
// =========================================================================

unsafe fn get_earbuds_emitter(base: usize, g_radio: usize) -> usize {
    if !is_canon_ptr(base) || !is_canon_ptr(g_radio) || !is_readable(g_radio + 0xFA0, 16) {
        return 0;
    }
    let cap = unsafe { *((g_radio + 0xFA0) as *const u32) };
    let tbl = unsafe { *((g_radio + 0xFA8) as *const usize) };
    if cap == 0 || !is_canon_ptr(tbl) {
        return 0;
    }
    let f: unsafe extern "C" fn(u32, usize) -> usize =
        unsafe { std::mem::transmute(base + RVA_GET_EARBUDS_EMITTER) };
    let em = unsafe { f(cap, tbl) };
    if is_canon_ptr(em) && is_readable(em, 0x408) { em } else { 0 }
}

#[repr(C, align(16))]
struct AlignedRadioReq([u8; 0x40]);

unsafe fn power_off_emitter(base: usize, emitter: usize) {
    if !is_canon_ptr(base) || !is_canon_ptr(emitter) {
        return;
    }
    let req_init: unsafe extern "C" fn(*mut u8) -> *mut u8 =
        unsafe { std::mem::transmute(base + RVA_RADIO_REQ_INIT) };
    let apply_req: unsafe extern "C" fn(usize, *const u8) -> u8 =
        unsafe { std::mem::transmute(base + RVA_APPLY_RADIO_REQ) };
    let mut req = AlignedRadioReq([0u8; 0x40]);
    unsafe {
        let p = req.0.as_mut_ptr();
        req_init(p);
        *(p.add(0x00) as *mut usize) = 0;
        *(p.add(0x20) as *mut u32) = 0; // power OFF
        *(p.add(0x24) as *mut u32) = 0; // enabled OFF
        *(p.add(0x28) as *mut u32) = 4; // User priority
        *p.add(0x38) |= 0x40;           // immediate/force
        let _ = apply_req(emitter, p);
    }
}

unsafe fn tune_emitter_to_station(base: usize, emitter: usize, station_ptr: usize) {
    if !is_canon_ptr(base) || !is_canon_ptr(emitter) || !is_canon_ptr(station_ptr) {
        return;
    }
    let req_init: unsafe extern "C" fn(*mut u8) -> *mut u8 =
        unsafe { std::mem::transmute(base + RVA_RADIO_REQ_INIT) };
    let apply_req: unsafe extern "C" fn(usize, *const u8) -> u8 =
        unsafe { std::mem::transmute(base + RVA_APPLY_RADIO_REQ) };
    let mut req = AlignedRadioReq([0u8; 0x40]);
    unsafe {
        let p = req.0.as_mut_ptr();
        req_init(p);
        *(p.add(0x00) as *mut usize) = station_ptr;
        *(p.add(0x20) as *mut u32) = 1; // power ON
        *(p.add(0x24) as *mut u32) = 1; // enabled ON
        *(p.add(0x28) as *mut u32) = 4; // User priority
        *p.add(0x38) |= 0x40;           // immediate/force
        let _ = apply_req(emitter, p);
    }
}

unsafe extern "win64" fn hk_qol_update_personal_emitters(g_radio: usize) {
    let base = IMAGE_BASE.load(Ordering::Acquire);
    if is_canon_ptr(base) {
        let orig: unsafe extern "win64" fn(usize) =
            unsafe { std::mem::transmute(base + RVA_QOL_E8_ORIG) };
        unsafe { orig(g_radio) };
    }
    if SHUTDOWN.load(Ordering::Relaxed) || !is_canon_ptr(base) || !is_canon_ptr(g_radio) || is_game_paused(base) {
        return;
    }
    let yt_station = YT_STATION_PTR.load(Ordering::Acquire);
    if !is_canon_ptr(yt_station) || !is_readable(g_radio + 0xF90, 8) {
        return;
    }

    let now = wall_now_ms();
    let cur_veh = unsafe { *((g_radio + 0xF90) as *const usize) };
    let prev_veh = QOL_PREV_VEH.swap(cur_veh, Ordering::AcqRel);

    // Only counter-lift GTA VI's -11 dB car-dialogue submix duck while actually in a vehicle;
    // on foot / Earbuds (e.g. shops), ambient clerk/NPC conversations do NOT duck Earbuds,
    // so boosting by +5 dB on `IS_ANY_CONVERSATION_PLAYING` caused volume pumping!
    let is_conv_fn: unsafe extern "C" fn(u8) -> u8 =
        unsafe { std::mem::transmute(base + RVA_IS_ANY_CONVERSATION_PLAYING) };
    DIALOGUE_ACTIVE.store(is_canon_ptr(cur_veh) && unsafe { is_conv_fn(0) } != 0, Ordering::Relaxed);

    let (mut veh_emitter, mut veh_on, mut veh_is_yt) = if is_canon_ptr(cur_veh) {
        let get_em: unsafe extern "C" fn(usize) -> usize =
            unsafe { std::mem::transmute(base + RVA_GET_VEH_RADIO_EMITTER) };
        let em = unsafe { get_em(cur_veh) };
        if is_canon_ptr(em)
            && is_readable(em, 0x3F0)
            && unsafe { *((em + 0x3E8) as *const usize) } == cur_veh
        {
            let on = unsafe { *((em + 0x3D7) as *const u8) } != 0;
            let st = unsafe { *((em + 0x1C0) as *const usize) };
            (em, on, on && st == yt_station)
        } else {
            (0, false, false)
        }
    } else {
        (0, false, false)
    };

    let eb_em = unsafe { get_earbuds_emitter(base, g_radio) };
    let (eb_equipped, eb_ready, mut eb_on, mut eb_is_yt) = if eb_em != 0 {
        let blk_equip = unsafe { *((eb_em + 0x3F4) as *const u32) };
        let blk_ped = unsafe { *((eb_em + 0x3F8) as *const u32) };
        let blk_glob = unsafe { *((eb_em + 0x400) as *const u32) };
        let on = unsafe { *((eb_em + 0x3D7) as *const u8) } != 0;
        let st = unsafe { *((eb_em + 0x1C0) as *const usize) };
        let eq = blk_equip == 0xFFFF_FFFF;
        let rdy = eq && blk_ped == 0xFFFF_FFFF && blk_glob == 0xFFFF_FFFF;
        (eq, rdy, on, on && st == yt_station)
    } else {
        (false, false, false, false)
    };

    // Self-heal: never leave unequipped Earbuds force-powered ON onto YT MUSIC
    if eb_em != 0 && !eb_equipped && eb_is_yt {
        unsafe { power_off_emitter(base, eb_em) };
        eb_on = false;
        eb_is_yt = false;
        log_line(&format!("[radio] Powered OFF unequipped Earbuds emitter={eb_em:#x}"));
    }

    if YT_JUMP_REQ.swap(false, Ordering::AcqRel) {
        let target_em = if is_canon_ptr(veh_emitter) {
            veh_emitter
        } else if is_canon_ptr(eb_em) && eb_equipped {
            eb_em
        } else {
            0
        };
        let was_off = is_canon_ptr(target_em)
            && is_readable(target_em + 0x3D7, 1)
            && unsafe { *((target_em + 0x3D7) as *const u8) } == 0;
        if was_off {
            // Radio is currently OFF: `SetFocusImpl` moves the wheel cursor but does NOT power
            // on a muted emitter, so explicitly power ON onto YT MUSIC first!
            unsafe { tune_emitter_to_station(base, target_em, yt_station) };
            log_line(&format!("[radio] Quick-tune powered ON off radio -> target={target_em:#x}"));
        }
        let jumped = unsafe { prompts::jump_radio_wheel_to_yt(base, YT_MUSIC_HASH, YT_MUSIC_ICON_KEY) };
        if was_off || !jumped {
            if is_canon_ptr(target_em) {
                let still_off = is_readable(target_em + 0x3D7, 1)
                    && unsafe { *((target_em + 0x3D7) as *const u8) } == 0;
                let cur_st = if is_readable(target_em + 0x1C0, 8) {
                    unsafe { *((target_em + 0x1C0) as *const usize) }
                } else {
                    0
                };
                if still_off || cur_st != yt_station {
                    unsafe { tune_emitter_to_station(base, target_em, yt_station) };
                }
                if target_em == veh_emitter {
                    veh_on = true;
                    veh_is_yt = true;
                } else if target_em == eb_em {
                    eb_on = true;
                    eb_is_yt = true;
                }
            }
        }
    }
    let _ = &mut veh_emitter;
    let prev_eb_eq = QOL_PREV_EB_EQUIPPED.swap(eb_equipped, Ordering::AcqRel);
    YT_EARBUDS_TUNED.store(eb_is_yt, Ordering::Relaxed);

    // 1. Record active YT MUSIC playback BEFORE evaluating transitions
    if is_canon_ptr(cur_veh) && veh_is_yt {
        QOL_LAST_YT_VEH_MS.store(now, Ordering::Relaxed);
        QOL_VEH_OFF_SINCE_MS.store(0, Ordering::Relaxed);
    }
    let _prev_eb_yt = QOL_PREV_EB_YT.swap(eb_is_yt, Ordering::AcqRel);
    if eb_is_yt {
        QOL_LAST_YT_EB_MS.store(now, Ordering::Relaxed);
        QOL_EB_OFF_SINCE_MS.store(0, Ordering::Relaxed);
    }

    // 2. Detect transitions (BEFORE manual tune-away clears can wipe LAST_YT timestamps)
    // 2a. Car -> Earbuds handoff on vehicle exit
    if is_canon_ptr(prev_veh) && !is_canon_ptr(cur_veh) {
        QOL_PEND_VEH.store(0, Ordering::Relaxed);
        if CFG_CAR_TO_EARBUDS.load(Ordering::Relaxed) && !eb_is_yt {
            let last_v = QOL_LAST_YT_VEH_MS.load(Ordering::Relaxed);
            if last_v != 0 && now.saturating_sub(last_v) <= 3_500 {
                QOL_PEND_EB_UNTIL_MS.store(now + 4_500, Ordering::Relaxed);
                QOL_PEND_EB_NEXT_TRY_MS.store(now, Ordering::Relaxed);
                QOL_PEND_EB_TRIES.store(0, Ordering::Relaxed);
                QOL_PEND_EB_YT_HITS.store(0, Ordering::Relaxed);
            }
        }
    }

    // 2b. Delayed Earbuds equip on foot -> hand off recent YT MUSIC from car/earbuds
    if !is_canon_ptr(cur_veh) && !prev_eb_eq && eb_equipped && CFG_CAR_TO_EARBUDS.load(Ordering::Relaxed) && !eb_is_yt {
        let win_secs = (CFG_AUTO_RESUME_SECS.load(Ordering::Relaxed) as u64).max(120);
        let last_yt = QOL_LAST_YT_VEH_MS
            .load(Ordering::Relaxed)
            .max(QOL_LAST_YT_EB_MS.load(Ordering::Relaxed));
        if last_yt != 0 && now.saturating_sub(last_yt) <= win_secs * 1000 {
            QOL_PEND_EB_UNTIL_MS.store(now + 4_500, Ordering::Relaxed);
            QOL_PEND_EB_NEXT_TRY_MS.store(now, Ordering::Relaxed);
            QOL_PEND_EB_TRIES.store(0, Ordering::Relaxed);
            QOL_PEND_EB_YT_HITS.store(0, Ordering::Relaxed);
        }
    }

    // 2c. Auto-resume on entering a vehicle within auto_resume_secs
    if is_canon_ptr(cur_veh) && cur_veh != prev_veh {
        QOL_PEND_EB_UNTIL_MS.store(0, Ordering::Relaxed);
        QOL_PEND_EB_YT_HITS.store(0, Ordering::Relaxed);
        let win_secs = CFG_AUTO_RESUME_SECS.load(Ordering::Relaxed) as u64;
        if win_secs > 0 && !veh_is_yt {
            let last_yt = QOL_LAST_YT_VEH_MS
                .load(Ordering::Relaxed)
                .max(QOL_LAST_YT_EB_MS.load(Ordering::Relaxed));
            if last_yt != 0 && now.saturating_sub(last_yt) <= win_secs * 1000 {
                QOL_PEND_VEH.store(cur_veh, Ordering::Relaxed);
                QOL_PEND_VEH_UNTIL_MS.store(now + 12_000, Ordering::Relaxed);
                QOL_PEND_VEH_NEXT_TRY_MS.store(now + 250, Ordering::Relaxed);
                QOL_PEND_VEH_TRIES.store(0, Ordering::Relaxed);
            }
        }
    }

    // 3. Respect explicit manual tune-away / turn-off (only when no handoff is pending)
    if is_canon_ptr(cur_veh) {
        if !veh_is_yt && cur_veh == prev_veh && is_canon_ptr(veh_emitter) {
            let pending_this = QOL_PEND_VEH.load(Ordering::Relaxed) == cur_veh
                && now < QOL_PEND_VEH_UNTIL_MS.load(Ordering::Relaxed);
            if !pending_this {
                if veh_on {
                    QOL_LAST_YT_VEH_MS.store(0, Ordering::Relaxed);
                    QOL_LAST_YT_EB_MS.store(0, Ordering::Relaxed);
                    QOL_VEH_OFF_SINCE_MS.store(0, Ordering::Relaxed);
                } else {
                    let off_since = QOL_VEH_OFF_SINCE_MS.load(Ordering::Relaxed);
                    if off_since == 0 {
                        QOL_VEH_OFF_SINCE_MS.store(now, Ordering::Relaxed);
                    } else if now.saturating_sub(off_since) >= 2_200 {
                        QOL_LAST_YT_VEH_MS.store(0, Ordering::Relaxed);
                        QOL_LAST_YT_EB_MS.store(0, Ordering::Relaxed);
                    }
                }
            }
        }
        QOL_EB_OFF_SINCE_MS.store(0, Ordering::Relaxed);
    } else {
        QOL_VEH_OFF_SINCE_MS.store(0, Ordering::Relaxed);
        let eb_pending = {
            let u = QOL_PEND_EB_UNTIL_MS.load(Ordering::Relaxed);
            u != 0 && now < u
        };
        if !eb_is_yt && !eb_pending && eb_equipped {
            if eb_on {
                QOL_LAST_YT_EB_MS.store(0, Ordering::Relaxed);
                QOL_LAST_YT_VEH_MS.store(0, Ordering::Relaxed);
                QOL_EB_OFF_SINCE_MS.store(0, Ordering::Relaxed);
            } else if eb_ready && QOL_LAST_YT_EB_MS.load(Ordering::Relaxed) != 0 {
                let off_since = QOL_EB_OFF_SINCE_MS.load(Ordering::Relaxed);
                if off_since == 0 {
                    QOL_EB_OFF_SINCE_MS.store(now, Ordering::Relaxed);
                } else if now.saturating_sub(off_since) >= 4_500 {
                    QOL_LAST_YT_EB_MS.store(0, Ordering::Relaxed);
                    QOL_LAST_YT_VEH_MS.store(0, Ordering::Relaxed);
                    QOL_EB_OFF_SINCE_MS.store(0, Ordering::Relaxed);
                }
            } else {
                QOL_EB_OFF_SINCE_MS.store(0, Ordering::Relaxed);
            }
        } else if !eb_equipped {
            QOL_EB_OFF_SINCE_MS.store(0, Ordering::Relaxed);
        }
    }

    // 4. Execute pending Car -> Earbuds handoff
    let eb_until = QOL_PEND_EB_UNTIL_MS.load(Ordering::Relaxed);
    if eb_until != 0 {
        let eb_confirmed = if !is_canon_ptr(cur_veh) && eb_equipped && eb_is_yt {
            let hits = QOL_PEND_EB_YT_HITS.fetch_add(1, Ordering::Relaxed) + 1;
            hits >= 3
        } else {
            QOL_PEND_EB_YT_HITS.store(0, Ordering::Relaxed);
            false
        };
        if is_canon_ptr(cur_veh) || now >= eb_until || eb_confirmed {
            if eb_confirmed {
                log_line("[radio] QoL Car -> Earbuds handoff active");
            }
            QOL_PEND_EB_UNTIL_MS.store(0, Ordering::Relaxed);
            QOL_PEND_EB_YT_HITS.store(0, Ordering::Relaxed);
        } else if !eb_is_yt && eb_ready && now >= QOL_PEND_EB_NEXT_TRY_MS.load(Ordering::Relaxed) {
            let tries = QOL_PEND_EB_TRIES.fetch_add(1, Ordering::Relaxed);
            if tries < 6 {
                unsafe { tune_emitter_to_station(base, eb_em, yt_station) };
                QOL_PEND_EB_NEXT_TRY_MS.store(now + 300, Ordering::Relaxed);
            } else {
                QOL_PEND_EB_UNTIL_MS.store(0, Ordering::Relaxed);
                QOL_PEND_EB_YT_HITS.store(0, Ordering::Relaxed);
            }
        }
    }

    // 5. Execute pending Enter-Vehicle auto-retune
    let pend_v = QOL_PEND_VEH.load(Ordering::Relaxed);
    if pend_v != 0 {
        let v_until = QOL_PEND_VEH_UNTIL_MS.load(Ordering::Relaxed);
        if cur_veh != pend_v || now >= v_until || veh_is_yt {
            if veh_is_yt && cur_veh == pend_v {
                log_line(&format!("[radio] QoL auto-retuned vehicle={cur_veh:#x} to YT MUSIC"));
            }
            QOL_PEND_VEH.store(0, Ordering::Relaxed);
        } else if is_canon_ptr(veh_emitter) && now >= QOL_PEND_VEH_NEXT_TRY_MS.load(Ordering::Relaxed) {
            let tries = if veh_on {
                QOL_PEND_VEH_TRIES.fetch_add(1, Ordering::Relaxed)
            } else {
                QOL_PEND_VEH_TRIES.load(Ordering::Relaxed)
            };
            if tries < 8 {
                unsafe { tune_emitter_to_station(base, veh_emitter, yt_station) };
                QOL_PEND_VEH_NEXT_TRY_MS.store(now + 400, Ordering::Relaxed);
            } else {
                QOL_PEND_VEH.store(0, Ordering::Relaxed);
            }
        }
    }
}

unsafe fn install_qol_hook(base: usize) -> bool {
    let site = base + RVA_QOL_E8_SITE;
    if !is_readable(site, 5) || unsafe { std::slice::from_raw_parts(site as *const u8, 5) } != ORIG_QOL_E8 {
        return false;
    }
    let cave = alloc_near_2gb_cave(base, site);
    if cave == 0 {
        return false;
    }
    unsafe {
        std::ptr::write_bytes(cave as *mut u8, 0, 0x40);
        *((cave + 0x10) as *mut usize) = hk_qol_update_personal_emitters as *const () as usize;
        *(cave as *mut u8) = 0xFF;
        *((cave + 1) as *mut u8) = 0x25;
        std::ptr::write_unaligned((cave + 2) as *mut i32, 0x0A);
        let _ = FlushInstructionCache(GetCurrentProcess(), cave as *const c_void, 0x40);
    }
    let Some(rel) = rel32_checked(cave, site + 5) else {
        return false;
    };
    let mut patch = [0xE8u8; 5];
    patch[1..5].copy_from_slice(&rel.to_le_bytes());
    let ok = unsafe { patch_bytes(base, RVA_QOL_E8_SITE, &ORIG_QOL_E8, &patch) };
    if ok {
        log_line("[radio] Hooked audRadioAudioEntity::UpdatePersonalEmitters (0x00BF117B) for QoL continuity");
    }
    ok
}

// =========================================================================
// 4. STATION INJECTION INTO `g_RadioAudioEntity`
// =========================================================================

/// Strips VCRR's DJ / station-ID / commercial / news refs from the cloned station's
/// `RadioStationSettings` asset (`+0x14..alen`), matching `c4k3ss/GTA-VI-Spotify-Radio`
/// so vanilla radio hosts never bleed in mid-song while keeping the carrier stream intact.
unsafe fn sanitize_cloned_station_asset(st: usize) {
    if !is_canon_ptr(st) || !is_readable(st + 0x360, 8) {
        return;
    }
    let asset = unsafe { *((st + 0x360) as *const usize) };
    if !is_canon_ptr(asset) || !is_writable(asset, ST_ASSET_MAX) {
        return;
    }
    let a = unsafe { std::slice::from_raw_parts_mut(asset as *mut u8, ST_ASSET_MAX) };
    let mut alen = ST_ASSET_MAX;
    for k in 12..ST_ASSET_MAX - 5 {
        if a[k] == 0x10 && a[k + 2] == 0xA0 && a[k + 3] == 0xAA && a[k + 4] == 0xAA {
            alen = k;
            break;
        }
    }
    for x in &mut a[alen..] {
        *x = 0;
    }
    if alen > 0x48 {
        unsafe { std::ptr::write_unaligned((asset + 0x3C) as *mut u32, 0) };
        a[0x40..alen].fill(0);
    }
    unsafe {
        std::ptr::write_unaligned((asset + 0x38) as *mut u32, 0);
        std::ptr::write_unaligned((asset + 0x14) as *mut u32, 0xFFFF_FFFF);
    }
    a[0x18..0x40].fill(0);
    unsafe {
        std::ptr::write_unaligned((asset + 0x2C) as *mut u32, 0xFFFF_FFFF);
    }
}

unsafe fn ensure_station_injected(base: usize) -> usize {
    let existing = YT_STATION_PTR.load(Ordering::Acquire);
    if is_canon_ptr(existing) {
        return existing;
    }
    if !is_readable(base + RVA_G_RADIO_AUDIO_ENTITY, 8) {
        return 0;
    }
    let g_radio = unsafe { *((base + RVA_G_RADIO_AUDIO_ENTITY) as *const usize) };
    if !is_canon_ptr(g_radio) || !is_readable(g_radio + 0x840, 8) {
        return 0;
    }
    let num_stations = unsafe { *((g_radio + 0x840) as *const i32) };
    if num_stations <= 0 || num_stations >= 250 {
        return 0;
    }
    let mut vcrr_tpl = 0usize;
    for i in 0..(num_stations as usize) {
        let st = unsafe { *((g_radio + 0x40 + i * 8) as *const usize) };
        if !is_canon_ptr(st) || !is_readable(st, ST_CLONE_SIZE) {
            continue;
        }
        let settings = unsafe { *((st + 0x360) as *const usize) };
        if is_canon_ptr(settings) && is_readable(settings, 0x40) {
            let h = unsafe { *((settings + 0x08) as *const u32) };
            if h == YT_MUSIC_HASH {
                YT_STATION_PTR.store(st, Ordering::SeqCst);
                let _ = unsafe { install_wave_player_hook(base) };
                return st;
            }
            if h == VCRR_TEMPLATE_HASH
                && unsafe { *(st as *const usize) } == st
                && unsafe { *((st + 0x18) as *const usize) } == st + 0x20
                && unsafe { *((st + 0x190) as *const usize) } == st + 0x198
                && unsafe { *((st + 0x268) as *const usize) } == st + 0x270
            {
                vcrr_tpl = st;
            }
        }
    }
    if vcrr_tpl == 0 {
        return 0;
    }
    let tpl_asset = unsafe { *((vcrr_tpl + 0x360) as *const usize) };
    if !is_canon_ptr(tpl_asset) || !is_readable(tpl_asset, ST_ASSET_MAX) {
        return 0;
    }
    let page = unsafe {
        VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
    } as usize;
    if !is_canon_ptr(page) {
        return 0;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(vcrr_tpl as *const u8, page as *mut u8, ST_CLONE_SIZE);
        std::ptr::copy_nonoverlapping(tpl_asset as *const u8, (page + ST_ASSET_OFF) as *mut u8, ST_ASSET_MAX);
        *(page as *mut usize) = page;
        *((page + 0x18) as *mut usize) = page + 0x20;
        *((page + 0x190) as *mut usize) = page + 0x198;
        *((page + 0x268) as *mut usize) = page + 0x270;
        *((page + 0x360) as *mut usize) = page + ST_ASSET_OFF;
        std::ptr::write_unaligned((page + ST_SOUND_ID_OFF) as *mut u16, u16::MAX);
        *((page + 0x14) as *mut u32) = 0;
        std::ptr::write_bytes((page + 0x20) as *mut u8, 0, 0x100);
        *((page + 0x330) as *mut usize) = 0xFFFF_FFFF;
        *((page + 0x338) as *mut u32) = 0;
        *((page + 0x340) as *mut usize) = 0x7F;
        *((page + 0x348) as *mut usize) = 0x7F;
        std::ptr::write_bytes((page + 0x350) as *mut u8, 0, 0x10);
        std::ptr::write_bytes((page + 0x368) as *mut u8, 0, 0x38);
        *((page + 0x3A0) as *mut u64) = 0xBFF0_0000_0000_0000;
        std::ptr::write_bytes((page + 0x3E7) as *mut u8, 0, 0x60A - 0x3E7);
        *((page + 0x61C) as *mut u32) = 0xFFFF_FFFF;
        *((page + 0x651) as *mut u8) = 1;
        std::ptr::write_unaligned((page + ST_ASSET_OFF + 0x01) as *mut u32, YT_STATION_FLAGS);
        *((page + ST_ASSET_OFF + 0x08) as *mut u32) = YT_MUSIC_HASH;
        *((page + ST_ASSET_OFF + 0x0C) as *mut u32) = YT_MUSIC_ORDER;
        sanitize_cloned_station_asset(page);

        let idx = num_stations as usize;
        *((g_radio + 0x40 + idx * 8) as *mut usize) = page;
        std::sync::atomic::fence(Ordering::SeqCst);
        (&*((g_radio + 0x840) as *const AtomicI32)).store(num_stations + 1, Ordering::Release);
        if is_writable(g_radio + 0x978, 4) {
            *((g_radio + 0x978) as *mut u8) = 1;
            *((g_radio + 0x97A) as *mut u8) = 1;
        }
    }
    YT_STATION_PTR.store(page, Ordering::SeqCst);
    let _ = unsafe { install_wave_player_hook(base) };
    log_line(&format!(
        "[radio] Injected YT MUSIC station @ {page:#x} (stations {}->{})",
        num_stations,
        num_stations + 1
    ));
    page
}

// =========================================================================
// 5. DAEMON TCP PCM + HTTP METADATA & LIVE ALBUM ART WORKER
// =========================================================================

fn http_get_text(path: &str) -> Option<String> {
    let port = CFG_HTTP_PORT.load(Ordering::Relaxed) as u16;
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(250)).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(450)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(250)));
    let req = format!("GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).ok()?;
    let mut resp = Vec::with_capacity(512);
    let _ = s.read_to_end(&mut resp);
    let text = String::from_utf8_lossy(&resp);
    let (_, body) = text.split_once("\r\n\r\n")?;
    Some(body.to_string())
}

fn http_get_bytes(path: &str) -> Option<Vec<u8>> {
    let port = CFG_HTTP_PORT.load(Ordering::Relaxed) as u16;
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(250)).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(750)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(250)));
    let req = format!("GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).ok()?;
    let mut resp = Vec::with_capacity(COVER_BYTES + 512);
    let _ = s.read_to_end(&mut resp);
    let pos = resp.windows(4).position(|w| w == b"\r\n\r\n")?;
    let hdr = std::str::from_utf8(&resp[..pos]).ok()?;
    if !hdr.starts_with("HTTP/1.0 200") && !hdr.starts_with("HTTP/1.1 200") {
        return None;
    }
    Some(resp[pos + 4..].to_vec())
}

fn apply_meta(body: &str) {
    let mut lines = body.lines();
    let title = lines.next().unwrap_or("YT MUSIC").trim().to_string();
    let artist = lines.next().unwrap_or("YouTube Music").trim().to_string();
    let feed = lines.next().unwrap_or("My Supermix").trim().to_string();
    let _gen = lines.next();
    let _playing = lines.next();
    let art_hex = lines.next().unwrap_or("").trim();
    let art_hash = if art_hex.len() >= 8 {
        u64::from_str_radix(&art_hex[..art_hex.len().min(16)], 16).unwrap_or(0)
    } else {
        0
    };
    if let Ok(mut g) = META_STATE.lock() {
        *g = (title.clone(), artist.clone(), feed);
    }
    update_wheel_metadata(&title, &artist);

    if CFG_ALBUM_ART.load(Ordering::Relaxed) {
        let prev = YT_LAST_ART_HASH.load(Ordering::Relaxed);
        if art_hash != prev {
            if art_hash != 0 {
                if let Some(rgba) = http_get_bytes("/art") {
                    if rgba.len() == COVER_BYTES {
                        YT_LAST_ART_HASH.store(art_hash, Ordering::Relaxed);
                        cover::set_cover(Some((art_hash, rgba)));
                    }
                }
            } else {
                YT_LAST_ART_HASH.store(0, Ordering::Relaxed);
                cover::set_cover(None);
            }
        }
    }
}

fn push_pcm_i16(pcm: &[u8]) {
    let frames = pcm.len() / 4;
    if frames == 0 {
        return;
    }
    let mut w = YT_RING_W.load(Ordering::Relaxed);
    for fi in 0..frames {
        let off = fi * 4;
        let l = i16::from_le_bytes([pcm[off], pcm[off + 1]]) as f32 / 32768.0;
        let r = i16::from_le_bytes([pcm[off + 2], pcm[off + 3]]) as f32 / 32768.0;
        let at = (w as usize & (RING_FRAMES - 1)) * 2;
        YT_RING[at].store(l.to_bits(), Ordering::Relaxed);
        YT_RING[at + 1].store(r.to_bits(), Ordering::Relaxed);
        w = w.wrapping_add(1);
    }
    YT_RING_W.store(w, Ordering::Release);
}

/// Dedicated HTTP control + metadata + 256 KB cover-art worker thread.
/// Completely decoupled from `audio_worker()` so fetching album art or sending `/next`/`/meta`
/// can NEVER stall the TCP PCM reader or cause an intro cut at the start of a track!
fn ctrl_worker() {
    let mut last_meta_ms = 0u64;
    let mut sent_paused = false;

    while !SHUTDOWN.load(Ordering::Acquire) {
        let mut did_work = false;
        if YT_CTRL_TUNED_OFF.swap(false, Ordering::AcqRel) {
            sent_paused = false;
            let _ = http_get_text("/tuned?on=0");
            did_work = true;
        }
        while let Some(cmd) = pop_cmd() {
            let path = match cmd {
                1 => "/next",
                2 => "/prev",
                3 => "/feed",
                4 => "/shuffle",
                5 => "/voice?on=1",
                6 => "/voice?on=0",
                _ => "/meta",
            };
            if cmd <= 3 {
                // Flush stale ring tail BEFORE the HTTP skip call so the new song's 150ms burst is never chopped!
                request_ring_flush();
            }
            if let Some(body) = http_get_text(path) {
                apply_meta(&body);
            }
            last_meta_ms = wall_now_ms();
            did_work = true;
        }

        let base = IMAGE_BASE.load(Ordering::Relaxed);
        let now_ms = wall_now_ms();
        let connected = YT_CONNECTED.load(Ordering::Acquire);
        let conn_age_ms = now_ms.saturating_sub(YT_CONNECTED_AT_MS.load(Ordering::Relaxed));
        let last_hit = YT_LAST_HIT_MS.load(Ordering::Relaxed);
        let mixer_silent = connected
            && conn_age_ms > 500
            && (last_hit == 0 || now_ms.saturating_sub(last_hit) > 180);
        if is_game_paused(base) || mixer_silent {
            if connected && !sent_paused {
                sent_paused = true;
                let _ = http_get_text("/pause?on=1");
                did_work = true;
            }
        } else if sent_paused {
            sent_paused = false;
            if connected {
                let _ = http_get_text("/pause?on=0");
                did_work = true;
            }
        }

        if connected && !sent_paused && now_ms.saturating_sub(last_meta_ms) >= 900 {
            last_meta_ms = now_ms;
            if let Some(body) = http_get_text("/meta") {
                apply_meta(&body);
            }
            did_work = true;
        }
        if !did_work {
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    let _ = http_get_text("/tuned?on=0");
}

/// Pure, non-blocking TCP PCM stream reader -> `YT_RING`.
/// Zero HTTP calls on this thread so tracks start cleanly with zero intro cut!
fn audio_worker() {
    // Boost PCM reader to THREAD_PRIORITY_HIGHEST (+2) so OS/Wine never starves audio during game slowdowns!
    unsafe { let _ = SetThreadPriority(GetCurrentThread(), 2); }
    let pcm_port = CFG_PCM_PORT.load(Ordering::Relaxed) as u16;
    let pcm_addr: SocketAddr = ([127, 0, 0, 1], pcm_port).into();
    let mut stream: Option<TcpStream> = None;
    let mut buf = [0u8; 16384];
    let mut rem = [0u8; 4];
    let mut rem_len = 0usize;
    let mut last_active_ms = 0u64;
    let mut offline_shown = false;

    while !SHUTDOWN.load(Ordering::Acquire) {
        let base = IMAGE_BASE.load(Ordering::Relaxed);
        let now_ms = wall_now_ms();
        if is_game_paused(base) {
            if stream.is_some() {
                last_active_ms = now_ms;
            }
            std::thread::sleep(Duration::from_millis(40));
            continue;
        }

        let recent_wp = now_ms.saturating_sub(YT_LAST_HIT_MS.load(Ordering::Relaxed)) < 2_500;
        let recent_world = now_ms.saturating_sub(YT_WORLD_WHEEL_OPEN_MS.load(Ordering::Relaxed)) < 4_500;
        let active = YT_WAS_TUNED.load(Ordering::Acquire) || recent_wp || recent_world;
        if active {
            last_active_ms = now_ms;
        }
        if !active {
            if stream.is_some() && now_ms.saturating_sub(last_active_ms) > 1_500 {
                stream = None;
                YT_CONNECTED.store(false, Ordering::Release);
                YT_CTRL_TUNED_OFF.store(true, Ordering::Release);
            }
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }

        if stream.is_none() {
            match TcpStream::connect_timeout(&pcm_addr, Duration::from_millis(400)) {
                Ok(s) => {
                    let _ = s.set_read_timeout(Some(Duration::from_millis(35)));
                    let _ = s.set_nodelay(true);
                    request_ring_flush();
                    stream = Some(s);
                    rem_len = 0;
                    offline_shown = false;
                    YT_CTRL_TUNED_OFF.store(false, Ordering::Release);
                    YT_CONNECTED_AT_MS.store(wall_now_ms(), Ordering::Relaxed);
                    YT_CONNECTED.store(true, Ordering::Release);
                    log_line(&format!("[radio] Connected to daemon PCM tcp://127.0.0.1:{pcm_port}"));
                }
                Err(_) => {
                    YT_CONNECTED.store(false, Ordering::Release);
                    if !offline_shown {
                        offline_shown = true;
                        update_wheel_metadata("Daemon offline", "Start gtavi-ytmusic-daemon");
                    }
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
            }
        }

        if let Some(s) = stream.as_mut() {
            match s.read(&mut buf) {
                Ok(0) => {
                    stream = None;
                    YT_CONNECTED.store(false, Ordering::Release);
                    std::thread::sleep(Duration::from_millis(200));
                }
                Ok(n) => {
                    let mut off = 0usize;
                    if rem_len > 0 {
                        let need = 4 - rem_len;
                        let take = need.min(n);
                        rem[rem_len..rem_len + take].copy_from_slice(&buf[..take]);
                        rem_len += take;
                        off += take;
                        if rem_len == 4 {
                            push_pcm_i16(&rem);
                            rem_len = 0;
                        }
                    }
                    let tail = n - off;
                    let aligned = tail & !3;
                    if aligned > 0 {
                        push_pcm_i16(&buf[off..off + aligned]);
                    }
                    let left = tail - aligned;
                    if left > 0 {
                        rem[..left].copy_from_slice(&buf[off + aligned..n]);
                        rem_len = left;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(_) => {
                    stream = None;
                    YT_CONNECTED.store(false, Ordering::Release);
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
    }
    YT_CONNECTED.store(false, Ordering::Release);
}

// =========================================================================
// 6. MAIN LIFECYCLE & CONTROLLER / WHEEL PROMPT LOOP
// =========================================================================

pub fn run_main_loop(base: usize, cfg: Config) {
    IMAGE_BASE.store(base, Ordering::SeqCst);
    CFG_PCM_PORT.store(cfg.pcm_port as u32, Ordering::Relaxed);
    CFG_HTTP_PORT.store(cfg.http_port as u32, Ordering::Relaxed);
    CFG_ALBUM_ART.store(cfg.album_art, Ordering::Relaxed);
    CFG_NATIVE_PROMPTS.store(cfg.native_prompts, Ordering::Relaxed);
    CFG_DANCE_GROOVE.store(cfg.dance_groove, Ordering::Relaxed);
    CFG_CAR_TO_EARBUDS.store(cfg.car_to_earbuds, Ordering::Relaxed);
    CFG_AUTO_RESUME_SECS.store(cfg.auto_resume_secs, Ordering::Relaxed);
    CFG_VOICE_SEARCH.store(cfg.voice_search, Ordering::Relaxed);
    let gain = 10.0f32.powf(cfg.volume_db / 20.0).clamp(0.1, 2.5);
    CFG_VOL_GAIN_BITS.store(gain.to_bits(), Ordering::Relaxed);
    // Never blindly boost above 1.0x (+0 dB): distant ambient/phone conversations do not apply
    // GTA VI's -11 dB car-dialogue submix duck, so positive compensation causes sudden volume spikes.
    let comp_db = (cfg.dialogue_dip_db.clamp(-18.0, 0.0) - (-11.0f32)).clamp(-12.0, 0.0);
    let comp_mult = 10.0f32.powf(comp_db / 20.0);
    CFG_DIALOGUE_COMP_BITS.store(comp_mult.to_bits(), Ordering::Relaxed);

    crate::daemon_launch::try_auto_start_daemon(&cfg);

    unsafe { crate::mem::tls_ready(base) };

    let ctext_ok = unsafe { install_ctext_hook(base) };
    let meta_ok = unsafe { install_metadata_hooks(base) };
    let row_ok = unsafe { install_row_scan_hook(base) };
    let dance_n = unsafe { install_dance_hooks(base) };
    let qol_ok = unsafe { install_qol_hook(base) };
    log_line(&format!(
        "[radio] Hooks installed: ctext={ctext_ok} meta={meta_ok} row={row_ok} dance={dance_n}/12 qol={qol_ok}"
    ));

    let _audio = std::thread::Builder::new()
        .name("yt_music_pcm".to_string())
        .spawn(audio_worker);
    let _ctrl = std::thread::Builder::new()
        .name("yt_music_ctrl".to_string())
        .spawn(ctrl_worker);

    let mut prev_hk_mask = 0u32;
    let mut wheel_open_first = false;
    let mut prev_pad_wheel = false;
    let mut rt_locked_until_release = false;

    while !SHUTDOWN.load(Ordering::Acquire) {
        let st = unsafe { ensure_station_injected(base) };
        if is_canon_ptr(st) {
            unsafe { cover::tick(base) };

            let paused = is_game_paused(base);
            let now_ms = wall_now_ms();
            let world_wheel_yt = now_ms.saturating_sub(YT_WORLD_WHEEL_OPEN_MS.load(Ordering::Relaxed)) < 350;
            let active = !paused
                && (unsafe { is_ours_tuned_for_wheel() }
                    || YT_EARBUDS_TUNED.load(Ordering::Relaxed)
                    || now_ms.saturating_sub(YT_LAST_HIT_MS.load(Ordering::Relaxed)) < 2_500
                    || now_ms.saturating_sub(YT_WORLD_WHEEL_OPEN_MS.load(Ordering::Relaxed)) < 4_500);
            YT_WAS_TUNED.store(active, Ordering::Release);

            let kbd_focused = is_game_focused() && !paused;
            let (pad, rt_down, phys_pad_active) = if !paused { read_xinput_state(base) } else { (0, false, false) };
            static LAST_IS_KBM: AtomicBool = AtomicBool::new(false);
            if phys_pad_active {
                LAST_IS_KBM.store(false, Ordering::Relaxed);
            } else if kbd_focused
                && (vk_down(true, 0x57) || vk_down(true, 0x41) || vk_down(true, 0x53) || vk_down(true, 0x44)
                    || vk_down(true, 0x25) || vk_down(true, 0x27) || vk_down(true, 0x20) || vk_down(true, 0x52)
                    || vk_down(true, 0x54) || ctrl_down(true))
            {
                LAST_IS_KBM.store(true, Ordering::Relaxed);
            }
            let dpad_left = (pad & 0x0004) != 0;
            let r3_down = (pad & 0x0080) != 0;
            if !dpad_left {
                wheel_open_first = false;
            } else if !r3_down {
                wheel_open_first = true;
            }
            let (wheel_ui_open, radio_tab_open, yt_slot) = query_radio_wheel_state(base);
            static LAST_RADIO_TAB_MS: AtomicU64 = AtomicU64::new(0);
            if radio_tab_open || world_wheel_yt {
                LAST_RADIO_TAB_MS.store(now_ms, Ordering::Relaxed);
            }
            // 180ms close-race grace: pressing `B` (`R`/`Backspace` on KBM) can start closing the Radio Wheel on the
            // same frame before our poll runs — keep `pad_wheel` valid across that transition!
            let pad_wheel = radio_tab_open
                || world_wheel_yt
                || now_ms.saturating_sub(LAST_RADIO_TAB_MS.load(Ordering::Relaxed)) <= 180;
            let _ = wheel_open_first;
            let is_kbm_now = !phys_pad_active && LAST_IS_KBM.load(Ordering::Relaxed);
            let w_key_down = vk_down(kbd_focused, 0x57);
            let lmb_down = vk_down(kbd_focused, 0x01);
            // When driving with keyboard (`W` mapped to `RT`), never let `W` spam Switch Feed; bind `LMB` cleanly!
            let feed_rt_down = if is_kbm_now {
                lmb_down || (rt_down && !w_key_down)
            } else {
                rt_down
            };
            // If player is already holding RT/LMB when opening the Radio Wheel,
            // require a fresh press before firing Switch Feed.
            if !feed_rt_down {
                rt_locked_until_release = false;
            } else if pad_wheel && !prev_pad_wheel {
                rt_locked_until_release = true;
            }
            prev_pad_wheel = pad_wheel;

            const RVA_G_PLAYER_VEHICLE: usize = 0x0AB7_60C8;
            let voice_enabled = CFG_VOICE_SEARCH.load(Ordering::Relaxed);
            let in_vehicle = is_readable(base + RVA_G_PLAYER_VEHICLE, 8)
                && is_canon_ptr(unsafe { *((base + RVA_G_PLAYER_VEHICLE) as *const usize) });
            let want_jump = !active && pad_wheel && yt_slot.is_some();
            if CFG_NATIVE_PROMPTS.load(Ordering::Relaxed) {
                unsafe {
                    prompts::sync_wheel_prompts(
                        base,
                        active && pad_wheel,
                        want_jump,
                        voice_enabled,
                        YT_VOICE_LISTENING.load(Ordering::Relaxed),
                        LAST_IS_KBM.load(Ordering::Relaxed),
                        wheel_ui_open,
                        in_vehicle,
                    )
                };
            }

            let ctrl = ctrl_down(kbd_focused);
            let alt = alt_down(kbd_focused);
            // Suppress X (`Space` on KBM virtual pad) while Ctrl is held so `Ctrl + Space` voice search never triggers Prev Track!
            let x_down = ((pad & 0x4000) != 0
                || (pad_wheel && !alt && (vk_down(kbd_focused, 0x58) || vk_down(kbd_focused, 0x20))))
                && !ctrl;
            if active && !paused {
                let pad_r3 = r3_down && !pad_wheel && (pad & 0x0100) == 0;
                let b_next_down = (pad & 0x2000) != 0
                    || (pad_wheel && !ctrl && !alt && (vk_down(kbd_focused, 0x52) || vk_down(kbd_focused, 0x08)));
                let k_next = (pad_wheel && b_next_down)
                    || (pad_r3 && (pad & 0x0008) != 0)
                    || (ctrl && vk_down(kbd_focused, 0x27))
                    || vk_down(kbd_focused, 0xB0);
                let k_prev = (pad_wheel && x_down)
                    || (pad_r3 && (pad & 0x0004) != 0)
                    || (ctrl && vk_down(kbd_focused, 0x25))
                    || vk_down(kbd_focused, 0xB1);
                let k_feed = (pad_wheel && feed_rt_down && !rt_locked_until_release)
                    || (pad_r3 && (pad & 0x0001) != 0)
                    || (ctrl && vk_down(kbd_focused, 0x26));
                let k_shuf = (pad_r3 && (pad & 0x0002) != 0)
                    || (ctrl && vk_down(kbd_focused, 0x28));
                let mask = (k_next as u32)
                    | ((k_prev as u32) << 1)
                    | ((k_feed as u32) << 2)
                    | ((k_shuf as u32) << 3);
                let rising = mask & !prev_hk_mask;
                prev_hk_mask = mask | ((x_down as u32) << 1);
                if (rising & 1) != 0 {
                    push_cmd(1);
                } else if (rising & 2) != 0 {
                    push_cmd(2);
                } else if (rising & 4) != 0 {
                    push_cmd(3);
                } else if (rising & 8) != 0 {
                    push_cmd(4);
                }
                if voice_enabled {
                    // Voice Search Push-to-Talk:
                    // - Gamepad: Hold Start (0x0010, excludes Esc) while Radio Wheel is open
                    // - Keyboard: Hold T while Radio Wheel is open, or Hold Ctrl + Space anytime
                    let esc_down = vk_down(kbd_focused, 0x1B);
                    let start_down = (pad & 0x0010) != 0 && !esc_down;
                    let space_down = vk_down(kbd_focused, 0x20);
                    let t_voice_down = vk_down(kbd_focused, 0x54) && !ctrl && !alt;
                    let voice_was = YT_VOICE_LISTENING.load(Ordering::Acquire);
                    if !voice_was {
                        if (pad_wheel && start_down) || (pad_wheel && t_voice_down) || (ctrl && space_down) {
                            YT_VOICE_LISTENING.store(true, Ordering::Release);
                            push_cmd(5);
                        }
                    } else if !start_down && !space_down && !t_voice_down {
                        YT_VOICE_LISTENING.store(false, Ordering::Release);
                        push_cmd(6);
                    }
                }
            } else {
                // Quick-jump shortcut: on the RADIO tab (while tuned to another station), tap X (`Space`/`X` on KBM) ->
                // jumps the open Radio Wheel carousel straight onto YT MUSIC!
                // Share bit 1 (k_prev) for X so active: false -> true while X is still held never fires /prev.
                let q_x = want_jump && !paused && x_down;
                let rising_qx = q_x && (prev_hk_mask & (1 << 1)) == 0;
                prev_hk_mask = (x_down as u32) << 1;
                if rising_qx {
                    YT_JUMP_REQ.store(true, Ordering::Release);
                }
                if YT_VOICE_LISTENING.swap(false, Ordering::AcqRel) {
                    push_cmd(6);
                }
            }
        }
        unsafe { Sleep(35) };
    }
    if CFG_NATIVE_PROMPTS.load(Ordering::Relaxed) {
        unsafe { prompts::hide_all(base) };
    }
}

/// Returns `(quick_select_open, is_radio_tab_open, yt_music_tile_index)`:
/// - Strictly gates on `inventory_audio_menu` (`0x9A00_EF05`) + `SV_ContentList` `AudioMenuTray`
///   (`item_cnt >= 15` on RADIO tab, `<= 10` on VEHICLE / ON DEMAND!) so prompts never appear
///   on `VEHICLE` options, `ON DEMAND` podcasts (`X = VIEW EPISODES`), tracklist, weapon, or trunk wheels.
fn query_radio_wheel_state(base: usize) -> (bool, bool, Option<i32>) {
    const RVA_UI_HUD_MGR_PTR: usize = 0x0999_ABD8;
    const RVA_HUD_STD_STATE_VFN: usize = 0x04DF_8430;
    const HUD_QUICK_SELECT: u32 = 0x2C79_0E9C;
    const ACT_INVENTORY_AUDIO_MENU: u32 = 0x9A00_EF05;

    if !is_canon_ptr(base) || !is_readable(base + RVA_UI_HUD_MGR_PTR, 8) {
        return (false, false, None);
    }
    let mgr = unsafe { *((base + RVA_UI_HUD_MGR_PTR) as *const usize) };
    if !is_canon_ptr(mgr) || !is_readable(mgr + 0x20, 0x10) {
        return (false, false, None);
    }
    let data = unsafe { *((mgr + 0x20) as *const usize) };
    let count = unsafe { *((mgr + 0x28) as *const u16) } as usize;
    if count == 0 || count > 2048 || !is_canon_ptr(data) || !is_readable(data, count * 16) {
        return (false, false, None);
    }
    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + ((hi - lo) >> 1);
        let h = unsafe { *((data + mid * 16) as *const u32) };
        if h < HUD_QUICK_SELECT {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo >= count {
        return (false, false, None);
    }
    let entry = data + lo * 16;
    if unsafe { *(entry as *const u32) } != HUD_QUICK_SELECT {
        return (false, false, None);
    }
    let comp = unsafe { *((entry + 0x08) as *const usize) };
    if !is_canon_ptr(comp) || !is_readable(comp, 0x40) {
        return (false, false, None);
    }
    let vtbl = unsafe { *(comp as *const usize) };
    if !is_canon_ptr(vtbl) || !is_readable(vtbl + 0x28, 8) {
        return (false, false, None);
    }
    if unsafe { *((vtbl + 0x28) as *const usize) } != base + RVA_HUD_STD_STATE_VFN {
        return (false, false, None);
    }
    let open = unsafe { *((comp + 0x3A) as *const u8) == 2 && *((comp + 0x38) as *const u16) == 0 };
    if !open {
        return (false, false, None);
    }
    let stack = unsafe { *((comp + 0x20) as *const usize) };
    let fallback = unsafe { *((comp + 0x30) as *const u32) };
    let activity_hash = if is_canon_ptr(stack) && is_readable(stack + 0x04, 12) {
        let cnt = unsafe { *((stack + 0x04) as *const u32) } as usize;
        if cnt > 0 && cnt <= 64 {
            let arr = unsafe { *((stack + 0x08) as *const usize) };
            if is_canon_ptr(arr) && is_readable(arr + (cnt - 1) * 8, 8) {
                let top = unsafe { *((arr + (cnt - 1) * 8) as *const usize) };
                if is_canon_ptr(top) && is_readable(top + 0x08, 4) {
                    unsafe { *((top + 0x08) as *const u32) }
                } else {
                    fallback
                }
            } else {
                fallback
            }
        } else {
            fallback
        }
    } else {
        fallback
    };
    if activity_hash != ACT_INVENTORY_AUDIO_MENU {
        return (true, false, None);
    }
    if let Some((sv, _, item_cnt, _)) = unsafe { prompts::find_audio_menu_tray_nav_full(base) } {
        if item_cnt >= 15 {
            let live_child =
                unsafe { prompts::find_yt_tile_in_sv(base, sv, item_cnt, YT_MUSIC_HASH, YT_MUSIC_ICON_KEY) }
                    .map(|(ci, _, _, _)| ci);
            return (true, true, live_child);
        }
        return (true, false, None);
    }
    (true, true, None)
}

pub fn shutdown(is_process_exit: bool) {
    SHUTDOWN.store(true, Ordering::Release);
    if !is_process_exit && YT_WP_INSTALLED.swap(false, Ordering::SeqCst) {
        let base = IMAGE_BASE.load(Ordering::Acquire);
        if is_canon_ptr(base) {
            let _ = unsafe { write_vtable_slot(base + RVA_VT_WAVE_PLAYER, base + RVA_FN_GENERATE_FRAME) };
        }
    }
}
