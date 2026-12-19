//! Native GTA VI `CUiPrompt` Radio Wheel controls (`CPromptSystem 0x09E2_5800`).
//!
//! Displays native bottom-row horizontal controller prompts while holding the Radio Wheel (`D-Pad Left`):
//!   - `B`     : Next Track
//!   - `X`     : Prev Track
//!   - `RT`    : Switch Feed
//!   - `Start` : Voice Search (when enabled)
//!
//! Key discovery: setting `type_mask |= (1 << 18)` at `CUiPrompt + 0xC60` cleanly bypasses the
//! modal/wheel rejection gate inside `CPromptSystem::CheckPromptRejection` (`0x1406FA320`),
//! allowing custom prompts to render alongside the Radio Wheel while leaving `A` untouched for
//! vanilla Radio On/Off and `LB`/`RB` untouched for wheel tabs.

use std::ffi::CString;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use windows_sys::Win32::Foundation::HANDLE;

#[link(name = "kernel32")]
extern "system" {
    fn CreateMutexW(attrs: *const std::ffi::c_void, initial_owner: i32, name: *const u16) -> HANDLE;
    fn ReleaseMutex(handle: HANDLE) -> i32;
    fn WaitForSingleObject(handle: HANDLE, ms: u32) -> u32;
}

use crate::mem::{is_canon_ptr, is_readable, log_line};

static SHARED_PROMPT_MUTEX: AtomicUsize = AtomicUsize::new(0);

/// Cross-DLL synchronization guard shared with `GTA-VI-Radio-Volume` so concurrent worker
/// threads never race inside `CPromptSystem::Register` or `g_PromptGroupMgr` orientation calls.
struct SharedPromptGuard(HANDLE);

impl SharedPromptGuard {
    fn lock() -> Self {
        let mut raw = SHARED_PROMPT_MUTEX.load(Ordering::Acquire);
        if raw == 0 {
            let name: Vec<u16> = "Local\\GTAVI_UiPrompt_Sync\0".encode_utf16().collect();
            let h = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
            if !h.is_null() {
                let h_usize = h as usize;
                match SHARED_PROMPT_MUTEX.compare_exchange(0, h_usize, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => raw = h_usize,
                    Err(prev) => {
                        unsafe { windows_sys::Win32::Foundation::CloseHandle(h) };
                        raw = prev;
                    }
                }
            }
        }
        let h = raw as HANDLE;
        if !h.is_null() {
            let _ = unsafe { WaitForSingleObject(h, 200) };
        }
        Self(h)
    }
}

impl Drop for SharedPromptGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { ReleaseMutex(self.0) };
        }
    }
}

const RVA_PROMPT_SYSTEM_PTR: usize = 0x09E2_5800;
const RVA_PROMPT_GROUP_MGR_PTR: usize = 0x078A_EEE0;
const RVA_CONTROL_HASH_MAP: usize = 0x0AB7_7B90;
const RVA_PROMPT_REG_ORIENTATION: usize = 0x022D_D400;
const RVA_PROMPT_UNREG_ORIENTATION: usize = 0x022D_D4E0;
const ENTRY_PROMPT_REG_ORIENTATION: &[u8] = &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57];
const ENTRY_PROMPT_UNREG_ORIENTATION: &[u8] = &[0x56, 0x0F, 0xB7, 0x41, 0x28, 0x48, 0x85, 0xC0, 0x74, 0x71];
// RetainedUI (`fwuiSystemManager` -> `MV_ButtonPrompts` -> `SP_SpacerStack`) bottom-left anchor:
// Anchors native prompts to `HALIGN_LEFT, leftMargin = 64.0` while the Radio Wheel is open in a vehicle
// (minimap hides while the wheel is open), keeping prompts 100% clear of the bottom-right Vehicle Stats card!
const RVA_GAME_UI_ROOT_PTR: usize = 0x0999_ABB0;
const FWUI_SYS_MGR_DELTA: usize = 0x7058;
const RVA_UI_INVALIDATE_LAYOUT: usize = 0x00CD_CEB0;
const ENTRY_UI_INVALIDATE_LAYOUT: &[u8] = &[0x56, 0x48, 0x83, 0xEC, 0x20, 0x48, 0x89, 0xCE, 0x48, 0x8B, 0x49, 0x70];
const HASH_SP_SPACER_STACK: u32 = 0xF26B_8A3A;
const HASH_PAN_PROMPT_POS: u32 = 0x817F_94DE;
const RVA_RAGE_ALLOC: usize = 0x04F9_7130;
const RVA_UIPROMPT_PARAMS_CTOR: usize = 0x05A7_4910;
const RVA_UIPROMPT_CTOR: usize = 0x0050_ADA0;
const RVA_UIPROMPT_SET_FLAG: usize = 0x0050_8870;
const RVA_UIPROMPT_SET_ENABLED: usize = 0x0050_88F0;
const RVA_UIPROMPT_SET_ID: usize = 0x0050_8DB0;
const RVA_UIPROMPT_ADD_CONTROL: usize = 0x0050_8D50;
const RVA_UIPROMPT_SET_STD_MODE: usize = 0x056C_6780;
const RVA_UIPROMPT_SET_TEXT_CSTR: usize = 0x056C_6710;
const RVA_UIPROMPT_AFTER_SET_TEXT: usize = 0x0050_AC40;
const RVA_UIPROMPT_REGISTER: usize = 0x0050_A080;
const RVA_CONTROL_HASH_TO_INPUT: usize = 0x00B1_B050;

const ENTRY_RAGE_ALLOC: &[u8] = &[0xBA, 0x10, 0x00, 0x00, 0x00, 0xE9, 0x36, 0x50, 0xE0, 0xFF];
const ENTRY_UIPROMPT_CTOR: &[u8] = &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x28, 0x48];
const ENTRY_UIPROMPT_REGISTER: &[u8] = &[0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53];

const PROMPT_ID_NEXT: u64 = 0x0000_0000_7974_5101;
const PROMPT_ID_PREV: u64 = 0x0000_0000_7974_5102;
const PROMPT_ID_FEED: u64 = 0x0000_0000_7974_5103;
const PROMPT_ID_VOICE: u64 = 0x0000_0000_7974_5104;

const CTRL_B: &[(&str, u32)] = &[
    ("INPUT_CONTEXT_B", 0x3B24_C470),
    ("INPUT_FRONTEND_B", 0xECE6_C475),
];
const CTRL_X: &[(&str, u32)] = &[
    ("INPUT_CONTEXT_X", 0xE3BF_959B),
    ("INPUT_FRONTEND_X", 0x6DB8_C62F),
];
const CTRL_RT: &[(&str, u32)] = &[
    ("INPUT_FRONTEND_RT", 0x6FED_71BC),
    ("INPUT_CONTEXT_RT", 0x07B8_BEAF),
    ("INPUT_VEH_ACCELERATE", 0x5B9F_D4E2),
];
const CTRL_START: &[(&str, u32)] = &[
    ("INPUT_FRONTEND_PAUSE", 0xD82E_0BD2),
    ("INPUT_FRONTEND_PAUSE_ALTERNATE", 0x4A90_3C11),
];

const UIPROMPT_SIZE: usize = 0xD00;
const UIPROMPT_DIRTY_OFF: usize = 0x124;
const UIPROMPT_TEXT_OFF: usize = 0xB50;
const UIPROMPT_ID_OFF: usize = 0xBD0;
const UIPROMPT_SORT_ORDER_CACHE_OFF: usize = 0xBF8;
const UIPROMPT_EXPLICIT_ORDER_OFF: usize = 0xC00;
const UIPROMPT_USE_EXPLICIT_ORDER_OFF: usize = 0xC04;
const UIPROMPT_TYPE_MASK_OFF: usize = 0xC60;
const UIPROMPT_TYPE_BYPASS_MODAL_BIT: u32 = 1u32 << 18;
const UIPROMPT_CONTROL_SLOT_MASK_OFF: usize = 0xC7A;
const UIPROMPT_RUNTIME_FLAGS_OFF: usize = 0xC7C;
const UIPROMPT_RUNTIME_FLAG_DIRTY_BUCKETS: u8 = 0x02;
const SORT_ORDER_UNSET: i32 = 0x7FFF_FFFF;

const FLAG_VISIBLE: u32 = 0;
const FLAG_SCRIPT: u32 = 1;
const FLAG_ALLOW_CONCURRENT_MODES: u32 = 13;
const FLAG_IGNORE_DISABLED_CONTROL: u32 = 61;

#[repr(C, align(16))]
struct AlignedPromptParams {
    bytes: [u8; 0xC0],
}

struct PromptSlot {
    ptr: usize,
    visible: bool,
}

struct PromptsState {
    init_attempted: bool,
    ok: bool,
    orient_ok: bool,
    layout_ok: bool,
    anchored_left: bool,
    cached_spacer: usize,
    horiz_handle: u32,
    voice_lbl_listening: bool,
    slots: [PromptSlot; 4],
}

static STATE: Mutex<PromptsState> = Mutex::new(PromptsState {
    init_attempted: false,
    ok: false,
    orient_ok: false,
    layout_ok: false,
    anchored_left: false,
    cached_spacer: 0,
    horiz_handle: 0xFFFF_FFFF,
    voice_lbl_listening: false,
    slots: [
        PromptSlot { ptr: 0, visible: false },
        PromptSlot { ptr: 0, visible: false },
        PromptSlot { ptr: 0, visible: false },
        PromptSlot { ptr: 0, visible: false },
    ],
});

fn check_bytes(addr: usize, expected: &[u8]) -> bool {
    is_readable(addr, expected.len())
        && unsafe { std::slice::from_raw_parts(addr as *const u8, expected.len()) == expected }
}

unsafe fn set_flag(base: usize, prompt: usize, flag: u32, val: bool) {
    let f: unsafe extern "win64" fn(usize, u32, u8) =
        unsafe { std::mem::transmute(base + RVA_UIPROMPT_SET_FLAG) };
    unsafe { f(prompt, flag, val as u8) };
}

unsafe fn set_enabled(base: usize, prompt: usize, enabled: bool) {
    let f: unsafe extern "win64" fn(usize, u8) =
        unsafe { std::mem::transmute(base + RVA_UIPROMPT_SET_ENABLED) };
    unsafe { f(prompt, enabled as u8) };
}

unsafe fn set_text(base: usize, prompt: usize, label: &str) {
    let Ok(cs) = CString::new(label) else { return };
    let set_cstr: unsafe extern "win64" fn(usize, *const i8) -> u8 =
        unsafe { std::mem::transmute(base + RVA_UIPROMPT_SET_TEXT_CSTR) };
    let after: unsafe extern "win64" fn(usize, u8) =
        unsafe { std::mem::transmute(base + RVA_UIPROMPT_AFTER_SET_TEXT) };
    let changed = unsafe { set_cstr(prompt + UIPROMPT_TEXT_OFF, cs.as_ptr()) };
    if changed != 0 {
        unsafe { *((prompt + UIPROMPT_DIRTY_OFF) as *mut u8) |= 2 };
    }
    unsafe { after(prompt, 0) };
}

unsafe fn resolve_control(base: usize, candidates: &[(&str, u32)]) -> Option<(u16, u8)> {
    let map = base + RVA_CONTROL_HASH_MAP;
    let f: unsafe extern "win64" fn(usize, *mut [u8; 4], u32) =
        unsafe { std::mem::transmute(base + RVA_CONTROL_HASH_TO_INPUT) };
    for &(_, hash) in candidates {
        let mut out = [0u8; 4];
        unsafe { f(map, &mut out, hash) };
        let id = u16::from_le_bytes([out[0], out[1]]);
        let flag = out[2];
        if id != 0 && flag != 0 {
            return Some((id, flag));
        }
    }
    None
}

unsafe fn set_horizontal_orientation(base: usize, st: &mut PromptsState, enable: bool) {
    if !st.orient_ok || !is_readable(base + RVA_PROMPT_GROUP_MGR_PTR, 8) {
        return;
    }
    let mgr = unsafe { *((base + RVA_PROMPT_GROUP_MGR_PTR) as *const usize) };
    if !is_canon_ptr(mgr) || !is_readable(mgr + 0xB2A, 4) {
        return;
    }
    if enable {
        if st.horiz_handle == 0xFFFF_FFFF {
            let reg: unsafe extern "win64" fn(usize, u32) -> u32 =
                unsafe { std::mem::transmute(base + RVA_PROMPT_REG_ORIENTATION) };
            st.horiz_handle = unsafe { reg(mgr, 1) };
        }
    } else if st.horiz_handle != 0xFFFF_FFFF {
        let unreg: unsafe extern "win64" fn(usize, *mut u32) =
            unsafe { std::mem::transmute(base + RVA_PROMPT_UNREG_ORIENTATION) };
        let mut h = st.horiz_handle;
        unsafe { unreg(mgr, &mut h) };
        st.horiz_handle = 0xFFFF_FFFF;
    }
}

fn find_existing(sys: usize, unique_id: u64) -> usize {
    if !is_readable(sys + 0x128, 0x10) {
        return 0;
    }
    let arr = unsafe { *((sys + 0x128) as *const usize) };
    let cnt = (unsafe { *((sys + 0x130) as *const u16) } as usize).min(4096);
    if !is_canon_ptr(arr) || cnt == 0 || !is_readable(arr, cnt * 8) {
        return 0;
    }
    for i in 0..cnt {
        let p = unsafe { *((arr + i * 8) as *const usize) };
        if is_canon_ptr(p)
            && is_readable(p + UIPROMPT_ID_OFF, 8)
            && unsafe { *((p + UIPROMPT_ID_OFF) as *const u64) } == unique_id
        {
            return p;
        }
    }
    0
}

unsafe fn create_wheel_prompt(
    base: usize,
    sys: usize,
    order: i32,
    unique_id: u64,
    controls: &[(&str, u32)],
    label: &str,
) -> usize {
    let existing = find_existing(sys, unique_id);
    if is_canon_ptr(existing) {
        unsafe {
            set_flag(base, existing, FLAG_VISIBLE, false);
            set_enabled(base, existing, false);
            let tm = std::ptr::read_volatile((existing + UIPROMPT_TYPE_MASK_OFF) as *const u32);
            std::ptr::write_volatile(
                (existing + UIPROMPT_TYPE_MASK_OFF) as *mut u32,
                tm | UIPROMPT_TYPE_BYPASS_MODAL_BIT,
            );
            set_text(base, existing, label);
        }
        return existing;
    }
    let Some((cid, cflag)) = (unsafe { resolve_control(base, controls) }) else {
        return 0;
    };
    let alloc: unsafe extern "win64" fn(usize) -> usize =
        unsafe { std::mem::transmute(base + RVA_RAGE_ALLOC) };
    let prompt = unsafe { alloc(UIPROMPT_SIZE) };
    if !is_canon_ptr(prompt) {
        return 0;
    }
    let mut params = AlignedPromptParams { bytes: [0u8; 0xC0] };
    let params_ctor: unsafe extern "win64" fn(*mut AlignedPromptParams) -> *mut AlignedPromptParams =
        unsafe { std::mem::transmute(base + RVA_UIPROMPT_PARAMS_CTOR) };
    let prompt_ctor: unsafe extern "win64" fn(usize, *const AlignedPromptParams) -> usize =
        unsafe { std::mem::transmute(base + RVA_UIPROMPT_CTOR) };
    let set_id: unsafe extern "win64" fn(usize, u64) =
        unsafe { std::mem::transmute(base + RVA_UIPROMPT_SET_ID) };
    let set_std: unsafe extern "win64" fn(usize) =
        unsafe { std::mem::transmute(base + RVA_UIPROMPT_SET_STD_MODE) };
    let add_ctrl: unsafe extern "win64" fn(usize, u16, u8) -> u32 =
        unsafe { std::mem::transmute(base + RVA_UIPROMPT_ADD_CONTROL) };
    let register: unsafe extern "win64" fn(usize, usize) =
        unsafe { std::mem::transmute(base + RVA_UIPROMPT_REGISTER) };

    unsafe {
        params_ctor(&mut params);
        prompt_ctor(prompt, &params);
        set_flag(base, prompt, FLAG_VISIBLE, false);
        set_flag(base, prompt, FLAG_SCRIPT, true);
        set_flag(base, prompt, FLAG_IGNORE_DISABLED_CONTROL, true);
        set_flag(base, prompt, FLAG_ALLOW_CONCURRENT_MODES, false);
        std::ptr::write_volatile((prompt + UIPROMPT_CONTROL_SLOT_MASK_OFF) as *mut u16, 0);
        let rf = std::ptr::read_volatile((prompt + UIPROMPT_RUNTIME_FLAGS_OFF) as *const u8);
        std::ptr::write_volatile(
            (prompt + UIPROMPT_RUNTIME_FLAGS_OFF) as *mut u8,
            rf | UIPROMPT_RUNTIME_FLAG_DIRTY_BUCKETS,
        );
        let tm = std::ptr::read_volatile((prompt + UIPROMPT_TYPE_MASK_OFF) as *const u32);
        std::ptr::write_volatile(
            (prompt + UIPROMPT_TYPE_MASK_OFF) as *mut u32,
            tm | UIPROMPT_TYPE_BYPASS_MODAL_BIT,
        );
        set_id(prompt, unique_id);
        set_std(prompt);
        let _ = add_ctrl(prompt, cid, cflag);
        std::ptr::write_volatile((prompt + UIPROMPT_EXPLICIT_ORDER_OFF) as *mut i32, order);
        std::ptr::write_volatile((prompt + UIPROMPT_USE_EXPLICIT_ORDER_OFF) as *mut u8, 1);
        std::ptr::write_volatile((prompt + UIPROMPT_SORT_ORDER_CACHE_OFF) as *mut i32, SORT_ORDER_UNSET);
        set_text(base, prompt, label);
        set_enabled(base, prompt, false);
        register(sys, prompt);
    }
    prompt
}

unsafe fn find_button_prompts_spacer(base: usize, st: &mut PromptsState) -> Option<usize> {
    if is_canon_ptr(st.cached_spacer)
        && is_readable(st.cached_spacer + 0x134, 4)
        && unsafe { *((st.cached_spacer + 0x134) as *const u32) } == HASH_SP_SPACER_STACK
    {
        return Some(st.cached_spacer);
    }
    if !is_readable(base + RVA_GAME_UI_ROOT_PTR, 8) {
        return None;
    }
    let root_off = unsafe { *((base + RVA_GAME_UI_ROOT_PTR) as *const usize) };
    if !is_canon_ptr(root_off) {
        return None;
    }
    let sys_mgr = root_off.wrapping_add(FWUI_SYS_MGR_DELTA);
    if !is_readable(sys_mgr + 0x1C, 0x10) {
        return None;
    }
    let total = unsafe { *((sys_mgr + 0x1C) as *const u32) } as usize;
    let sys_arr = unsafe { *((sys_mgr + 0x20) as *const usize) };
    if total == 0 || total > 128 || !is_canon_ptr(sys_arr) || !is_readable(sys_arr, total * 8) {
        return None;
    }
    for i in 0..total {
        let sys = unsafe { *((sys_arr + i * 8) as *const usize) };
        if !is_canon_ptr(sys) || !is_readable(sys + 0x12E4, 0x20) {
            continue;
        }
        let cnt = unsafe { *((sys + 0x12E4) as *const u32) } as usize;
        let arr = unsafe { *((sys + 0x12E8) as *const usize) };
        let flags = unsafe { *((sys + 0x12F8) as *const usize) };
        if cnt == 0 || cnt > 65_536 || !is_canon_ptr(arr) || !is_readable(arr, cnt * 8) {
            continue;
        }
        let flags_ok = is_canon_ptr(flags) && is_readable(flags, cnt);
        for j in 0..cnt {
            if flags_ok && (unsafe { *((flags + j) as *const u8) } & 4) != 0 {
                continue;
            }
            let obj = unsafe { *((arr + j * 8) as *const usize) };
            if !is_canon_ptr(obj) || !is_readable(obj, 0x140) {
                continue;
            }
            if unsafe { *((obj + 0x134) as *const u32) } == HASH_SP_SPACER_STACK {
                let par = unsafe { *((obj + 0x70) as *const usize) };
                if is_canon_ptr(par)
                    && is_readable(par + 0x134, 4)
                    && unsafe { *((par + 0x134) as *const u32) } == HASH_PAN_PROMPT_POS
                {
                    st.cached_spacer = obj;
                    return Some(obj);
                }
            }
        }
    }
    None
}

unsafe fn set_prompt_strip_left(base: usize, st: &mut PromptsState, anchor_left: bool) {
    if !st.layout_ok {
        return;
    }
    let Some(spacer) = (unsafe { find_button_prompts_spacer(base, st) }) else {
        return;
    };
    if !is_readable(spacer + 0x30, 0x38) {
        return;
    }
    let target_ha: i32 = if anchor_left { 0 } else { 2 }; // HALIGN_LEFT vs HALIGN_RIGHT
    let target_lm: f32 = if anchor_left { 64.0 } else { 0.0 };
    let lm_ptr = (spacer + 0x30) as *mut f32;
    let rm_ptr = (spacer + 0x38) as *mut f32;
    let ha_ptr = (spacer + 0x60) as *mut i32;
    let cur_lm = unsafe { *lm_ptr };
    let cur_rm = unsafe { *rm_ptr };
    let cur_ha = unsafe { *ha_ptr };
    if cur_ha != target_ha || (cur_lm - target_lm).abs() > 0.5 || cur_rm.abs() > 0.5 {
        unsafe {
            *ha_ptr = target_ha;
            *lm_ptr = target_lm;
            *rm_ptr = 0.0;
            let inv: unsafe extern "win64" fn(usize) =
                std::mem::transmute(base + RVA_UI_INVALIDATE_LAYOUT);
            inv(spacer);
        }
    }
}

/// Shows or hides the native Radio Wheel prompts (`Next`, `Prev`, `Feed`, and optional `Voice Search`).
pub unsafe fn sync_wheel_prompts(
    base: usize,
    show: bool,
    voice_enabled: bool,
    voice_listening: bool,
    wheel_ui_open: bool,
    in_vehicle: bool,
) {
    let Ok(mut st) = STATE.try_lock() else { return };
    if !st.init_attempted {
        if !is_readable(base + RVA_PROMPT_SYSTEM_PTR, 8) {
            return;
        }
        let sys = unsafe { *((base + RVA_PROMPT_SYSTEM_PTR) as *const usize) };
        if !is_canon_ptr(sys) {
            return;
        }
        st.init_attempted = true;
        if !check_bytes(base + RVA_RAGE_ALLOC, ENTRY_RAGE_ALLOC)
            || !check_bytes(base + RVA_UIPROMPT_CTOR, ENTRY_UIPROMPT_CTOR)
            || !check_bytes(base + RVA_UIPROMPT_REGISTER, ENTRY_UIPROMPT_REGISTER)
        {
            log_line("[prompts] Prologue mismatch — native wheel prompts disabled");
            return;
        }
        st.orient_ok = check_bytes(base + RVA_PROMPT_REG_ORIENTATION, ENTRY_PROMPT_REG_ORIENTATION)
            && check_bytes(base + RVA_PROMPT_UNREG_ORIENTATION, ENTRY_PROMPT_UNREG_ORIENTATION);
        st.layout_ok = check_bytes(base + RVA_UI_INVALIDATE_LAYOUT, ENTRY_UI_INVALIDATE_LAYOUT);
        let _guard = SharedPromptGuard::lock();
        st.slots[0].ptr = unsafe { create_wheel_prompt(base, sys, 10, PROMPT_ID_NEXT, CTRL_B, "Next Track") };
        st.slots[1].ptr = unsafe { create_wheel_prompt(base, sys, 11, PROMPT_ID_PREV, CTRL_X, "Prev Track") };
        st.slots[2].ptr = unsafe { create_wheel_prompt(base, sys, 12, PROMPT_ID_FEED, CTRL_RT, "Switch Feed") };
        if voice_enabled {
            st.slots[3].ptr = unsafe { create_wheel_prompt(base, sys, 13, PROMPT_ID_VOICE, CTRL_START, "Voice Search") };
        }
        st.ok = st.slots[..3].iter().all(|s| is_canon_ptr(s.ptr));
        log_line(&format!(
            "[prompts] Native Radio Wheel CUiPrompts ready={} horiz={} layout={} voice={}",
            st.ok, st.orient_ok, st.layout_ok, voice_enabled
        ));
    }
    if !st.ok {
        return;
    }
    let eff_voice_listening = voice_enabled && voice_listening;
    if voice_enabled && st.voice_lbl_listening != eff_voice_listening && is_canon_ptr(st.slots[3].ptr) {
        st.voice_lbl_listening = eff_voice_listening;
        unsafe { set_text(base, st.slots[3].ptr, if eff_voice_listening { "Listening..." } else { "Voice Search" }) };
    }
    let mut any_visible = false;
    let mut orient_need = false;
    for (i, slot) in st.slots.iter_mut().enumerate() {
        let want = if i == 3 {
            voice_enabled && (show || eff_voice_listening)
        } else {
            show
        };
        if want {
            any_visible = true;
        }
        if slot.visible != want && is_canon_ptr(slot.ptr) {
            unsafe {
                set_flag(base, slot.ptr, FLAG_VISIBLE, want);
                set_enabled(base, slot.ptr, want);
            }
            slot.visible = want;
            orient_need = true;
        }
    }
    if orient_need || (any_visible != (st.horiz_handle != 0xFFFF_FFFF)) {
        let _guard = SharedPromptGuard::lock();
        unsafe { set_horizontal_orientation(base, &mut st, any_visible) };
    }
    let want_left = any_visible && in_vehicle;
    if want_left && !st.anchored_left {
        let _guard = SharedPromptGuard::lock();
        unsafe { set_prompt_strip_left(base, &mut st, true) };
        st.anchored_left = true;
    } else if !wheel_ui_open && st.anchored_left {
        let _guard = SharedPromptGuard::lock();
        unsafe { set_prompt_strip_left(base, &mut st, false) };
        st.anchored_left = false;
    }
}

pub unsafe fn hide_all(base: usize) {
    let Ok(mut st) = STATE.try_lock() else { return };
    if !st.ok {
        return;
    }
    for slot in &mut st.slots {
        if slot.visible && is_canon_ptr(slot.ptr) {
            unsafe {
                set_flag(base, slot.ptr, FLAG_VISIBLE, false);
                set_enabled(base, slot.ptr, false);
            }
            slot.visible = false;
        }
    }
    if st.anchored_left {
        let _guard = SharedPromptGuard::lock();
        unsafe { set_prompt_strip_left(base, &mut st, false) };
        st.anchored_left = false;
    }
    if st.horiz_handle != 0xFFFF_FFFF {
        let _guard = SharedPromptGuard::lock();
        unsafe { set_horizontal_orientation(base, &mut st, false) };
    }
}
