//! Zero-detour Placed SRV linear 256x256 RGBA8 Radio Wheel emblem & live album cover swapper.
//!
//! Targets GTA VI's preloaded 256x256 UI tile `name64("audio_mix_vyb_01")` (`0xDBF1_9EAE_F93E_96F9`)
//! and rebinds ONLY its Placed SRV descriptor (`RVA_DESC_CREATE_PLACED_SRV`) to a low-40-bit UMA
//! buffer from a 4-slot ring — zero WinRT dependency (works identically on Windows & Linux/Proton),
//! zero mip-slot allocations, and zero GPU in-flight overwrites!

use std::sync::Mutex;

use crate::mem::{is_canon_ptr, is_readable, is_writable, log_line};

pub const YT_MUSIC_ICON_KEY: u64 = 0xDBF1_9EAE_F93E_96F9; // name64("audio_mix_vyb_01")
pub const COVER_W: u32 = 256;
pub const COVER_H: u32 = 256;
pub const COVER_BYTES: usize = (COVER_W as usize) * (COVER_H as usize) * 4;

const RVA_TEX_MIP_FIND_TEXINFO: usize = 0x04F6_6AC0;
const RVA_TEX_MIP_SLOTS: usize = 0x09C3_E108;
const RVA_DESC_CREATE_PLACED_SRV: usize = 0x04EC_C800;
const RVA_ALLOC_ALIGNED: usize = 0x04D9_C140;
const DXGI_FORMAT_R8G8B8A8_UNORM: u32 = 28;
const RING_SLOTS: usize = 4;

static DEFAULT_LOGO_RGBA: &[u8] = include_bytes!("../../assets/yt_music_logo.rgba");

#[repr(C)]
struct TexInfo {
    _pad: [u8; 6],
    slot_idx: u16,
}

#[repr(C)]
struct TexMipSlot {
    grc_texture: usize,
    _rest: u64,
}

#[repr(C)]
struct ResourceDesc {
    dimension: u32,
    alignment: u64,
    width: u64,
    height: u32,
    depth_or_array_size: u16,
    mip_levels: u16,
    format: u32,
    sample_count: u32,
    sample_quality: u32,
    layout: u32,
    flags: u32,
}

struct CoverState {
    pending: Option<Option<(u64, Vec<u8>)>>,
    logo_buf: usize,
    ring_bufs: [usize; RING_SLOTS],
    ring_next: usize,
    active_hash: u64,
    active_buf: usize,
    last_srv_slot: u64,
}

static STATE: Mutex<CoverState> = Mutex::new(CoverState {
    pending: None,
    logo_buf: 0,
    ring_bufs: [0; RING_SLOTS],
    ring_next: 0,
    active_hash: 0,
    active_buf: 0,
    last_srv_slot: 0,
});

#[inline]
fn is_valid_uma(addr: usize, len: usize) -> bool {
    addr > 0x10000 && (addr as u64) < (1u64 << 40) && is_writable(addr, len)
}

unsafe fn alloc_uma_256(base: usize) -> usize {
    let alloc_aligned: unsafe extern "system" fn(usize, usize) -> *mut u8 =
        unsafe { std::mem::transmute(base + RVA_ALLOC_ALIGNED) };
    let dst = unsafe { alloc_aligned(256, COVER_BYTES) } as usize;
    if is_valid_uma(dst, COVER_BYTES) {
        dst
    } else {
        0
    }
}

unsafe fn apply_linear_srv(base: usize, srv_slot: u64, buf_addr: usize) {
    if !is_canon_ptr(base) || srv_slot == 0 || !is_valid_uma(buf_addr, COVER_BYTES) {
        return;
    }
    let rdesc = ResourceDesc {
        dimension: 3, // TEXTURE2D
        alignment: 0,
        width: COVER_W as u64,
        height: COVER_H,
        depth_or_array_size: 1,
        mip_levels: 1,
        format: DXGI_FORMAT_R8G8B8A8_UNORM,
        sample_count: 1,
        sample_quality: 0,
        layout: 1, // ROW_MAJOR -> linear
        flags: 0,
    };
    let mut vdesc = [0u32; 16];
    vdesc[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    vdesc[1] = 4;      // D3D12_SRV_DIMENSION_TEXTURE2D
    vdesc[2] = 0x1688; // D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING
    vdesc[5] = 1;      // MipLevels = 1
    vdesc[10] = buf_addr as u32;
    vdesc[11] = ((buf_addr as u64) >> 32) as u32;
    vdesc[15] = 3;

    let create_srv: unsafe extern "system" fn(*const ResourceDesc, *const [u32; 16], u64) =
        unsafe { std::mem::transmute(base + RVA_DESC_CREATE_PLACED_SRV) };
    unsafe { create_srv(&rdesc, &vdesc, srv_slot) };
}

/// Queue a new 256x256 RGBA8 album cover (`Some((hash, rgba))`) or restore the built-in
/// YouTube Music wheel emblem (`None`). Thread-safe.
pub fn set_cover(cover: Option<(u64, Vec<u8>)>) {
    if let Some((_, ref px)) = cover {
        if px.len() != COVER_BYTES {
            return;
        }
    }
    if let Ok(mut g) = STATE.lock() {
        g.pending = Some(cover);
    }
}

/// Polls `audio_mix_vyb_01` and binds either the active album cover or built-in YT Music logo.
pub unsafe fn tick(base: usize) {
    if !is_canon_ptr(base) || !is_readable(base + RVA_TEX_MIP_SLOTS, 8) {
        return;
    }
    let slots_base = unsafe { *((base + RVA_TEX_MIP_SLOTS) as *const usize) };
    if !is_canon_ptr(slots_base) {
        return;
    }
    let Ok(mut st) = STATE.try_lock() else {
        return;
    };

    let find_info: unsafe extern "system" fn(u64) -> *const TexInfo =
        unsafe { std::mem::transmute(base + RVA_TEX_MIP_FIND_TEXINFO) };
    let info = unsafe { find_info(YT_MUSIC_ICON_KEY) };
    let info_addr = info as usize;
    if !is_canon_ptr(info_addr) || !is_readable(info_addr, std::mem::size_of::<TexInfo>()) {
        return;
    }
    let slot_idx = unsafe { (*info).slot_idx } as usize;
    let Some(slot_addr) = slots_base.checked_add(slot_idx * std::mem::size_of::<TexMipSlot>()) else {
        return;
    };
    if !is_readable(slot_addr, std::mem::size_of::<TexMipSlot>()) {
        return;
    }
    let slot = unsafe { &*(slot_addr as *const TexMipSlot) };
    let tex = slot.grc_texture;
    if !is_canon_ptr(tex) || !is_readable(tex, 0x48) {
        st.last_srv_slot = 0;
        return;
    }
    let srv_ptr = unsafe { *((tex + 0x28) as *const usize) };
    if !is_canon_ptr(srv_ptr) || !is_readable(srv_ptr, 0x20) {
        st.last_srv_slot = 0;
        return;
    }
    let srv_slot = unsafe { *((srv_ptr + 0x18) as *const u64) };
    if srv_slot == 0 {
        st.last_srv_slot = 0;
        return;
    }

    // Lazily populate the built-in YouTube Music emblem buffer once
    if !is_valid_uma(st.logo_buf, COVER_BYTES) && DEFAULT_LOGO_RGBA.len() == COVER_BYTES {
        let buf = unsafe { alloc_uma_256(base) };
        if buf != 0 {
            unsafe {
                std::ptr::copy_nonoverlapping(DEFAULT_LOGO_RGBA.as_ptr(), buf as *mut u8, COVER_BYTES);
            }
            st.logo_buf = buf;
            if st.active_buf == 0 {
                st.active_buf = buf;
            }
        }
    }

    if let Some(req) = st.pending.take() {
        match req {
            Some((hash, rgba)) => {
                if hash != 0 && hash == st.active_hash && st.active_buf != 0 && st.last_srv_slot == srv_slot {
                    return;
                }
                let idx = st.ring_next % RING_SLOTS;
                let mut buf = st.ring_bufs[idx];
                if !is_valid_uma(buf, COVER_BYTES) {
                    buf = unsafe { alloc_uma_256(base) };
                    if buf == 0 {
                        return;
                    }
                    st.ring_bufs[idx] = buf;
                }
                st.ring_next = (idx + 1) % RING_SLOTS;
                unsafe {
                    std::ptr::copy_nonoverlapping(rgba.as_ptr(), buf as *mut u8, COVER_BYTES);
                    apply_linear_srv(base, srv_slot, buf);
                }
                st.active_hash = hash;
                st.active_buf = buf;
                st.last_srv_slot = srv_slot;
                log_line(&format!(
                    "[cover] Bound live album art (hash={hash:016x}, ring={idx}, srv={srv_slot:#x})"
                ));
                return;
            }
            None => {
                st.active_hash = 0;
                st.active_buf = st.logo_buf;
                if st.active_buf != 0 {
                    unsafe { apply_linear_srv(base, srv_slot, st.active_buf) };
                    st.last_srv_slot = srv_slot;
                }
                return;
            }
        }
    }

    // Re-bind active cover/emblem if GTA VI reloaded the UI texture tile onto a new SRV slot
    if st.active_buf != 0 && st.last_srv_slot != srv_slot {
        unsafe { apply_linear_srv(base, srv_slot, st.active_buf) };
        st.last_srv_slot = srv_slot;
        log_line(&format!(
            "[cover] Bound YT MUSIC wheel icon (hash={:#018x}, srv={srv_slot:#x})",
            st.active_hash
        ));
    }
}
