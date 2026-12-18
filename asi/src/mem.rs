//! Safe memory probing, near-2GB RWX cave allocation, atomic code patching,
//! RAGE9 static TLS initialization, and file logging for `yt_music_radio.asi`.

use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualFree, VirtualProtect, VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT,
    MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE,
    PAGE_WRITECOPY,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const RVA_FN_TLS_INIT: usize = 0x055D_B994;
const RVA_G_TLS_INDEX: usize = 0x06E0_8B2C;

pub static IMAGE_BASE: AtomicUsize = AtomicUsize::new(0);
static LOG_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);
static LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn init_log(path: PathBuf) {
    if let Ok(mut g) = LOG_PATH.lock() {
        *g = Some(path);
    }
}

pub fn log_line(msg: &str) {
    let _g = LOG_LOCK.lock();
    let path = LOG_PATH
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(|| PathBuf::from("yt_music_radio.log"));
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{msg}");
    }
}

#[inline]
pub fn wall_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[inline]
pub fn is_canon_ptr(p: usize) -> bool {
    p >= 0x10000 && p < 0x0000_8000_0000_0000
}

pub fn is_readable(addr: usize, len: usize) -> bool {
    if !is_canon_ptr(addr) || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut cur = addr;
    while cur < end {
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let got = unsafe {
            VirtualQuery(
                cur as *const c_void,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if got == 0 || mbi.State != MEM_COMMIT {
            return false;
        }
        let prot = mbi.Protect;
        if (prot & (PAGE_GUARD | PAGE_NOACCESS)) != 0 {
            return false;
        }
        let ok = (prot
            & (PAGE_READONLY
                | PAGE_READWRITE
                | PAGE_WRITECOPY
                | PAGE_EXECUTE
                | PAGE_EXECUTE_READ
                | PAGE_EXECUTE_READWRITE
                | PAGE_EXECUTE_WRITECOPY))
            != 0;
        if !ok {
            return false;
        }
        let next = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
        if next <= cur {
            return false;
        }
        cur = next;
    }
    true
}

pub fn is_writable(addr: usize, len: usize) -> bool {
    if !is_canon_ptr(addr) || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut cur = addr;
    while cur < end {
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let got = unsafe {
            VirtualQuery(
                cur as *const c_void,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if got == 0 || mbi.State != MEM_COMMIT {
            return false;
        }
        let prot = mbi.Protect;
        if (prot & (PAGE_GUARD | PAGE_NOACCESS)) != 0 {
            return false;
        }
        let ok = (prot & (PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY)) != 0;
        if !ok {
            return false;
        }
        let next = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
        if next <= cur {
            return false;
        }
        cur = next;
    }
    true
}

pub unsafe fn patch_bytes(base: usize, rva: usize, expected: &[u8], replacement: &[u8]) -> bool {
    if expected.len() != replacement.len() || expected.is_empty() {
        return false;
    }
    let addr = base + rva;
    if !is_readable(addr, expected.len()) {
        return false;
    }
    let cur = unsafe { std::slice::from_raw_parts(addr as *const u8, expected.len()) };
    if cur == replacement {
        return true;
    }
    if cur != expected {
        return false;
    }
    let mut old = 0u32;
    if unsafe { VirtualProtect(addr as *const c_void, replacement.len(), PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
        return false;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(replacement.as_ptr(), addr as *mut u8, replacement.len());
        let mut dummy = 0u32;
        let _ = VirtualProtect(addr as *const c_void, replacement.len(), old, &mut dummy);
        let _ = FlushInstructionCache(GetCurrentProcess(), addr as *const c_void, replacement.len());
    }
    true
}

pub unsafe fn write_vtable_slot(slot_addr: usize, new_fn: usize) -> bool {
    if !is_readable(slot_addr, 8) {
        return false;
    }
    let mut old = 0u32;
    if unsafe { VirtualProtect(slot_addr as *const c_void, 8, PAGE_READWRITE, &mut old) } == 0 {
        return false;
    }
    unsafe {
        *(slot_addr as *mut usize) = new_fn;
        let mut dummy = 0u32;
        let _ = VirtualProtect(slot_addr as *const c_void, 8, old, &mut dummy);
    }
    true
}

pub fn alloc_near_2gb_cave(base: usize, site_addr: usize) -> usize {
    const GRAN: usize = 0x0001_0000;
    let site_next = (site_addr + 5) as i128;

    let up_start = (base.saturating_add(0x0C00_0000) + (GRAN - 1)) & !(GRAN - 1);
    let mut addr = up_start;
    let mut step = GRAN;
    for _ in 0..4096 {
        let p = unsafe {
            VirtualAlloc(
                addr as *const c_void,
                0x1000,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            )
        };
        if !p.is_null() {
            let pa = p as usize;
            let rel = (pa as i128) - site_next;
            if rel >= i32::MIN as i128 && rel <= i32::MAX as i128 {
                return pa;
            }
            unsafe {
                let _ = VirtualFree(p, 0, MEM_RELEASE);
            }
        }
        if addr.saturating_sub(up_start) >= 0x0200_0000 {
            step = 0x0010_0000;
        }
        addr = addr.saturating_add(step);
    }

    let dn_start = base.saturating_sub(0x0010_0000) & !(GRAN - 1);
    let mut addr = dn_start;
    step = GRAN;
    for _ in 0..4096 {
        if addr < 0x1000_0000 {
            break;
        }
        let p = unsafe {
            VirtualAlloc(
                addr as *const c_void,
                0x1000,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            )
        };
        if !p.is_null() {
            let pa = p as usize;
            let rel = (pa as i128) - site_next;
            if rel >= i32::MIN as i128 && rel <= i32::MAX as i128 {
                return pa;
            }
            unsafe {
                let _ = VirtualFree(p, 0, MEM_RELEASE);
            }
        }
        if dn_start.saturating_sub(addr) >= 0x0200_0000 {
            step = 0x0010_0000;
        }
        if addr < step {
            break;
        }
        addr -= step;
    }
    0
}

/// Initializes GTA VI's static TLS slot for a mod-owned background thread before invoking
/// RAGE9 engine allocators or texture/prompt APIs.
pub unsafe fn tls_ready(base: usize) {
    thread_local! {
        static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if DONE.with(|d| d.replace(true)) {
        return;
    }
    if !is_readable(base + RVA_G_TLS_INDEX, 4) || !is_readable(base + RVA_FN_TLS_INIT, 4) {
        return;
    }
    let tls_array: usize;
    unsafe {
        std::arch::asm!("mov {}, gs:[0x58]", out(reg) tls_array, options(nostack, readonly, preserves_flags));
    }
    let idx = unsafe { *((base + RVA_G_TLS_INDEX) as *const u32) } as usize;
    let slot = tls_array.wrapping_add(idx * 8);
    let block = if is_readable(slot, 8) {
        unsafe { *(slot as *const usize) }
    } else {
        0
    };
    let ready = is_canon_ptr(block) && is_readable(block + 8, 1) && unsafe { *((block + 8) as *const u8) } != 0;
    if !ready {
        let init_fn: unsafe extern "system" fn() -> usize =
            unsafe { std::mem::transmute(base + RVA_FN_TLS_INIT) };
        let _ = unsafe { init_fn() };
    }
}
