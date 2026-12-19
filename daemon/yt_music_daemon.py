#!/usr/bin/env python3
"""
GTA VI Native Radio Station Daemon: YT MUSIC (Personal YouTube Music Feeds)
Streams your real YouTube Music feeds (My Supermix, Replay Mix, Listen Again,
Liked Music) or public mixes via yt-dlp + ffmpeg as live 48 kHz stereo S16LE
PCM into GTA VI's native 3D audio mixer (`yt_music_radio.asi`).

Works identically on Windows and Linux / Steam Deck (GE-Proton / Wine / VODKA / Larp).

Ports (loopback only):
  - TCP  127.0.0.1:8793 -> Raw 48000 Hz stereo S16LE PCM stream (only streams when tuned)
  - HTTP 127.0.0.1:8794 -> Control, metadata & live 256x256 RGBA8 album cover API:
      GET  /meta            -> plain text lines: title / artist / feed / gen / playing / art_hash
      GET  /art             -> 256x256 RGBA8 (262144 bytes) live album cover for the Radio Wheel
      GET  /state           -> JSON status
      POST /tuned?on=1|0    -> inform daemon whether player is tuned to YT MUSIC
      POST /pause?on=1|0    -> freeze/resume stream on exact beat (Pause Menu / Map)
      POST /next            -> skip to next track (instant via RAM pre-buffer)
      POST /prev            -> previous track (instant via RAM pre-buffer)
      POST /feed[?idx=N]    -> cycle feed (My Supermix / Replay Mix / Listen Again / Liked Music)
      POST /shuffle         -> shuffle current feed queue
      POST /voice?on=1|0    -> start/stop push-to-talk Voice Search
      POST /search?q=...    -> search YouTube Music & start Song Radio
"""

import array
import collections
import hashlib
import http.server
import io
import json
import math
import os
import random
import re
import shutil
import signal
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import wave

try:
    from PIL import Image, ImageDraw
except Exception:
    Image = None
    ImageDraw = None

try:
    import tomllib
except Exception:
    try:
        import tomli as tomllib  # type: ignore
    except Exception:
        tomllib = None

def _load_toml_config() -> tuple[dict, str]:
    """Read optional yt_music_radio.toml next to the script or its parent directory."""
    here = os.path.dirname(os.path.abspath(__file__))
    candidates = [
        os.path.join(here, "yt_music_radio.toml"),
        os.path.join(os.path.dirname(here), "yt_music_radio.toml"),
        os.path.join(os.getcwd(), "yt_music_radio.toml"),
    ]
    for p in candidates:
        if not os.path.isfile(p):
            continue
        cfg_dir = os.path.dirname(os.path.abspath(p))
        if tomllib is not None:
            try:
                with open(p, "rb") as f:
                    data = tomllib.load(f)
                radio = data.get("radio", data) if isinstance(data, dict) else {}
                if isinstance(radio, dict):
                    return radio, cfg_dir
            except Exception:
                pass
        cfg: dict = {}
        try:
            with open(p, "r", encoding="utf-8") as f:
                for raw in f:
                    line = raw.split("#", 1)[0].strip()
                    if "=" not in line:
                        continue
                    k, v = [x.strip() for x in line.split("=", 1)]
                    v = v.strip('"').strip("'")
                    cfg[k] = v
            return cfg, cfg_dir
        except Exception:
            pass
    return {}, here


def _as_bool(val, default: bool = True) -> bool:
    if isinstance(val, bool):
        return val
    if val is None:
        return default
    return str(val).strip().lower() not in ("0", "false", "no", "off", "")


def _detect_browser(pref: str) -> str:
    p = (pref or "").strip().lower()
    if p in ("none", "off", "false"):
        return ""
    if p and p != "auto":
        return p
    import glob
    # 1. Check Firefox profiles (Linux, Flatpak, Windows)
    ff_globs = [
        os.path.expanduser("~/.mozilla/firefox/*/cookies.sqlite"),
        os.path.expanduser("~/.var/app/org.mozilla.firefox/.mozilla/firefox/*/cookies.sqlite"),
    ]
    appdata = os.environ.get("APPDATA", "")
    if appdata:
        ff_globs.append(os.path.join(appdata, "Mozilla", "Firefox", "Profiles", "*", "cookies.sqlite"))
    for g in ff_globs:
        if glob.glob(g):
            return "firefox"
    # 2. Check Chromium-family profiles (Linux + Windows)
    local_app = os.environ.get("LOCALAPPDATA", "")
    checks = [
        ("chrome", [os.path.expanduser("~/.config/google-chrome"), os.path.join(local_app, "Google", "Chrome", "User Data") if local_app else ""]),
        ("brave", [os.path.expanduser("~/.config/BraveSoftware/Brave-Browser"), os.path.join(local_app, "BraveSoftware", "Brave-Browser", "User Data") if local_app else ""]),
        ("edge", [os.path.expanduser("~/.config/microsoft-edge"), os.path.join(local_app, "Microsoft", "Edge", "User Data") if local_app else ""]),
        ("chromium", [os.path.expanduser("~/.config/chromium")]),
    ]
    for name, dirs in checks:
        if any(d and os.path.isdir(d) for d in dirs):
            return name
    return ""


def _resolve_cookies_file(raw_path: str, cfg_dir: str) -> str:
    p = (raw_path or "").strip()
    if not p:
        return ""
    p = os.path.expanduser(p)
    if not os.path.isabs(p):
        p = os.path.join(cfg_dir, p)
    return p if os.path.isfile(p) else ""


_CFG, _CFG_DIR = _load_toml_config()
PCM_HOST = "127.0.0.1"
PCM_PORT = int(os.environ.get("GTAVI_YT_PCM_PORT", _CFG.get("pcm_port", 8793)))
HTTP_PORT = int(os.environ.get("GTAVI_YT_HTTP_PORT", _CFG.get("http_port", 8794)))
COOKIES_FILE = _resolve_cookies_file(os.environ.get("GTAVI_YT_COOKIES_FILE", str(_CFG.get("cookies_file", ""))), _CFG_DIR)
BROWSER = _detect_browser(os.environ.get("GTAVI_YT_BROWSER", str(_CFG.get("browser", "auto"))))
ENABLE_ALBUM_ART = _as_bool(_CFG.get("album_art", True), True)
ENABLE_SPONSORBLOCK = _as_bool(_CFG.get("sponsorblock", True), True)
ENABLE_VOICE_SEARCH = _as_bool(_CFG.get("voice_search", True), True)
STT_BACKEND = os.environ.get("GTAVI_YT_STT_BACKEND", str(_CFG.get("stt_backend", "auto"))).strip().lower()
STT_URL = os.environ.get("GTAVI_YT_STT_URL", str(_CFG.get("stt_url", ""))).strip()
STT_LANG = os.environ.get("GTAVI_YT_STT_LANG", str(_CFG.get("stt_lang", ""))).strip()
SAMPLE_RATE = 48000
CHANNELS = 2
BYTES_PER_FRAME = CHANNELS * 2
# 50 ms PCM packet = 2400 frames = 9600 bytes
CHUNK_BYTES = (SAMPLE_RATE * BYTES_PER_FRAME * 50) // 1000


def _ytdlp_cmd() -> list[str]:
    if shutil.which("yt-dlp"):
        return ["yt-dlp"]
    return [sys.executable, "-m", "yt_dlp"]


def _win_subprocess_kwargs(low_prio: bool = False) -> dict:
    if os.name != "nt":
        return {}
    flags = getattr(subprocess, "CREATE_NO_WINDOW", 0x08000000)
    if low_prio:
        flags |= getattr(subprocess, "BELOW_NORMAL_PRIORITY_CLASS", 0x00004000)
    return {"creationflags": flags}


def _ytdlp_cookie_args() -> list[str]:
    if COOKIES_FILE:
        return ["--cookies", COOKIES_FILE]
    if BROWSER:
        return ["--cookies-from-browser", BROWSER]
    return []


def _parse_custom_playlists(raw) -> list[tuple[str, str]]:
    if not raw:
        return []
    items = raw if isinstance(raw, list) else [x.strip() for x in str(raw).split(",") if x.strip()]
    out: list[tuple[str, str]] = []
    for i, entry in enumerate(items, 1):
        s = str(entry).strip()
        if not s:
            continue
        if "|" in s:
            label, url = [x.strip() for x in s.split("|", 1)]
        else:
            label, url = f"Playlist {i}", s
        if url.startswith(("http://", "https://")):
            out.append((label or f"Playlist {i}", f"url:{url}"))
    return out


_CUSTOM_FEEDS = _parse_custom_playlists(_CFG.get("playlists", []))
_BUILTIN_FEEDS = [
    ("My Supermix", "ytm:supermix"),
    ("Replay Mix", "ytm:replay"),
    ("Listen Again", "ytm:listen_again"),
    ("Liked Music", "ytm:liked"),
]
_PUBLIC_FALLBACK_FEEDS = [
    ("Top Hits (Public)", "url:https://music.youtube.com/playlist?list=RDCLAK5uy_kmPRjHDECIcuVwnKsx2Ng7fyNgFKWNJFs"),
    ("Global Top 100 (Public)", "url:https://music.youtube.com/playlist?list=PL4fGSI1pDJn6puJdseH2Rt9sMvt9E2M4i"),
]
# Custom playlists appear first if configured; if no cookies exist, fall back cleanly to public mixes
if COOKIES_FILE or BROWSER:
    FEEDS = _CUSTOM_FEEDS + _BUILTIN_FEEDS
elif _CUSTOM_FEEDS:
    FEEDS = _CUSTOM_FEEDS
else:
    FEEDS = list(_PUBLIC_FALLBACK_FEEDS)


def _read_ytm_cookies() -> dict[str, str]:
    import glob
    import http.cookiejar
    import shutil
    import sqlite3
    import tempfile

    # 1. Explicit Netscape cookies.txt (best for Windows Chrome/Edge where SQLite DB is DPAPI-locked!)
    if COOKIES_FILE:
        try:
            jar = http.cookiejar.MozillaCookieJar()
            jar.load(COOKIES_FILE, ignore_discard=True, ignore_expires=True)
            out = {c.name: c.value for c in jar if "youtube.com" in (c.domain or "")}
            if out:
                return out
        except Exception as ex:
            log(f"cookies.txt read error: {ex}")

    # 2. Firefox SQLite profiles (Linux, Flatpak, Windows)
    if BROWSER == "firefox":
        globs = [
            os.path.expanduser("~/.mozilla/firefox/*/cookies.sqlite"),
            os.path.expanduser("~/.var/app/org.mozilla.firefox/.mozilla/firefox/*/cookies.sqlite"),
        ]
        appdata = os.environ.get("APPDATA", "")
        if appdata:
            globs.append(os.path.join(appdata, "Mozilla", "Firefox", "Profiles", "*", "cookies.sqlite"))
        profiles = []
        for g in globs:
            profiles.extend(glob.glob(g))
        profiles.sort(key=lambda p: os.path.getmtime(p), reverse=True)
        if not profiles:
            return {}
        fd, tmp = tempfile.mkstemp(prefix="ytm_ck_", suffix=".sqlite")
        os.close(fd)
        try:
            shutil.copy2(profiles[0], tmp)
            conn = sqlite3.connect(tmp)
            cookies = {
                n: v
                for n, v in conn.execute(
                    "SELECT name, value FROM moz_cookies WHERE host LIKE '%youtube.com'"
                )
            }
            conn.close()
            return cookies
        except Exception as ex:
            log(f"Firefox cookie read error: {ex}")
            return {}
        finally:
            try:
                os.remove(tmp)
            except Exception:
                pass
    elif BROWSER:
        # 3. Chromium-family fallback via yt-dlp's cookie extractor (if installed & unlocked)
        try:
            from yt_dlp.cookies import extract_cookies_from_browser  # type: ignore
            jar = extract_cookies_from_browser(BROWSER)
            out = {c.name: c.value for c in jar if "youtube.com" in (c.domain or "")}
            if out:
                return out
        except Exception:
            pass
    return {}


def _ytm_browse(browse_id: str) -> dict | None:
    import hashlib
    import urllib.request

    cookies = _read_ytm_cookies()
    sapisid = cookies.get("__Secure-3PAPISID") or cookies.get("SAPISID") or ""
    if not sapisid:
        return None
    ts = str(int(time.time()))
    origin = "https://music.youtube.com"
    digest = hashlib.sha1(f"{ts} {sapisid} {origin}".encode()).hexdigest()
    cookie_hdr = "; ".join(f"{k}={v}" for k, v in cookies.items())
    req = urllib.request.Request(
        "https://music.youtube.com/youtubei/v1/browse?prettyPrint=false",
        data=json.dumps({
            "context": {
                "client": {
                    "clientName": "WEB_REMIX",
                    "clientVersion": "1.20261101.01.00",
                    "hl": "en",
                }
            },
            "browseId": browse_id,
        }).encode("utf-8"),
        headers={
            "Content-Type": "application/json",
            "Origin": origin,
            "Referer": origin + "/",
            "Cookie": cookie_hdr,
            "Authorization": f"SAPISIDHASH {ts}_{digest}",
            "X-Goog-AuthUser": "0",
            "User-Agent": "Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=15) as r:
            return json.loads(r.read())
    except Exception as ex:
        log(f"YTM browse({browse_id}) error: {ex}")
        return None


def _ytm_extract_home_items(data: dict) -> tuple[str | None, list[tuple[str, str, str]]]:
    """Extracts Replay Mix playlist ID and 'Listen again' songs straight from music.youtube.com Home."""
    replay_pl = None
    listen_again: list[tuple[str, str, str]] = []

    def walk(obj, shelf=""):
        nonlocal replay_pl
        if isinstance(obj, dict):
            if "musicCarouselShelfRenderer" in obj:
                sh = obj["musicCarouselShelfRenderer"]
                hdr = sh.get("header", {}).get("musicCarouselShelfBasicHeaderRenderer", {})
                st = "".join(r.get("text", "") for r in hdr.get("title", {}).get("runs", []))
                for item in sh.get("contents", []):
                    walk(item, st)
                return
            if "musicTwoRowItemRenderer" in obj:
                it = obj["musicTwoRowItemRenderer"]
                title = "".join(r.get("text", "") for r in it.get("title", {}).get("runs", []))
                sub = "".join(r.get("text", "") for r in it.get("subtitle", {}).get("runs", []))
                nav = it.get("navigationEndpoint", {})
                pl = (
                    nav.get("watchPlaylistEndpoint", {}).get("playlistId")
                    or nav.get("watchEndpoint", {}).get("playlistId")
                    or nav.get("browseEndpoint", {}).get("browseId")
                    or ""
                )
                vid = nav.get("watchEndpoint", {}).get("videoId") or ""
                if not vid and pl.startswith("RDAMVM") and len(pl) == 17:
                    vid = pl[6:]
                if title.lower() == "replay mix" and pl:
                    replay_pl = pl[2:] if pl.startswith("VL") else pl
                elif vid and len(vid) == 11 and title:
                    parts_sub = [p.strip() for p in sub.split("•") if p.strip()]
                    if parts_sub and parts_sub[0].lower() in ("song", "video", "single", "ep", "album"):
                        parts_sub = parts_sub[1:]
                    artist = parts_sub[0] if parts_sub else ""
                    listen_again.append((vid, title, artist))
            for v in obj.values():
                walk(v, shelf)
        elif isinstance(obj, list):
            for v in obj:
                walk(v, shelf)

    walk(data)
    return replay_pl, listen_again


_LOG_LOCK = threading.Lock()
_LOG_FILE_PATH = os.path.join(_CFG_DIR, "yt_music_daemon.log")


def log(msg: str):
    ts = time.strftime("%H:%M:%S")
    line = f"[YT_MUSIC {ts}] {msg}"
    if sys.stdout is not None:
        try:
            print(line, flush=True)
            return
        except Exception:
            pass
    with _LOG_LOCK:
        try:
            with open(_LOG_FILE_PATH, "a", encoding="utf-8") as f:
                f.write(line + "\n")
        except Exception:
            pass


def clean_title_artist(raw_title: str, raw_artist: str):
    title = (raw_title or "YouTube Music").strip()
    artist = (raw_artist or "").strip()
    if artist.endswith(" - Topic"):
        artist = artist[:-8].strip()
    # Strip noisy YouTube suffixes like "(Official Video)" / "[Official Audio]" / "(Lyrics)"
    title_clean = re.sub(
        r"\s*[\(\[](?:official\s*(?:music\s*)?(?:video|audio|hd\s*video|lyric\s*video|visualizer)|lyrics?|audio|hd|4k|visualizer|mv)[\)\]]",
        "",
        title,
        flags=re.IGNORECASE,
    ).strip()
    if not title_clean:
        title_clean = title
    # If title has "Artist - Track" and artist is missing or generic channel name, split cleanly
    if " - " in title_clean:
        left, right = title_clean.split(" - ", 1)
        left, right = left.strip(), right.strip()
        if left and right and (not artist or artist.lower() in ("none", "various artists") or len(left) <= 36):
            if not artist or left.lower() != right.lower():
                if not artist or artist.lower() not in title_clean.lower():
                    artist = left
                title_clean = right
    if not artist:
        artist = "YouTube Music"
    # Keep GTA VI radio wheel strings crisp & ASCII/UTF-8 safe
    return title_clean[:120], artist[:100]


SPONSORBLOCK_CATEGORIES = [
    "music_offtopic",
    "intro",
    "outro",
    "sponsor",
    "selfpromo",
    "interaction",
    "preview",
]
SPONSORBLOCK_URL = (
    "https://sponsor.ajay.app/api/skipSegments?categories="
    + urllib.parse.quote(json.dumps(SPONSORBLOCK_CATEGORIES))
    + "&videoID="
)


def fetch_sponsorblock_segments(video_id: str) -> tuple[list[tuple[float, float]], float]:
    """Fetch SponsorBlock non-music / intro / outro / sponsor skip ranges for a YouTube video."""
    if not video_id or len(video_id) != 11:
        return [], 0.0
    try:
        req = urllib.request.Request(
            SPONSORBLOCK_URL + urllib.parse.quote(video_id),
            headers={"User-Agent": "GTAVI-YTMusic-Radio/1.0"},
        )
        with urllib.request.urlopen(req, timeout=1.8) as resp:
            data = json.loads(resp.read().decode("utf-8", errors="replace"))
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return [], 0.0
        return [], 0.0
    except Exception:
        return [], 0.0

    raw_segs: list[tuple[float, float]] = []
    vid_dur = 0.0
    if isinstance(data, list):
        for item in data:
            if not isinstance(item, dict):
                continue
            if item.get("actionType", "skip") != "skip":
                continue
            seg = item.get("segment")
            if isinstance(seg, list) and len(seg) == 2:
                try:
                    s, e = float(seg[0]), float(seg[1])
                except (TypeError, ValueError):
                    continue
                if e > s + 0.35 and s >= 0.0:
                    raw_segs.append((s, e))
            d = item.get("videoDuration")
            if isinstance(d, (int, float)) and d > vid_dur:
                vid_dur = float(d)

    if not raw_segs:
        return [], vid_dur

    raw_segs.sort(key=lambda x: x[0])
    merged: list[tuple[float, float]] = [raw_segs[0]]
    for s, e in raw_segs[1:]:
        ps, pe = merged[-1]
        if s <= pe + 0.45:
            merged[-1] = (ps, max(pe, e))
        else:
            merged.append((s, e))
    return merged, vid_dur


def build_ffmpeg_cmd_with_skips(
    stream_url: str,
    skips: list[tuple[float, float]],
    video_dur: float,
) -> tuple[list[str], str]:
    """Build an ffmpeg command that fast-seeks past intros, cuts mid-song skits, and trims outros."""
    seek_start = 0.0
    clip_end: float | None = None
    rem: list[tuple[float, float]] = list(skips)
    notes: list[str] = []

    # 1. Fast HTTP range seek past leading intro/skit (0 ms overhead!)
    if rem and rem[0][0] <= 2.5 and rem[0][1] > 1.0:
        cand = rem[0][1]
        if video_dur <= 0.0 or (video_dur - cand) >= 15.0:
            seek_start = cand
            notes.append(f"intro 0-{cand:.1f}s")
            rem.pop(0)

    # Shift remaining skip segments into post-seek coordinates
    shifted: list[tuple[float, float]] = []
    for s, e in rem:
        ns = max(0.0, s - seek_start)
        ne = e - seek_start
        if ne > ns + 0.4:
            shifted.append((ns, ne))

    eff_dur = (video_dur - seek_start) if video_dur > seek_start else 0.0

    # 2. Trim trailing outro/skit cleanly with gentle fade-out
    if shifted and eff_dur > 20.0 and shifted[-1][1] >= (eff_dur - 5.0):
        cand_end = shifted[-1][0]
        if cand_end >= 12.0:
            clip_end = cand_end
            notes.append(f"outro @{seek_start + cand_end:.1f}s")
            shifted.pop()

    # Keep only mid-song cuts strictly inside (0, clip_end)
    mid_cuts: list[tuple[float, float]] = []
    for s, e in shifted:
        if clip_end is not None and s >= clip_end - 0.5:
            continue
        if clip_end is not None and e >= clip_end - 0.5:
            clip_end = s
            notes.append(f"outro @{seek_start + s:.1f}s")
            continue
        mid_cuts.append((s, e))

    # Clean EBU R128 broadcast loudness normalization to -14 LUFS (exact match to GTA VI's vanilla radio stations!)
    norm_chain = "loudnorm=I=-14:TP=-1.5:LRA=11"
    cmd: list[str] = []
    if os.name != "nt" and shutil.which("nice"):
        cmd.extend(["nice", "-n", "19"])
    cmd.extend([
        "ffmpeg",
        "-hide_banner", "-loglevel", "error",
        "-probesize", "32768",
        "-analyzeduration", "200000",
        "-reconnect", "1",
        "-reconnect_streamed", "1",
        "-reconnect_delay_max", "5",
    ])
    if seek_start > 0.0:
        cmd.extend(["-ss", f"{seek_start:.3f}"])
    cmd.extend(["-i", stream_url, "-vn"])

    if mid_cuts:
        notes.append(f"{len(mid_cuts)} mid cut(s)")
        # Build kept intervals [0..s0], [e0..s1], ..., [e_{k-1}..clip_end/EOF]
        parts: list[str] = []
        labels: list[str] = []
        cur = 0.0
        idx = 0
        for s, e in mid_cuts:
            if s > cur + 0.25:
                lbl = f"p{idx}"
                parts.append(f"[0:a]atrim=start={cur:.3f}:end={s:.3f},asetpts=PTS-STARTPTS[{lbl}]")
                labels.append(f"[{lbl}]")
                idx += 1
            cur = max(cur, e)
        if clip_end is None or clip_end > cur + 0.25:
            lbl = f"p{idx}"
            if clip_end is not None:
                parts.append(f"[0:a]atrim=start={cur:.3f}:end={clip_end:.3f},asetpts=PTS-STARTPTS[{lbl}]")
            else:
                parts.append(f"[0:a]atrim=start={cur:.3f},asetpts=PTS-STARTPTS[{lbl}]")
            labels.append(f"[{lbl}]")
        if len(labels) == 1:
            fc = f"{parts[0]}; {labels[0]}{norm_chain}[out]"
        else:
            fc = "; ".join(parts) + f"; {''.join(labels)}concat=n={len(labels)}:v=0:a=1,{norm_chain}[out]"
        cmd.extend(["-filter_complex", fc, "-map", "[out]"])
    else:
        af_steps: list[str] = []
        if seek_start <= 0.0:
            # Trim dead-air silence at the very start without touching real musical fade-ins
            af_steps.append("silenceremove=start_periods=1:start_duration=0.15:start_threshold=-45dB")
        if clip_end is not None:
            cmd.extend(["-t", f"{clip_end:.3f}"])
            if clip_end > 2.0:
                af_steps.append(f"afade=t=out:st={clip_end - 0.35:.3f}:d=0.35")
        af_steps.append(norm_chain)
        cmd.extend(["-af", ",".join(af_steps)])

    cmd.extend([
        "-f", "s16le",
        "-ac", str(CHANNELS),
        "-ar", str(SAMPLE_RATE),
        "pipe:1",
    ])
    return cmd, (", ".join(notes) if notes else "")


ART_SIZE = 256
ART_INSET = 8
ART_INNER = ART_SIZE - ART_INSET * 2  # 240x240 centered inside 256x256
ART_RADIUS = 26
_ART_MASK = None


def _get_art_mask():
    global _ART_MASK
    if _ART_MASK is not None or Image is None or ImageDraw is None:
        return _ART_MASK
    # 4x supersampled rounded-square alpha mask for crisp anti-aliased wheel corners
    sc = 4
    m = Image.new("L", (ART_INNER * sc, ART_INNER * sc), 0)
    d = ImageDraw.Draw(m)
    d.rounded_rectangle(
        [0, 0, ART_INNER * sc - 1, ART_INNER * sc - 1],
        radius=ART_RADIUS * sc,
        fill=255,
    )
    _ART_MASK = m.resize((ART_INNER, ART_INNER), Image.Resampling.LANCZOS)
    return _ART_MASK


def _trim_letterbox(img):
    """Trim uniform black top/bottom bars commonly present on 4:3 YouTube thumbnails."""
    w, h = img.size
    if w < 64 or h < 64 or w <= h:
        return img
    gray = img.convert("L")
    px = gray.load()
    max_trim = h // 5
    top = 0
    while top < max_trim:
        row_sum = sum(px[x, top] for x in range(0, w, 4))
        if row_sum / (w / 4) > 12.0:
            break
        top += 1
    bot = 0
    while bot < max_trim:
        y = h - 1 - bot
        row_sum = sum(px[x, y] for x in range(0, w, 4))
        if row_sum / (w / 4) > 12.0:
            break
        bot += 1
    trim = min(top, bot)
    if trim >= 8 and (h - 2 * trim) >= 64:
        return img.crop((0, trim, w, h - trim))
    return img


def fetch_album_art_rgba(video_id: str, thumb_url: str | None = None) -> tuple[str, bytes] | None:
    """Download and decode track cover art into 256x256 RGBA8 (262144 bytes) with crisp rounded corners."""
    if Image is None or not video_id:
        return None
    urls: list[str] = []
    if thumb_url and thumb_url.startswith("http"):
        if "googleusercontent.com" in thumb_url:
            hi = re.sub(r"=w\d+-h\d+[^&?]*", "=w512-h512-l90-rj", thumb_url)
            urls.append(hi)
            if hi != thumb_url:
                urls.append(thumb_url)
        else:
            urls.append(thumb_url)
    # High-res square/standard YouTube thumbnail fallbacks
    urls.extend([
        f"https://i.ytimg.com/vi/{video_id}/sddefault.jpg",
        f"https://i.ytimg.com/vi/{video_id}/hqdefault.jpg",
        f"https://i.ytimg.com/vi/{video_id}/mqdefault.jpg",
    ])
    raw_bytes = None
    for u in urls:
        try:
            req = urllib.request.Request(u, headers={"User-Agent": "Mozilla/5.0"})
            with urllib.request.urlopen(req, timeout=4.5) as resp:
                if resp.status != 200:
                    continue
                data = resp.read(4 * 1024 * 1024)
                if len(data) < 2048:
                    continue
                raw_bytes = data
                break
        except Exception:
            continue
    if not raw_bytes:
        return None
    try:
        im = Image.open(io.BytesIO(raw_bytes)).convert("RGB")
        # YouTube returns a 120x90 grey placeholder when sddefault/maxres is missing
        if im.size[0] <= 120 and im.size[1] <= 90:
            return None
        im = _trim_letterbox(im)
        w, h = im.size
        side = min(w, h)
        left = (w - side) // 2
        top = (h - side) // 2
        sq = im.crop((left, top, left + side, top + side)).resize(
            (ART_INNER, ART_INNER), Image.Resampling.LANCZOS
        ).convert("RGBA")
        mask = _get_art_mask()
        if mask is not None:
            sq.putalpha(mask)
        canvas = Image.new("RGBA", (ART_SIZE, ART_SIZE), (0, 0, 0, 0))
        canvas.paste(sq, (ART_INSET, ART_INSET), sq)
        rgba = canvas.tobytes()
        if len(rgba) != ART_SIZE * ART_SIZE * 4:
            return None
        h_hex = hashlib.sha1(rgba).hexdigest()[:16]
        return h_hex, rgba
    except Exception:
        return None


class Track:
    __slots__ = ("video_id", "title", "artist", "duration", "stream_url", "url_ts", "failed_ts", "thumb_url")

    def __init__(self, video_id: str, title: str, artist: str, duration: float = 0.0, thumb_url: str | None = None):
        self.video_id = video_id
        self.title, self.artist = clean_title_artist(title, artist)
        self.duration = duration
        self.stream_url = None
        self.url_ts = 0.0
        self.failed_ts = 0.0
        self.thumb_url = thumb_url


class PrebufferedStream:
    """Starts ffmpeg ahead of time and buffers up to 4.0s (80 chunks) of decoded 48kHz PCM in RAM
    so Next/Prev skips and track-to-track transitions start in <50ms with zero cold-start wait."""

    MAX_CHUNKS = 80  # 4.0s @ 50ms/chunk (~768 KB)

    def __init__(self, video_id: str, cmd: list[str], sb_note: str):
        self.video_id = video_id
        self.sb_note = sb_note
        self.cond = threading.Condition()
        self.chunks: collections.deque[bytes] = collections.deque()
        self.eof = False
        self.closed = False
        self.err_text = ""
        self.proc: subprocess.Popen | None = subprocess.Popen(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            bufsize=CHUNK_BYTES * 2,
            **_win_subprocess_kwargs(low_prio=True),
        )
        self._reader = threading.Thread(target=self._read_loop, daemon=True)
        self._reader.start()

    def _read_loop(self):
        proc = self.proc
        if proc is None or proc.stdout is None:
            with self.cond:
                self.eof = True
                self.cond.notify_all()
            return
        try:
            while not self.closed:
                with self.cond:
                    while len(self.chunks) >= self.MAX_CHUNKS and not self.closed:
                        self.cond.wait(timeout=0.25)
                    if self.closed:
                        break
                buf = bytearray()
                while len(buf) < CHUNK_BYTES:
                    part = proc.stdout.read(CHUNK_BYTES - len(buf))
                    if not part:
                        break
                    buf.extend(part)
                if not buf:
                    break
                if len(buf) < CHUNK_BYTES:
                    buf.extend(b"\x00" * (CHUNK_BYTES - len(buf)))
                with self.cond:
                    self.chunks.append(bytes(buf))
                    self.cond.notify_all()
        except Exception as ex:
            self.err_text = str(ex)
        finally:
            try:
                if proc.stderr is not None:
                    raw_err = proc.stderr.read(4096)
                    if raw_err:
                        lines = [l.strip() for l in raw_err.decode("utf-8", errors="replace").splitlines() if l.strip()]
                        if lines:
                            self.err_text = lines[-1]
            except Exception:
                pass
            with self.cond:
                self.eof = True
                self.cond.notify_all()

    def pop_chunk(self, timeout: float = 0.15) -> bytes | None:
        deadline = time.monotonic() + timeout
        with self.cond:
            while not self.chunks and not self.eof and not self.closed:
                rem = deadline - time.monotonic()
                if rem <= 0:
                    return b""  # timed out, still alive
                self.cond.wait(timeout=rem)
            if self.chunks:
                ch = self.chunks.popleft()
                self.cond.notify_all()
                return ch
            return None  # EOF / closed

    def ready_chunks(self) -> int:
        with self.cond:
            return len(self.chunks)

    def close(self):
        with self.cond:
            self.closed = True
            self.cond.notify_all()
        proc = self.proc
        self.proc = None
        if proc is not None:
            if proc.poll() is None:
                try:
                    proc.terminate()
                    proc.wait(timeout=0.35)
                except Exception:
                    try:
                        proc.kill()
                    except Exception:
                        pass
            for pipe in (proc.stdout, proc.stderr):
                if pipe is not None:
                    try:
                        pipe.close()
                    except Exception:
                        pass
            try:
                proc.wait(timeout=0.35)
            except Exception:
                pass


class YtMusicRadio:
    def __init__(self):
        self.lock = threading.RLock()
        self.feed_idx = 0
        self.queue: list[Track] = []
        self.track_idx = 0
        self.track_gen = 1
        self.nav_seq = 1
        self.feed_req_seq = 0
        self.last_nav_dir = 1  # +1 = next/natural, -1 = prev (so broken tracks never bounce back!)
        self.tuned = False
        self.paused = False
        self.last_tuned_ts = 0.0
        self.playing = False
        self.loading_feed = False
        self.skip_event = threading.Event()
        self.tuned_event = threading.Event()
        self.pause_event = threading.Event()
        self.pause_event.set()
        self.active_stream: PrebufferedStream | None = None
        self.prebuf_lock = threading.Lock()
        self.prebuf: dict[str, PrebufferedStream] = {}
        self.pcm_clients: list[socket.socket] = []
        self.pcm_clients_lock = threading.Lock()
        self.voice_lock = threading.Lock()
        self.voice_listening = False
        self.voice_proc: subprocess.Popen | None = None
        self.voice_sd_stop: threading.Event | None = None
        self.voice_sd_thr: threading.Thread | None = None
        self.voice_wav_path: str | None = None
        self.voice_started_ts: float = 0.0
        self.voice_status: tuple[str, str] | None = None
        self.voice_status_until: float = 0.0
        self.custom_feed_label: str | None = None
        self._fw_model = None
        self.recent_ring: collections.deque[bytes] = collections.deque(maxlen=8)
        self.sb_cache: dict[str, tuple[list[tuple[float, float]], float]] = {}
        self.art_lock = threading.Lock()
        self.art_cache: collections.OrderedDict[str, tuple[str, bytes]] = collections.OrderedDict()
        self.art_pending: set[str] = set()
        self.liked_seed_id = "dQw4w9WgXcQ"
        self.stop_flag = False

        # Start initial feed fetch & streaming worker
        threading.Thread(target=self._initial_load, daemon=True).start()
        threading.Thread(target=self._stream_worker, daemon=True).start()
        threading.Thread(target=self._prefetch_worker, daemon=True).start()

    def _initial_load(self):
        self.load_feed(0, auto_play=False)

    def current_feed_name(self) -> str:
        return FEEDS[self.feed_idx][0]

    def current_track(self) -> Track | None:
        with self.lock:
            if 0 <= self.track_idx < len(self.queue):
                return self.queue[self.track_idx]
            return None

    def fetch_feed_tracks(self, idx: int) -> list[Track]:
        name, kind = FEEDS[idx]
        # 100% pure YouTube Music (music.youtube.com) feeds — ZERO regular YouTube videos!
        if kind == "ytm:listen_again":
            log(f"Fetching YouTube Music Home '{name}' via {BROWSER} cookies...")
            home = _ytm_browse("FEmusic_home")
            if home:
                _, items = _ytm_extract_home_items(home)
                tracks: list[Track] = []
                seen = set()
                for vid, title, artist in items:
                    if vid not in seen:
                        seen.add(vid)
                        tracks.append(Track(vid, title, artist, 0.0))
                if tracks:
                    # Also append a YouTube Music RDAMVM radio continuation off the first Listen Again song
                    seed = tracks[0].video_id
                    rad_url = f"https://music.youtube.com/watch?v={seed}&list=RDAMVM{seed}"
                    try:
                        r = subprocess.run(
                            [*_ytdlp_cmd(), *_ytdlp_cookie_args(), "--flat-playlist",
                             "--playlist-end", "25", "--dump-single-json", "--no-warnings", rad_url],
                            capture_output=True, text=True, timeout=25,
                            **_win_subprocess_kwargs(),
                        )
                        if r.returncode == 0 and r.stdout.strip():
                            for e in (json.loads(r.stdout).get("entries") or []):
                                vid = (e or {}).get("id") or ""
                                if len(vid) == 11 and vid not in seen:
                                    seen.add(vid)
                                    t = e.get("title") or ""
                                    a = e.get("artist") or e.get("uploader") or e.get("channel") or ""
                                    tracks.append(Track(vid, t, a, float(e.get("duration") or 0.0)))
                    except Exception:
                        pass
                    log(f"Loaded YouTube Music '{name}': {len(tracks)} tracks")
                    return tracks

        if kind.startswith("url:"):
            url = kind[4:]
        elif kind == "ytm:supermix":
            url = "https://music.youtube.com/playlist?list=RDTMAK5uy_kset8DisdE7LSD4TNjEVvrKRTmG7a56sY"
        elif kind == "ytm:replay":
            replay_pl = "RDTMAK5uy_nilrsVWxrKskY0ZUpVZ3zpB0u4LwWTVJ4"
            home = _ytm_browse("FEmusic_home")
            if home:
                found_pl, _ = _ytm_extract_home_items(home)
                if found_pl:
                    replay_pl = found_pl
            url = f"https://music.youtube.com/playlist?list={replay_pl}"
        else:
            url = "https://music.youtube.com/playlist?list=LM"

        ck_args = _ytdlp_cookie_args()
        cmd = [
            *_ytdlp_cmd(),
            *ck_args,
            "--flat-playlist",
            "--playlist-end", "60",
            "--dump-single-json",
            "--no-warnings",
            url,
        ]
        src_desc = "cookies.txt" if COOKIES_FILE else (f"{BROWSER} cookies" if BROWSER else "public")
        log(f"Fetching YouTube Music '{name}' ({src_desc})...")
        try:
            r = subprocess.run(cmd, capture_output=True, text=True, timeout=30, **_win_subprocess_kwargs())
            if r.returncode != 0 or not r.stdout.strip():
                # If a public/custom URL failed because browser cookies couldn't be unlocked (e.g. Windows DPAPI),
                # retry cookie-free automatically!
                if kind.startswith("url:") and ck_args:
                    r = subprocess.run(
                        [*_ytdlp_cmd(), "--flat-playlist", "--playlist-end", "60",
                         "--dump-single-json", "--no-warnings", url],
                        capture_output=True, text=True, timeout=30,
                        **_win_subprocess_kwargs(),
                    )
            if r.returncode != 0 or not r.stdout.strip():
                err = (r.stderr or "").strip().splitlines()[-1:]
                log(f"Feed '{name}' failed: {err}")
                return []
            data = json.loads(r.stdout)
            entries = data.get("entries") or []
            tracks: list[Track] = []
            seen = set()
            for e in entries:
                if not isinstance(e, dict):
                    continue
                vid = e.get("id") or ""
                if not vid or len(vid) != 11 or vid in seen:
                    continue
                dur = float(e.get("duration") or 0.0)
                seen.add(vid)
                t = e.get("title") or ""
                if t in ("[Deleted video]", "[Private video]"):
                    continue
                a = e.get("artist") or e.get("uploader") or e.get("channel") or ""
                tracks.append(Track(vid, t, a, dur))
            if kind == "ytm:liked" and tracks:
                self.liked_seed_id = tracks[0].video_id
            log(f"Loaded YouTube Music '{name}': {len(tracks)} tracks")
            return tracks
        except Exception as ex:
            log(f"Feed '{name}' error: {ex}")
            return []

    def _fetch_public_fallback(self) -> tuple[str, list[Track]]:
        for pub_name, pub_kind in _PUBLIC_FALLBACK_FEEDS:
            url = pub_kind[4:]
            log(f"Authenticated feed unavailable -> falling back to '{pub_name}' (cookie-free)...")
            try:
                r = subprocess.run(
                    [*_ytdlp_cmd(), "--flat-playlist", "--playlist-end", "60",
                     "--dump-single-json", "--no-warnings", url],
                    capture_output=True, text=True, timeout=30,
                    **_win_subprocess_kwargs(),
                )
                if r.returncode != 0 or not r.stdout.strip():
                    continue
                entries = json.loads(r.stdout).get("entries") or []
                tracks: list[Track] = []
                seen = set()
                for e in entries:
                    if not isinstance(e, dict):
                        continue
                    vid = e.get("id") or ""
                    if not vid or len(vid) != 11 or vid in seen:
                        continue
                    t = e.get("title") or ""
                    if t in ("[Deleted video]", "[Private video]"):
                        continue
                    seen.add(vid)
                    a = e.get("artist") or e.get("uploader") or e.get("channel") or ""
                    tracks.append(Track(vid, t, a, float(e.get("duration") or 0.0)))
                if tracks:
                    log(f"Loaded fallback '{pub_name}': {len(tracks)} tracks")
                    return pub_name, tracks
            except Exception as ex:
                log(f"Public fallback '{pub_name}' error: {ex}")
        return "", []

    def load_feed(self, idx: int, auto_play: bool = True):
        if not FEEDS:
            return
        idx = idx % len(FEEDS)
        my_req = 0
        if auto_play:
            with self.lock:
                self.feed_req_seq += 1
                my_req = self.feed_req_seq
                self.custom_feed_label = None
                self.loading_feed = True
                self.feed_idx = idx
                self.track_gen += 1
        tracks = self.fetch_feed_tracks(idx)
        fallback_label: str | None = None
        if not tracks and len(FEEDS) > 1:
            # Try Liked Music (if present) or next feed before falling back to public mixes
            liked_idx = next((i for i, f in enumerate(FEEDS) if f[1] == "ytm:liked"), (idx + 1) % len(FEEDS))
            if liked_idx != idx:
                tracks = self.fetch_feed_tracks(liked_idx)
        if not tracks:
            # If browser cookies failed (e.g. Windows Chrome/Edge DPAPI lock), fall back to public mixes
            # instead of leaving the station silent!
            pub_name, pub_tracks = self._fetch_public_fallback()
            if pub_tracks:
                tracks = pub_tracks
                fallback_label = pub_name
        with self.lock:
            if auto_play and my_req != self.feed_req_seq:
                return
            if auto_play:
                self.loading_feed = False
            if tracks:
                if fallback_label:
                    self.custom_feed_label = fallback_label
                if auto_play:
                    self.queue = tracks
                    self.track_idx = 0
                    self.track_gen += 1
                    self.nav_seq += 1
                    self.last_nav_dir = 1
                    self.recent_ring.clear()
                else:
                    # Silent background refresh: keep current playing track uninterrupted!
                    cur = self.current_track()
                    if cur is not None:
                        fresh = [t for t in tracks if t.video_id != cur.video_id]
                        self.queue = [cur] + fresh
                        self.track_idx = 0
                    else:
                        self.queue = tracks
                        self.track_idx = 0
        self._clear_all_prebufs()
        if auto_play:
            self._kill_active_stream()
            self.skip_event.set()

    def _is_track_healthy(self, tr: Track) -> bool:
        return tr.failed_ts == 0.0 or (time.time() - tr.failed_ts) > 600.0

    def _step_index_locked(self, direction: int) -> Track | None:
        n = len(self.queue)
        if n == 0:
            return None
        step = -1 if direction < 0 else 1
        for _ in range(n):
            self.track_idx = (self.track_idx + step) % n
            if self._is_track_healthy(self.queue[self.track_idx]):
                return self.queue[self.track_idx]
        # All tracks marked failed -> reset failure timestamps and pick next
        for t in self.queue:
            t.failed_ts = 0.0
        self.track_idx = (self.track_idx + step) % n
        return self.queue[self.track_idx]

    def resolve_stream_url(self, track: Track, force_cookies: bool = False) -> str | None:
        # YouTube CDN audio URLs stay valid for ~5 hours; cache for 90 min
        if not force_cookies and track.stream_url and (time.time() - track.url_ts) < 5400:
            return track.stream_url
        url = f"https://music.youtube.com/watch?v={track.video_id}"
        fmt = "bestaudio[protocol=https]/bestaudio/best"
        # Prefer fresh direct HTTPS audio cookie-free (fast, no PO-token SABR / broken deno n-challenge).
        # On 403 retry (`force_cookies=True`), bypass stale cache and try fresh `android_vr`/`ios` + default
        # cookie-free BEFORE falling back to browser cookies!
        ck_args = _ytdlp_cookie_args()
        ytd = _ytdlp_cmd()
        a_default = [
            *ytd, "-f", fmt, "--no-playlist", "--no-warnings",
            "--print", "%(artist,uploader,channel)s\t%(track,title)s\t%(url)s\t%(thumbnail)s", url,
        ]
        a_alt = [
            *ytd, "--extractor-args", "youtube:player_client=android_vr,ios,tv_embedded",
            "-f", fmt, "--no-playlist", "--no-warnings",
            "--print", "%(artist,uploader,channel)s\t%(track,title)s\t%(url)s\t%(thumbnail)s", url,
        ]
        attempts = [a_alt, a_default] if force_cookies else [a_default, a_alt]
        if ck_args:
            attempts.append(
                [*ytd, *ck_args, "--extractor-args", "youtube:player_client=tv_embedded,mweb,web",
                 "-f", fmt, "--no-playlist", "--no-warnings",
                 "--print", "%(artist,uploader,channel)s\t%(track,title)s\t%(url)s\t%(thumbnail)s", url]
            )
        for cmd in attempts:
            try:
                r = subprocess.run(cmd, capture_output=True, text=True, timeout=22, **_win_subprocess_kwargs())
                if r.returncode != 0 or not r.stdout.strip():
                    continue
                line = r.stdout.strip().splitlines()[-1]
                parts = line.split("\t")
                if len(parts) >= 3 and parts[2].startswith("http"):
                    meta_a = parts[0] if parts[0] != "NA" else track.artist
                    meta_t = parts[1] if parts[1] != "NA" else track.title
                    thumb = parts[3] if len(parts) >= 4 and parts[3].startswith("http") else None
                    t_clean, a_clean = clean_title_artist(meta_t, meta_a)
                    with self.lock:
                        track.title = t_clean
                        track.artist = a_clean
                        track.stream_url = parts[2]
                        track.url_ts = time.time()
                        if thumb and not track.thumb_url:
                            track.thumb_url = thumb
                        if self.current_track() is track:
                            self.track_gen += 1
                    self._ensure_art_async(track)
                    return parts[2]
            except Exception as ex:
                log(f"Resolve error for {track.video_id}: {ex}")
        log(f"Resolve failed for {track.video_id} ({track.title})")
        return None

    def get_sponsorblock(self, video_id: str) -> tuple[list[tuple[float, float]], float]:
        if not ENABLE_SPONSORBLOCK:
            return [], 0.0
        with self.lock:
            cached = self.sb_cache.get(video_id)
        if cached is not None:
            return cached
        res = fetch_sponsorblock_segments(video_id)
        with self.lock:
            if len(self.sb_cache) > 512:
                self.sb_cache.clear()
            self.sb_cache[video_id] = res
        return res

    def _clear_all_prebufs(self):
        with self.prebuf_lock:
            items = list(self.prebuf.values())
            self.prebuf.clear()
        for pb in items:
            pb.close()

    def _take_prebuf(self, video_id: str) -> PrebufferedStream | None:
        with self.prebuf_lock:
            pb = self.prebuf.pop(video_id, None)
        if pb is not None and pb.eof and pb.ready_chunks() == 0:
            pb.close()
            return None
        return pb

    def _ensure_art_for(self, track: Track):
        if not ENABLE_ALBUM_ART:
            return
        vid = track.video_id
        if not vid:
            return
        with self.art_lock:
            if vid in self.art_cache or vid in self.art_pending:
                return
            self.art_pending.add(vid)
        try:
            res = fetch_album_art_rgba(vid, track.thumb_url)
            if res is not None:
                with self.art_lock:
                    self.art_cache[vid] = res
                    self.art_cache.move_to_end(vid)
                    while len(self.art_cache) > 64:
                        self.art_cache.popitem(last=False)
        finally:
            with self.art_lock:
                self.art_pending.discard(vid)

    def _ensure_art_async(self, track: Track | None):
        if not ENABLE_ALBUM_ART or track is None or not track.video_id:
            return
        with self.art_lock:
            if track.video_id in self.art_cache or track.video_id in self.art_pending:
                return
        threading.Thread(target=self._ensure_art_for, args=(track,), daemon=True).start()

    def current_art(self) -> tuple[str, bytes] | None:
        if not ENABLE_ALBUM_ART:
            return None
        tr = self.current_track()
        if tr is None:
            return None
        with self.art_lock:
            item = self.art_cache.get(tr.video_id)
        if item is None:
            self._ensure_art_async(tr)
        return item

    def _ensure_prebuf_for(self, track: Track):
        vid = track.video_id
        with self.prebuf_lock:
            existing = self.prebuf.get(vid)
            if existing is not None:
                if existing.eof and existing.ready_chunks() == 0:
                    self.prebuf.pop(vid, None)
                    existing.close()
                else:
                    return
        stream_url = self.resolve_stream_url(track)
        if not stream_url:
            track.failed_ts = time.time()
            return
        skips, sb_dur = self.get_sponsorblock(vid)
        eff_dur = sb_dur if sb_dur > 0.0 else track.duration
        ff_cmd, sb_note = build_ffmpeg_cmd_with_skips(stream_url, skips, eff_dur)
        try:
            pb = PrebufferedStream(vid, ff_cmd, sb_note)
        except Exception as ex:
            log(f"Prebuf spawn error for {vid}: {ex}")
            return
        with self.prebuf_lock:
            if vid in self.prebuf:
                pb.close()
            else:
                self.prebuf[vid] = pb

    def _prefetch_worker(self):
        while not self.stop_flag:
            time.sleep(0.45)
            with self.lock:
                n = len(self.queue)
                if n == 0:
                    continue
                cur_idx = self.track_idx
                tuned = self.is_actively_tuned()
                # When tuned: pre-decode NEXT (+1) & PREV (-1) into RAM, and pre-resolve URLs for +2/+3!
                # When idle: keep track 0 pre-buffered so tuning ON to YT MUSIC plays in <50ms!
                prebuf_targets: list[Track] = []
                url_targets: list[Track] = []
                if tuned:
                    for off in (1, -1):
                        for step in range(1, min(n, 5)):
                            cand = self.queue[(cur_idx + off * step) % n]
                            if self._is_track_healthy(cand):
                                if cand.video_id != self.queue[cur_idx].video_id:
                                    prebuf_targets.append(cand)
                                break
                    for off in (2, 3):
                        if n > off:
                            cand = self.queue[(cur_idx + off) % n]
                            if self._is_track_healthy(cand):
                                url_targets.append(cand)
                else:
                    cand0 = self.queue[cur_idx]
                    if self._is_track_healthy(cand0):
                        prebuf_targets.append(cand0)
                    if n > 1:
                        cand1 = self.queue[(cur_idx + 1) % n]
                        if self._is_track_healthy(cand1):
                            url_targets.append(cand1)

            keep_vids = {t.video_id for t in prebuf_targets}
            # Evict stale prebuffers outside {next, prev} so we never leak ffmpeg processes
            to_close: list[PrebufferedStream] = []
            with self.prebuf_lock:
                for vid in list(self.prebuf.keys()):
                    if vid not in keep_vids:
                        to_close.append(self.prebuf.pop(vid))
            for pb in to_close:
                pb.close()

            # Build missing RAM prebuffers first (next, then prev) + prefetch album covers
            cur_tr = self.current_track()
            if cur_tr is not None:
                self._ensure_art_async(cur_tr)
            for t in prebuf_targets:
                if self.stop_flag:
                    break
                self._ensure_art_async(t)
                self._ensure_prebuf_for(t)

            # Pre-resolve URLs + SponsorBlock for +2/+3 so rapid-fire skipping is also fast
            for t in url_targets:
                if self.stop_flag:
                    break
                if not t.stream_url or (time.time() - t.url_ts) >= 5000:
                    self.resolve_stream_url(t)
                    self.get_sponsorblock(t.video_id)

    def _kill_active_stream(self):
        st = self.active_stream
        self.active_stream = None
        if st is not None:
            st.close()

    def set_tuned(self, on: bool):
        with self.lock:
            was = self.tuned
            self.tuned = on
            if on:
                self.last_tuned_ts = time.time()
                self.tuned_event.set()
            elif was:
                self.paused = False
                self.pause_event.set()
                self.last_tuned_ts = time.time()
        if on and not was:
            log("GTA VI tuned ON -> YT MUSIC")
        elif not on and was:
            log("GTA VI tuned OFF (will pause stream if idle)")

    def set_paused(self, paused: bool):
        with self.lock:
            was = self.paused
            self.paused = paused
            if paused:
                self.pause_event.clear()
            else:
                self.pause_event.set()
        if paused != was:
            log("GTA VI paused (Map/Menu) -> YT MUSIC frozen on exact beat" if paused else "GTA VI resumed -> YT MUSIC unpaused")

    def is_actively_tuned(self) -> bool:
        with self.pcm_clients_lock:
            has_client = len(self.pcm_clients) > 0
        with self.lock:
            if has_client or self.tuned:
                return True
            return (time.time() - self.last_tuned_ts) < 3.0

    def cmd_next(self):
        with self.lock:
            self.last_nav_dir = 1
            tr = self._step_index_locked(1)
            if tr is not None:
                self.track_gen += 1
                self.nav_seq += 1
                self.recent_ring.clear()
                self._ensure_art_async(tr)
                log(f"NEXT -> [{self.track_idx + 1}/{len(self.queue)}] {tr.artist} - {tr.title}")
            self._kill_active_stream()
            self.skip_event.set()

    def cmd_prev(self):
        with self.lock:
            self.last_nav_dir = -1
            tr = self._step_index_locked(-1)
            if tr is not None:
                self.track_gen += 1
                self.nav_seq += 1
                self.recent_ring.clear()
                self._ensure_art_async(tr)
                log(f"PREV -> [{self.track_idx + 1}/{len(self.queue)}] {tr.artist} - {tr.title}")
            self._kill_active_stream()
            self.skip_event.set()

    def cmd_feed(self, idx: int | None = None):
        target = ((self.feed_idx + 1) % len(FEEDS)) if idx is None else (idx % len(FEEDS))
        log(f"FEED -> {FEEDS[target][0]}")
        threading.Thread(target=self.load_feed, args=(target, True), daemon=True).start()

    def cmd_shuffle(self):
        with self.lock:
            if len(self.queue) > 2:
                cur = self.queue[self.track_idx]
                rest = [t for i, t in enumerate(self.queue) if i != self.track_idx]
                random.shuffle(rest)
                self.queue = [cur] + rest
                self.track_idx = 0
                self.track_gen += 1
                log(f"Shuffled '{self.current_feed_name()}' ({len(self.queue)} tracks)")

    def broadcast_pcm(self, chunk: bytes):
        if self.voice_listening:
            arr = array.array("h")
            arr.frombytes(chunk)
            for i in range(len(arr)):
                arr[i] = int(arr[i] * 0.14)
            chunk = arr.tobytes()
        self.recent_ring.append(chunk)
        dead = []
        with self.pcm_clients_lock:
            for c in self.pcm_clients:
                try:
                    c.sendall(chunk)
                except Exception:
                    dead.append(c)
            for c in dead:
                try:
                    c.close()
                except Exception:
                    pass
                if c in self.pcm_clients:
                    self.pcm_clients.remove(c)

    def _broadcast_chime(self, tones: list[tuple[float, float]]):
        samples = array.array("h")
        amp = 5200.0
        for freq, dur_s in tones:
            n = max(1, int(SAMPLE_RATE * dur_s))
            for i in range(n):
                env = math.sin(math.pi * i / n)
                v = int(amp * env * math.sin(2.0 * math.pi * freq * i / SAMPLE_RATE))
                samples.append(v)
                samples.append(v)
        raw = samples.tobytes()
        with self.pcm_clients_lock:
            for c in list(self.pcm_clients):
                try:
                    c.sendall(raw)
                except Exception:
                    pass

    def _set_voice_status(self, title: str, artist: str, ttl_s: float = 0.0):
        with self.lock:
            self.voice_status = (title, artist)
            self.voice_status_until = (time.monotonic() + ttl_s) if ttl_s > 0.0 else 0.0
            self.track_gen += 1

    def _clear_voice_status(self):
        with self.lock:
            if self.voice_status is not None:
                self.voice_status = None
                self.voice_status_until = 0.0
                self.track_gen += 1

    def cmd_voice_start(self):
        if not ENABLE_VOICE_SEARCH:
            return
        with self.voice_lock:
            if self.voice_listening:
                return
            self.voice_pcm_buf = bytearray()
            self.voice_reader = None
            self.voice_raw_mode = False
            wav_path = None
            if shutil.which("pw-record"):
                rec_cmd = [
                    "pw-record", "--rate", "16000", "--channels", "1",
                    "--format", "s16", "--raw", "--latency", "50ms", "-",
                ]
                try:
                    proc = subprocess.Popen(rec_cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
                except Exception as ex:
                    log(f"Voice record spawn error: {ex}")
                    return
                buf = self.voice_pcm_buf
                def _drain(p=proc, out=buf):
                    try:
                        while True:
                            chunk = p.stdout.read(1600) if p.stdout else b""
                            if not chunk:
                                break
                            out.extend(chunk)
                    except Exception:
                        pass
                rdr = threading.Thread(target=_drain, daemon=True)
                rdr.start()
                self.voice_proc = proc
                self.voice_reader = rdr
                self.voice_raw_mode = True
            else:
                fd, wav_path = tempfile.mkstemp(prefix="ytm_voice_", suffix=".wav")
                os.close(fd)
                rec_cmd = None
                if shutil.which("parecord"):
                    rec_cmd = ["parecord", "--format=s16le", "--rate=16000", "--channels=1", "--file-format=wav", wav_path]
                elif shutil.which("arecord"):
                    rec_cmd = ["arecord", "-q", "-f", "S16_LE", "-r", "16000", "-c", "1", wav_path]

                if rec_cmd is not None:
                    try:
                        proc = subprocess.Popen(rec_cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                    except Exception as ex:
                        log(f"Voice record spawn error: {ex}")
                        try:
                            os.remove(wav_path)
                        except Exception:
                            pass
                        return
                    self.voice_proc = proc
                else:
                    # Cross-platform fallback (Windows/macOS): python `sounddevice`
                    try:
                        import sounddevice as sd  # type: ignore
                    except Exception:
                        try:
                            os.remove(wav_path)
                        except Exception:
                            pass
                        self._set_voice_status("Mic capture missing", "pip install sounddevice", ttl_s=3.5)
                        return
                    stop_ev = threading.Event()
                    def _sd_rec(out_path: str, ev: threading.Event):
                        chunks: list[bytes] = []
                        rec_sr = 16000
                        try:
                            try:
                                st_ctx = sd.RawInputStream(samplerate=16000, channels=1, dtype="int16")
                            except Exception:
                                dev = sd.query_devices(kind="input")
                                rec_sr = int(dev.get("default_samplerate") or 44100)
                                st_ctx = sd.RawInputStream(samplerate=rec_sr, channels=1, dtype="int16")
                            with st_ctx as st:
                                frame_chunk = max(256, rec_sr // 20)
                                while not ev.is_set() and not self.stop_flag:
                                    data, _ = st.read(frame_chunk)
                                    chunks.append(bytes(data))
                        except Exception as ex:
                            log(f"sounddevice mic error: {ex}")
                        try:
                            with wave.open(out_path, "wb") as wf:
                                wf.setnchannels(1)
                                wf.setsampwidth(2)
                                wf.setframerate(rec_sr)
                                wf.writeframes(b"".join(chunks))
                        except Exception:
                            pass
                    thr = threading.Thread(target=_sd_rec, args=(wav_path, stop_ev), daemon=True)
                    thr.start()
                    self.voice_sd_stop = stop_ev
                    self.voice_sd_thr = thr

            self.voice_wav_path = wav_path
            self.voice_listening = True
            self.voice_started_ts = time.monotonic()

        self._set_voice_status("Listening...", "Speak song name, release Start")
        self._broadcast_chime([(587.3, 0.045), (880.0, 0.055)])
        log("VOICE PTT -> Listening...")

        def _watchdog(started_at: float):
            time.sleep(10.0)
            with self.voice_lock:
                still = self.voice_listening and self.voice_started_ts == started_at
            if still:
                self.cmd_voice_stop()
        threading.Thread(target=_watchdog, args=(self.voice_started_ts,), daemon=True).start()

    def cmd_voice_stop(self):
        with self.voice_lock:
            if not self.voice_listening:
                return
            self.voice_listening = False
            proc = self.voice_proc
            rdr = getattr(self, "voice_reader", None)
            raw_mode = getattr(self, "voice_raw_mode", False)
            pcm_buf = getattr(self, "voice_pcm_buf", None)
            sd_stop = self.voice_sd_stop
            sd_thr = self.voice_sd_thr
            wav_path = self.voice_wav_path
            self.voice_proc = None
            self.voice_reader = None
            self.voice_pcm_buf = None
            self.voice_sd_stop = None
            self.voice_sd_thr = None
            self.voice_wav_path = None
        self._broadcast_chime([(784.0, 0.040), (523.3, 0.050)])
        self._set_voice_status("Transcribing...", "YT MUSIC Voice Search")

        def _stop_and_finish():
            time.sleep(0.20)
            if proc is not None:
                try:
                    proc.send_signal(signal.SIGINT)
                    proc.wait(timeout=1.5)
                except Exception:
                    try:
                        proc.terminate()
                        proc.wait(timeout=0.8)
                    except Exception:
                        try:
                            proc.kill()
                        except Exception:
                            pass
            if rdr is not None:
                rdr.join(timeout=1.2)
            if sd_stop is not None:
                sd_stop.set()
            if sd_thr is not None:
                sd_thr.join(timeout=1.5)
            if raw_mode:
                raw_pcm = bytes(pcm_buf) if pcm_buf is not None else b""
                self._finish_voice_search_pcm(raw_pcm)
            elif wav_path:
                self._finish_voice_search(wav_path)
            else:
                self._clear_voice_status()

        threading.Thread(target=_stop_and_finish, daemon=True).start()

    @staticmethod
    def _normalize_pcm_to_wav(raw_pcm: bytes, sr: int = 16000) -> tuple[bytes | None, float, float]:
        """50ms windowed 95th-percentile RMS normalization (immune to single-sample mic clicks)."""
        n_even = (len(raw_pcm) // 2) * 2
        if n_even < int(sr * 0.25) * 2:
            return None, 0.0, 1.0
        samples = array.array("h")
        samples.frombytes(raw_pcm[:n_even])
        win = max(1, int(sr * 0.05))
        n_win = len(samples) // win
        if n_win <= 0:
            return None, 0.0, 1.0
        rms_vals = []
        for w in range(n_win):
            seg = samples[w * win : (w + 1) * win]
            acc = 0.0
            for v in seg:
                acc += v * v
            rms_vals.append(math.sqrt(acc / win))
        rms_vals.sort()
        loudest = rms_vals[-1]
        if loudest < 190.0:
            return None, loudest, 1.0
        p95 = rms_vals[min(len(rms_vals) - 1, int(len(rms_vals) * 0.95))]
        max_gain = 10.0 if loudest >= 260.0 else 5.0
        gain = min(max_gain, 2500.0 / p95) if p95 > 120.0 else 1.0
        if gain > 1.05:
            for i in range(len(samples)):
                v = int(samples[i] * gain)
                samples[i] = 32767 if v > 32767 else (-32768 if v < -32768 else v)
        buf = io.BytesIO()
        with wave.open(buf, "wb") as out:
            out.setnchannels(1)
            out.setsampwidth(2)
            out.setframerate(sr)
            out.writeframes(samples.tobytes())
        return buf.getvalue(), loudest, gain

    @classmethod
    def _normalize_and_check_wav(cls, wav_path: str) -> bytes | None:
        try:
            with wave.open(wav_path, "rb") as wf:
                n_ch = wf.getnchannels()
                sw = wf.getsampwidth()
                sr = wf.getframerate()
                raw = wf.readframes(wf.getnframes())
            if sw != 2:
                return None
            if n_ch > 1:
                s = array.array("h")
                s.frombytes(raw)
                raw = array.array("h", s[::n_ch]).tobytes()
            wav_bytes, _, _ = cls._normalize_pcm_to_wav(raw, sr)
            return wav_bytes
        except Exception as ex:
            log(f"Voice WAV read error: {ex}")
            return None

    def _finish_voice_search_pcm(self, raw_pcm: bytes):
        wav_bytes, loudest, gain = self._normalize_pcm_to_wav(raw_pcm, 16000)
        if not wav_bytes:
            log(f"VOICE PTT -> nothing heard (rms={loudest:.0f}, bytes={len(raw_pcm)})")
            self._set_voice_status("Nothing heard", "Hold Start & speak", ttl_s=2.2)
            return
        t0 = time.monotonic()
        raw_text, any_backend = self._transcribe_wav_bytes(wav_bytes)
        if not any_backend:
            log("VOICE STT: no backend installed (install SpeechRecognition or faster-whisper, or set stt_url)")
            self._set_voice_status("Voice STT not set up", "See README (Voice Search)", ttl_s=3.5)
            return
        query = self._clean_voice_query(raw_text)
        log(f"VOICE STT ({(time.monotonic() - t0)*1000:.0f}ms, rms={loudest:.0f}, gain=x{gain:.1f}): {raw_text!r} -> query={query!r}")
        if not query or query.lower() in ("you", "thank you", "silence", "[blank_audio]"):
            self._set_voice_status("Didn't catch that", "Try holding Start again", ttl_s=2.2)
            return
        self.cmd_search(query)

    def _transcribe_wav_bytes(self, wav_bytes: bytes) -> tuple[str, bool]:
        tried_any = False
        # 1. Custom HTTP STT URL (supports raw audio/wav POST and OpenAI/whisper.cpp multipart)
        if STT_URL and STT_BACKEND in ("auto", "url"):
            tried_any = True
            try:
                if "/transcriptions" in STT_URL or "/inference" in STT_URL:
                    boundary = "----ytmvoice7f3a"
                    extra_fields = b""
                    if "/transcriptions" in STT_URL:
                        extra_fields = (
                            f"--{boundary}\r\n"
                            f'Content-Disposition: form-data; name="model"\r\n\r\n'
                            f"whisper-1\r\n"
                        ).encode("utf-8")
                    body = (
                        extra_fields
                        + (
                            f"--{boundary}\r\n"
                            f'Content-Disposition: form-data; name="file"; filename="voice.wav"\r\n'
                            f"Content-Type: audio/wav\r\n\r\n"
                        ).encode("utf-8")
                        + wav_bytes
                        + f"\r\n--{boundary}--\r\n".encode("utf-8")
                    )
                    hdrs = {"Content-Type": f"multipart/form-data; boundary={boundary}"}
                else:
                    body = wav_bytes
                    hdrs = {"Content-Type": "audio/wav"}
                req = urllib.request.Request(STT_URL, data=body, headers=hdrs, method="POST")
                with urllib.request.urlopen(req, timeout=15) as resp:
                    payload = json.loads(resp.read().decode("utf-8"))
                txt = (payload.get("text") or "").strip()
                if txt:
                    return txt, True
            except Exception as ex:
                log(f"HTTP STT error ({STT_URL}): {ex}")

        # 2. Local offline faster-whisper (optional pip install faster-whisper)
        if STT_BACKEND in ("auto", "faster-whisper", "whisper"):
            try:
                from faster_whisper import WhisperModel  # type: ignore
                tried_any = True
                if self._fw_model is None:
                    self._fw_model = WhisperModel("tiny", device="cpu", compute_type="int8")
                fw_lang = STT_LANG.split("-")[0].split("_")[0].lower() if STT_LANG else None
                segs, _ = self._fw_model.transcribe(io.BytesIO(wav_bytes), language=fw_lang or None)
                txt = " ".join(s.text.strip() for s in segs).strip()
                if txt:
                    return txt, True
            except ImportError:
                pass
            except Exception as ex:
                log(f"faster-whisper error: {ex}")

        # 3. Zero-key Google SpeechRecognition (pip install SpeechRecognition)
        if STT_BACKEND in ("auto", "google"):
            try:
                import speech_recognition as sr_mod  # type: ignore
                tried_any = True
                rec = sr_mod.Recognizer()
                with sr_mod.AudioFile(io.BytesIO(wav_bytes)) as src:
                    audio = rec.record(src)
                kw = {"language": STT_LANG} if STT_LANG else {}
                return (rec.recognize_google(audio, **kw) or "").strip(), True
            except ImportError:
                pass
            except Exception as ex:
                log(f"SpeechRecognition error: {ex}")
        return "", tried_any

    @staticmethod
    def _clean_voice_query(raw: str) -> str:
        q = re.sub(r"\(~[^)]*\)", "", raw).strip()
        q = re.sub(r"^(?:hey\s+|ok\s+|okay\s+)?(?:play|put\s+on|search|find|mets|met|joue|lance|cherche|ecoute|écoute)\s+", "", q, flags=re.IGNORECASE)
        return q.strip(" .,?!\"'")

    @staticmethod
    def _ytm_search_song(query: str) -> Track | None:
        try:
            req = urllib.request.Request(
                "https://music.youtube.com/youtubei/v1/search?prettyPrint=false",
                data=json.dumps({
                    "context": {"client": {"clientName": "WEB_REMIX", "clientVersion": "1.20261101.01.00", "hl": "en"}},
                    "query": query,
                    "params": "EgWKAQIIAWoMEAMQBBAJEAoQBRAV",
                }).encode("utf-8"),
                headers={
                    "Content-Type": "application/json",
                    "Origin": "https://music.youtube.com",
                    "Referer": "https://music.youtube.com/",
                    "User-Agent": "Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0",
                },
            )
            with urllib.request.urlopen(req, timeout=8) as r:
                data = json.loads(r.read().decode("utf-8"))
            hits: list[tuple[str, str, str]] = []
            def _walk(o):
                if hits:
                    return
                if isinstance(o, dict):
                    if "musicResponsiveListItemRenderer" in o:
                        rend = o["musicResponsiveListItemRenderer"]
                        vid = ""
                        def _fv(x):
                            nonlocal vid
                            if vid:
                                return
                            if isinstance(x, dict):
                                we = x.get("watchEndpoint")
                                if isinstance(we, dict) and len(str(we.get("videoId", ""))) == 11:
                                    vid = we["videoId"]
                                    return
                                for v in x.values():
                                    _fv(v)
                            elif isinstance(x, list):
                                for v in x:
                                    _fv(v)
                        _fv(rend)
                        cols = rend.get("flexColumns") or []
                        title, artist = "", ""
                        if len(cols) >= 1:
                            runs = cols[0].get("musicResponsiveListItemFlexColumnRenderer", {}).get("text", {}).get("runs") or []
                            title = "".join(x.get("text", "") for x in runs).strip()
                        if len(cols) >= 2:
                            runs = cols[1].get("musicResponsiveListItemFlexColumnRenderer", {}).get("text", {}).get("runs") or []
                            parts = [x.get("text", "").strip() for x in runs if x.get("text", "").strip() not in ("•", "&", ",", "")]
                            if parts and parts[0].lower() in ("song", "video", "single", "ep", "album"):
                                parts = parts[1:]
                            artist = parts[0] if parts else ""
                        if vid and title:
                            hits.append((vid, title, artist))
                        return
                    for v in o.values():
                        _walk(v)
                elif isinstance(o, list):
                    for v in o:
                        _walk(v)
            _walk(data)
            if hits:
                vid, title, artist = hits[0]
                return Track(vid, title, artist or "YouTube Music", 0.0)
        except Exception as ex:
            log(f"YTM InnerTube search error: {ex}")
        try:
            r = subprocess.run(
                [*_ytdlp_cmd(), "--flat-playlist", "--dump-single-json", "--no-warnings", f"ytsearch1:{query}"],
                capture_output=True, text=True, timeout=15,
                **_win_subprocess_kwargs(),
            )
            if r.returncode == 0 and r.stdout.strip():
                entries = json.loads(r.stdout).get("entries") or []
                if entries:
                    e = entries[0]
                    vid = e.get("id") or ""
                    if len(vid) == 11:
                        return Track(vid, e.get("title") or query, e.get("artist") or e.get("uploader") or "", float(e.get("duration") or 0.0))
        except Exception as ex:
            log(f"yt-dlp search fallback error: {ex}")
        return None

    def _finish_voice_search(self, wav_path: str):
        try:
            wav_bytes = self._normalize_and_check_wav(wav_path)
        finally:
            try:
                os.remove(wav_path)
            except Exception:
                pass
        if not wav_bytes:
            self._set_voice_status("Nothing heard", "Hold Start & speak", ttl_s=2.2)
            return
        t0 = time.monotonic()
        raw_text, any_backend = self._transcribe_wav_bytes(wav_bytes)
        if not any_backend:
            log("VOICE STT: no backend installed (install SpeechRecognition or faster-whisper, or set stt_url)")
            self._set_voice_status("Voice STT not set up", "See README (Voice Search)", ttl_s=3.5)
            return
        query = self._clean_voice_query(raw_text)
        log(f"VOICE STT ({(time.monotonic() - t0)*1000:.0f}ms): {raw_text!r} -> query={query!r}")
        if not query or query.lower() in ("you", "thank you", "silence", "[blank_audio]"):
            self._set_voice_status("Didn't catch that", "Try holding Start again", ttl_s=2.2)
            return
        self.cmd_search(query)

    def cmd_search(self, query: str):
        q = self._clean_voice_query(query)
        if not q:
            return
        self._set_voice_status("Searching...", q)
        tr = self._ytm_search_song(q)
        if tr is None:
            self._set_voice_status("No match", q, ttl_s=2.8)
            return
        log(f"SEARCH '{q}' -> Playing '{tr.artist} - {tr.title}' ({tr.video_id}) + building Song Radio")
        self._ensure_art_async(tr)
        with self.lock:
            self.voice_status = None
            self.voice_status_until = 0.0
            self.custom_feed_label = f"Radio: {tr.title[:28]}"
            self.queue = [tr]
            self.track_idx = 0
            self.track_gen += 1
            self.nav_seq += 1
            self.last_nav_dir = 1
            self.recent_ring.clear()
            my_seq = self.nav_seq
            self._kill_active_stream()
            self.skip_event.set()
        self._clear_all_prebufs()

        def _append_song_radio(seed_vid: str, expected_seq: int):
            rad_url = f"https://music.youtube.com/watch?v={seed_vid}&list=RDAMVM{seed_vid}"
            try:
                cmd = [*_ytdlp_cmd(), *_ytdlp_cookie_args(), "--flat-playlist", "--playlist-end", "25",
                       "--dump-single-json", "--no-warnings", rad_url]
                r = subprocess.run(cmd, capture_output=True, text=True, timeout=22, **_win_subprocess_kwargs())
                if r.returncode != 0 or not r.stdout.strip():
                    return
                entries = json.loads(r.stdout).get("entries") or []
                extra: list[Track] = []
                seen = {seed_vid}
                for e in entries:
                    vid = (e or {}).get("id") or ""
                    if len(vid) == 11 and vid not in seen:
                        seen.add(vid)
                        extra.append(Track(
                            vid,
                            e.get("title") or "",
                            e.get("artist") or e.get("uploader") or e.get("channel") or "",
                            float(e.get("duration") or 0.0),
                        ))
                if extra:
                    with self.lock:
                        if self.nav_seq == expected_seq and self.queue and self.queue[0].video_id == seed_vid:
                            self.queue.extend(extra)
                            log(f"SEARCH Song Radio appended +{len(extra)} tracks after '{tr.title}'")
            except Exception as ex:
                log(f"Song Radio append error: {ex}")
        threading.Thread(target=_append_song_radio, args=(tr.video_id, my_seq), daemon=True).start()

    def _stream_worker(self):
        while not self.stop_flag:
            if not self.is_actively_tuned():
                self.playing = False
                self._kill_active_stream()
                self.tuned_event.wait(timeout=0.3)
                self.tuned_event.clear()
                continue

            with self.lock:
                track = self.current_track()
                my_seq = self.nav_seq
                nav_dir = self.last_nav_dir
                self.skip_event.clear()
            if track is None:
                time.sleep(0.2)
                continue

            # 1. Fast path: promote already-decoded RAM prebuffer in <1ms!
            stream = self._take_prebuf(track.video_id)
            used_prebuf = stream is not None
            tried_cookie_retry = False

            if stream is None:
                # Cold path: fetch SponsorBlock in parallel with yt-dlp URL resolve
                sb_box: list[tuple[list[tuple[float, float]], float]] = []
                sb_thr = threading.Thread(
                    target=lambda vid=track.video_id: sb_box.append(self.get_sponsorblock(vid)),
                    daemon=True,
                )
                sb_thr.start()
                stream_url = self.resolve_stream_url(track)
                with self.lock:
                    stale = self.nav_seq != my_seq
                if stale or self.skip_event.is_set():
                    continue
                if not stream_url:
                    track.failed_ts = time.time()
                    with self.lock:
                        if self.nav_seq == my_seq:
                            self._step_index_locked(nav_dir)
                            self.track_gen += 1
                            self.nav_seq += 1
                    time.sleep(0.15)
                    continue
                sb_thr.join(timeout=1.4)
                skips, sb_dur = sb_box[0] if sb_box else ([], 0.0)
                eff_dur = sb_dur if sb_dur > 0.0 else track.duration
                ff_cmd, sb_note = build_ffmpeg_cmd_with_skips(stream_url, skips, eff_dur)
                try:
                    stream = PrebufferedStream(track.video_id, ff_cmd, sb_note)
                except Exception as ex:
                    log(f"ffmpeg spawn error: {ex}")
                    time.sleep(0.5)
                    continue

            sb_tag = f" [SponsorBlock: {stream.sb_note}]" if stream.sb_note else ""
            pb_tag = f" [INSTANT prebuf={stream.ready_chunks() * 50}ms]" if used_prebuf else ""
            self._ensure_art_async(track)
            log(f"Playing [{self.current_feed_name()} {self.track_idx + 1}/{len(self.queue)}]: {track.artist} - {track.title}{sb_tag}{pb_tag}")

            self.active_stream = stream
            self.playing = True
            next_tick = time.monotonic()
            skipped_or_idle = False
            chunks_sent = 0
            untuned_since = 0.0

            try:
                while not self.stop_flag:
                    if self.skip_event.is_set() or self.nav_seq != my_seq:
                        skipped_or_idle = True
                        break
                    if not self.is_actively_tuned():
                        # Pause on the exact beat instead of killing ffmpeg immediately so
                        # car exits / car swaps / short errands resume right where you left off!
                        if untuned_since == 0.0:
                            untuned_since = time.monotonic()
                            self.recent_ring.clear()
                            log(f"Untuned -> holding '{track.title}' paused on exact beat (up to 90s)")
                        if (time.monotonic() - untuned_since) >= 90.0:
                            skipped_or_idle = True
                            break
                        self.tuned_event.wait(timeout=0.15)
                        self.tuned_event.clear()
                        next_tick = time.monotonic()
                        continue
                    elif untuned_since != 0.0:
                        log(f"Resumed '{track.title}' on exact beat after {time.monotonic() - untuned_since:.1f}s")
                        untuned_since = 0.0
                        next_tick = time.monotonic()
                    if self.paused:
                        self.pause_event.wait(timeout=0.15)
                        next_tick = time.monotonic()
                        continue

                    chunk = stream.pop_chunk(timeout=0.10)
                    if chunk is None:
                        # If a track died immediately (<1s audio) without being skipped, retry ONCE with cookies!
                        if chunks_sent < 20 and not tried_cookie_retry and not self.skip_event.is_set() and self.nav_seq == my_seq:
                            err_hint = stream.err_text or "0 bytes"
                            log(f"Track failed early ({chunks_sent} chunks, {err_hint}) -> retrying fresh stream URL: {track.title}")
                            stream.close()
                            tried_cookie_retry = True
                            track.stream_url = None
                            retry_url = self.resolve_stream_url(track, force_cookies=True)
                            if retry_url and not self.skip_event.is_set() and self.nav_seq == my_seq:
                                skips, sb_dur = self.get_sponsorblock(track.video_id)
                                eff_dur = sb_dur if sb_dur > 0.0 else track.duration
                                ff_cmd, sb_note = build_ffmpeg_cmd_with_skips(retry_url, skips, eff_dur)
                                try:
                                    stream = PrebufferedStream(track.video_id, ff_cmd, sb_note)
                                except Exception as ex:
                                    log(f"ffmpeg retry spawn error: {ex}")
                                    break
                                self.active_stream = stream
                                next_tick = time.monotonic()
                                continue
                        break
                    if not chunk:
                        continue  # timed out waiting for ffmpeg data, loop to check skip_event

                    self.broadcast_pcm(chunk)
                    chunks_sent += 1

                    # Burst the first 3 chunks (150ms) immediately so GTA VI's ring buffer primes in <20ms!
                    if chunks_sent <= 3:
                        next_tick = time.monotonic()
                        continue

                    # Pace output strictly to real-time 48 kHz (50 ms per chunk)
                    next_tick += 0.050
                    now = time.monotonic()
                    sleep_s = next_tick - now
                    if sleep_s > 0.001:
                        time.sleep(sleep_s)
                    elif sleep_s < -0.25:
                        next_tick = now
            finally:
                self._kill_active_stream()
                self.playing = False

            if not skipped_or_idle and self.is_actively_tuned():
                with self.lock:
                    if self.nav_seq == my_seq and self.queue:
                        if chunks_sent < 20:
                            # Track genuinely failed even after cookie retry -> mark bad & keep user's nav direction!
                            track.failed_ts = time.time()
                            track.stream_url = None
                            log(f"Skipping broken track ({track.artist} - {track.title}) in dir={nav_dir:+d}")
                            self._step_index_locked(nav_dir)
                        else:
                            # Track finished naturally -> advance forward (+1)!
                            self.last_nav_dir = 1
                            self._step_index_locked(1)
                            if self.track_idx == 0 and FEEDS and FEEDS[self.feed_idx][1] in ("ytm:supermix", "ytm:listen_again"):
                                threading.Thread(target=self.load_feed, args=(self.feed_idx, False), daemon=True).start()
                        self.track_gen += 1
                        self.nav_seq += 1

    def meta_text(self) -> str:
        with self.lock:
            if self.voice_status is not None and self.voice_status_until > 0.0 and time.monotonic() >= self.voice_status_until:
                self.voice_status = None
                self.voice_status_until = 0.0
            feed = self.custom_feed_label or self.current_feed_name()
            tr = self.current_track()
            if self.voice_status is not None:
                title, artist = self.voice_status
            elif self.loading_feed:
                title = f"Loading {feed}..."
                artist = "YT MUSIC"
            elif tr is not None:
                title = tr.title
                artist = f"{tr.artist} ({feed})"
            else:
                title = "YT MUSIC"
                artist = feed
            gen = self.track_gen
            pl = 1 if self.playing else 0
            art_hash = ""
            if ENABLE_ALBUM_ART and tr is not None and not self.loading_feed:
                with self.art_lock:
                    art_item = self.art_cache.get(tr.video_id)
                if art_item is not None:
                    art_hash = art_item[0]
                else:
                    self._ensure_art_async(tr)
        # Clean 6-line protocol for zero-allocation Rust parsing
        title = title.replace("\n", " ").replace("\r", " ")
        artist = artist.replace("\n", " ").replace("\r", " ")
        feed = feed.replace("\n", " ").replace("\r", " ")
        return f"{title}\n{artist}\n{feed}\n{gen}\n{pl}\n{art_hash}\n"

    def state_dict(self) -> dict:
        with self.lock:
            tr = self.current_track()
            return {
                "title": tr.title if tr else "",
                "artist": tr.artist if tr else "",
                "video_id": tr.video_id if tr else "",
                "feed": self.current_feed_name(),
                "feed_idx": self.feed_idx,
                "feeds": [f[0] for f in FEEDS],
                "track_idx": self.track_idx,
                "queue_len": len(self.queue),
                "track_gen": self.track_gen,
                "tuned": self.tuned,
                "playing": self.playing,
                "clients": len(self.pcm_clients),
            }


RADIO: YtMusicRadio | None = None


class PcmTcpServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
    allow_reuse_address = True
    daemon_threads = True


class PcmClientHandler(socketserver.BaseRequestHandler):
    def handle(self):
        assert RADIO is not None
        sock = self.request
        try:
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        except Exception:
            pass
        RADIO.set_tuned(True)
        with RADIO.pcm_clients_lock:
            RADIO.pcm_clients.append(sock)
            # Send tiny recent preroll if available
            for ch in list(RADIO.recent_ring)[-2:]:
                try:
                    sock.sendall(ch)
                except Exception:
                    break
        try:
            # Keep socket alive until client disconnects
            sock.settimeout(2.0)
            while not RADIO.stop_flag:
                try:
                    data = sock.recv(64)
                    if not data:
                        break
                except socket.timeout:
                    continue
                except Exception:
                    break
        finally:
            with RADIO.pcm_clients_lock:
                if sock in RADIO.pcm_clients:
                    RADIO.pcm_clients.remove(sock)
            try:
                sock.close()
            except Exception:
                pass
            with RADIO.pcm_clients_lock:
                still = len(RADIO.pcm_clients)
            if still == 0:
                RADIO.set_tuned(False)


class ControlHttpHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        pass

    def _send(self, code: int, body: bytes, ctype: str = "text/plain; charset=utf-8"):
        try:
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError, OSError):
            pass

    def do_GET(self):
        assert RADIO is not None
        parsed = urllib.parse.urlparse(self.path)
        if parsed.path == "/meta":
            self._send(200, RADIO.meta_text().encode("utf-8"))
        elif parsed.path == "/art":
            art = RADIO.current_art()
            if art is not None:
                self._send(200, art[1], "application/octet-stream")
            else:
                self._send(204, b"", "application/octet-stream")
        elif parsed.path == "/state":
            self._send(200, json.dumps(RADIO.state_dict()).encode("utf-8"), "application/json")
        elif parsed.path == "/next":
            RADIO.cmd_next()
            self._send(200, RADIO.meta_text().encode("utf-8"))
        elif parsed.path == "/prev":
            RADIO.cmd_prev()
            self._send(200, RADIO.meta_text().encode("utf-8"))
        elif parsed.path == "/feed":
            qs = urllib.parse.parse_qs(parsed.query)
            idx = None
            if "idx" in qs:
                try:
                    idx = int(qs["idx"][0])
                except (ValueError, IndexError):
                    idx = None
            RADIO.cmd_feed(idx)
            self._send(200, RADIO.meta_text().encode("utf-8"))
        elif parsed.path == "/shuffle":
            RADIO.cmd_shuffle()
            self._send(200, RADIO.meta_text().encode("utf-8"))
        elif parsed.path == "/tuned":
            qs = urllib.parse.parse_qs(parsed.query)
            on = qs.get("on", ["1"])[0] not in ("0", "false", "off")
            RADIO.set_tuned(on)
            self._send(200, b"ok\n")
        elif parsed.path == "/pause":
            qs = urllib.parse.parse_qs(parsed.query)
            on = qs.get("on", ["1"])[0] not in ("0", "false", "off")
            RADIO.set_paused(on)
            self._send(200, b"ok\n")
        elif parsed.path == "/voice":
            qs = urllib.parse.parse_qs(parsed.query)
            on = qs.get("on", ["1"])[0] not in ("0", "false", "off")
            if on:
                RADIO.cmd_voice_start()
            else:
                RADIO.cmd_voice_stop()
            self._send(200, RADIO.meta_text().encode("utf-8"))
        elif parsed.path == "/search":
            qs = urllib.parse.parse_qs(parsed.query)
            q = (qs.get("q", [""])[0] or "").strip()
            if q:
                threading.Thread(target=RADIO.cmd_search, args=(q,), daemon=True).start()
            self._send(200, RADIO.meta_text().encode("utf-8"))
        else:
            self._send(404, b"not found\n")

    def do_POST(self):
        self.do_GET()


class ControlHttpServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    allow_reuse_address = True
    daemon_threads = True


def main():
    global RADIO
    RADIO = YtMusicRadio()
    pcm_srv = PcmTcpServer((PCM_HOST, PCM_PORT), PcmClientHandler)
    http_srv = ControlHttpServer((PCM_HOST, HTTP_PORT), ControlHttpHandler)
    threading.Thread(target=pcm_srv.serve_forever, daemon=True).start()
    log(f"Started YT MUSIC daemon (PCM tcp://{PCM_HOST}:{PCM_PORT}, API http://{PCM_HOST}:{HTTP_PORT}, browser={BROWSER})")
    try:
        http_srv.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        RADIO.stop_flag = True
        RADIO._kill_active_stream()
        RADIO._clear_all_prebufs()
        pcm_srv.shutdown()
        http_srv.shutdown()


if __name__ == "__main__":
    main()
