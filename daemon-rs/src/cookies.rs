use rusqlite::{Connection, OpenFlags};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::log;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

pub fn find_newest_firefox_cookies() -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(home) = env::var("HOME") {
        roots.push(PathBuf::from(&home).join(".mozilla/firefox"));
        roots.push(PathBuf::from(&home).join("snap/firefox/common/.mozilla/firefox"));
        roots.push(
            PathBuf::from(&home)
                .join(".var/app/org.mozilla.firefox/.mozilla/firefox"),
        );
    }
    #[cfg(target_os = "windows")]
    if let Ok(appdata) = env::var("APPDATA") {
        roots.push(PathBuf::from(appdata).join("Mozilla/Firefox/Profiles"));
    }

    let mut best: Option<(SystemTime, PathBuf)> = None;
    for root in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let cand = entry.path().join("cookies.sqlite");
            if let Ok(meta) = fs::metadata(&cand) {
                if meta.is_file() {
                    let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
                    if best.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
                        best = Some((mtime, cand));
                    }
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

pub fn read_ytm_cookies(cookies_file: Option<&Path>, browser: &str) -> HashMap<String, String> {
    if let Some(cf) = cookies_file {
        let map = read_netscape_cookies(cf);
        if !map.is_empty() {
            return map;
        }
    }
    if browser.eq_ignore_ascii_case("firefox") || browser.is_empty() {
        if let Some(sqlite_path) = find_newest_firefox_cookies() {
            return read_firefox_sqlite_cookies(&sqlite_path);
        }
    }
    HashMap::new()
}

fn read_netscape_cookies(path: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(raw) = fs::read_to_string(path) else {
        return out;
    };
    for line in raw.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = l.split('\t').collect();
        if parts.len() >= 7 && parts[0].contains("youtube.com") {
            out.insert(parts[5].to_string(), parts[6].to_string());
        }
    }
    out
}

fn read_firefox_sqlite_cookies(src: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_base = env::temp_dir().join(format!("ytm_ck_{}_{}.sqlite", pid, seq));
    let tmp_wal = PathBuf::from(format!("{}-wal", tmp_base.display()));
    let tmp_shm = PathBuf::from(format!("{}-shm", tmp_base.display()));

    if let Err(e) = fs::copy(src, &tmp_base) {
        log(&format!("Firefox cookie copy error: {}", e));
        return out;
    }
    // Also copy WAL/SHM if Firefox currently has uncommitted cookie refreshes open
    let src_wal = PathBuf::from(format!("{}-wal", src.display()));
    let src_shm = PathBuf::from(format!("{}-shm", src.display()));
    let _ = fs::copy(&src_wal, &tmp_wal);
    let _ = fs::copy(&src_shm, &tmp_shm);

    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    match Connection::open_with_flags(&tmp_base, flags) {
        Ok(conn) => {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT name, value FROM moz_cookies WHERE host LIKE '%youtube.com'",
            ) {
                if let Ok(rows) = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                }) {
                    for row in rows.flatten() {
                        out.insert(row.0, row.1);
                    }
                }
            }
        }
        Err(e) => log(&format!("Firefox cookie sqlite error: {}", e)),
    }

    let _ = fs::remove_file(&tmp_base);
    let _ = fs::remove_file(&tmp_wal);
    let _ = fs::remove_file(&tmp_shm);
    out
}

pub fn build_sapisidhash_headers(
    cookies: &HashMap<String, String>,
    origin: &str,
) -> Option<(String, String)> {
    let sapisid = cookies
        .get("__Secure-3PAPISID")
        .or_else(|| cookies.get("SAPISID"))
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty())?;

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut hasher = Sha1::new();
    hasher.update(format!("{} {} {}", ts, sapisid, origin).as_bytes());
    let digest = hex_lower(&hasher.finalize());

    let cookie_hdr = cookies
        .iter()
        .map(|(k, v)| format!("{}={}", k, v))
        .collect::<Vec<_>>()
        .join("; ");

    Some((format!("SAPISIDHASH {}_{}", ts, digest), cookie_hdr))
}

pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0F) as usize] as char);
    }
    s
}
