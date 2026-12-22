# GTA VI YouTube Music Radio

Your personal **YouTube Music** feeds as a native 3D radio station (**YT MUSIC**) on GTA VI's radio wheel — played through the game's own 48 kHz audio mixer, with **live album covers**, **native GTA VI `CUiPrompt` wheel controls**, **SponsorBlock intro skipping**, and **Windows + Linux/Proton** support.

> Built for GTA VI Xbox Series build **1.0.2.1** under **VODKA / Larp / ViceHook**.

## Features

- **Native 3D GTA VI Audio** — injects stereo 48 kHz PCM directly into `audWavePlayer::GenerateFrame`, so music plays from real car speakers (with door occlusion & outside muffle), **Earbuds on foot**, and **world/apartment radios**.
- **Personal YouTube Music Feeds & Custom Playlists** — streams your *My Supermix*, *Replay Mix*, *Listen Again*, and *Liked Music* via auto-detected browser cookies (`browser = "auto"`) or a Netscape `cookies.txt` file (`cookies_file`, ideal on Windows when Chrome/Edge locks its DB), plus any custom YouTube/YouTube Music `playlists = [...]` URLs (public playlists work cookie-free!).
- **Live Album Covers on the Radio Wheel** — automatically fetches each track's cover art, trims black letterbox bars, renders crisp 256×256 RGBA8 artwork, and hot-swaps the wheel tile's Placed SRV via a 4-slot low-40-bit UMA ring (zero WinRT dependency — works identically on Windows & Linux/Proton).
- **Live Song Title & Artist Everywhere** — hooks both car wheel helpers (`0x04C0_BBD0` / `0x04C0_BD00`) and world-radio stream-key functions (`0x04C0_BC70` / `0x04C0_BDA0`).
- **Native GTA VI `CUiPrompt` Wheel Controls** — displays genuine GTA VI bottom-row horizontal prompts (`0x022D_D400`) while `hud_quick_select` (`0x2C79_0E9C` in `CUiHudManager 0x0999_ABD8`) is actually open (never popping during radio-locked missions), setting `type_mask |= 1 << 18` at `CUiPrompt + 0xC60` (bypassing `CPromptSystem::CheckPromptRejection` @ `0x1406FA320`) and leaving `A` untouched for vanilla Radio On/Off.
- **Instant Next / Previous & Feed Skips (< 2 ms)** — native Rust daemon (`daemon-rs/`) preloads all feeds, every 256×256 album cover (RAM + disk cache), and 5-second PCM RAM prebuffers for current, Next (`+1`), Previous (`-1`), and the next feed's entry track so track & feed switches serve audio in **< 1 ms** (~78 MB RSS). Python fallback (`daemon/yt_music_daemon.py`) also included.
- **SponsorBlock Auto-Skip** — skips non-music intros, outros, and intermissions from music videos automatically.
- **Pause / Map Beat-Freeze** — freezes playback on the exact beat when the Pause Menu or Map is open (`0x0744_62F0`).
- **Seamless Car ↔ Earbuds Continuity & Exact-Beat Resume** (configurable in `yt_music_radio.toml`) — exiting a vehicle while listening to **YT MUSIC** automatically continues playback in your **Earbuds** if you are wearing them (`car_to_earbuds = true`), and entering a new vehicle within `auto_resume_secs` seconds (default `20`, `0` = off) automatically resumes **YT MUSIC** right where you left off (holding the stream paused on the exact beat for up to 90s instead of restarting tracks from `0:00`), while always respecting manual station switches or turning the radio off.
- **Configurable Dialogue Audio Dip** (`dialogue_dip_db = -6.0`) — customize how much YT MUSIC dips during in-game conversations (`0.0` = no dip, `-6.0` = gentle dip, `-11.0` = vanilla GTA VI dip).
- **In-Game Voice Search (`Hold D-Pad Left + Hold Start`)** — speak any song or artist right from the Radio Wheel (with crisp in-radio chimes & automatic music ducking while speaking) to play it immediately and auto-build a matching YouTube Music Song Radio queue. Supports custom HTTP STT endpoints (`stt_url`), local offline `faster-whisper`, or zero-key `SpeechRecognition`.
- **In-Car Dance Groove** — characters dance/head-bob along to YT MUSIC.

## Controls

| Action | Radio Wheel held (`D-Pad Left` / `Left`) | Wheel-less Quick-Skip (`R3` held) | Keyboard |
| :--- | :--- | :--- | :--- |
| **Next Track** | `B` (`R` on KBM) | `R3 + D-Pad Right` | `Ctrl + Right` / `Media Next` |
| **Previous Track / Quick-Jump to YT Music** | `X` (`Space` on KBM) | `R3 + D-Pad Left` | `Ctrl + Left` / `Media Prev` |
| **Switch Feed** | `RT` (`LMB` on KBM) | `R3 + D-Pad Up` | `Ctrl + Up` |
| **Voice Search (PTT)** | Hold `Start` (`≡`) / Hold `T` on KBM | — | Hold `Ctrl + Space` |
| **Shuffle Queue** | — | `R3 + D-Pad Down` | `Ctrl + Down` |

## Requirements

- **GTA VI 1.0.2.1** running via **VODKA**, **Larp**, or **ViceHook** (Windows or Linux/Proton)
- **`yt-dlp`** and **`ffmpeg`** on `PATH`
- **Zero Python Required (v1.1.0+)**: releases ship prebuilt native Rust daemons for both **Windows** (`gtavi-ytmusic-daemon.exe`) and **Linux/Steam Deck** (`gtavi-ytmusic-daemon`, statically linked musl ELF) — and `yt_music_radio.asi` **auto-starts the native daemon automatically** on both Windows and Linux/Proton!
- **Optional Python Fallback (`daemon/`)**: Python 3.10+ and `pip install -r daemon/requirements.txt` if you prefer running `yt_music_daemon.py`.

## Voice Search Setup (Speech-to-Text)

Voice Search (`Hold D-Pad Left + Hold Start` on gamepad, or `Hold Ctrl + Space` on keyboard) records your microphone while held, ducks the music with soft in-radio chimes, transcribes your request, plays the top YouTube Music match, and queues a matching Song Radio automatically.

It is **100% optional** (`voice_search = false` in `yt_music_radio.toml` disables it) and supports **three portable STT backends** (tried in order when `stt_backend = "auto"`):

1. **Out-of-the-box (Zero API Key — Default)**
   - Included automatically when you run `pip install -r daemon/requirements.txt` (`sounddevice` for mic capture on Windows/macOS, native `pw-record` / `parecord` / `arecord` on Linux, and `SpeechRecognition` using Google's free web speech endpoint — no API key, no GPU).
   - Tip: set `stt_lang = "en-US"` or `"fr-FR"` in `yt_music_radio.toml` if you speak a specific language.
2. **100% Offline Local Whisper (CPU, No Cloud)**
   - Run `pip install faster-whisper` (downloads the ~75 MB `tiny` int8 model on first use) and optionally set `stt_backend = "faster-whisper"`.
3. **Custom Self-Hosted HTTP STT Server**
   - Set `stt_url` in `yt_music_radio.toml` to any local/LAN endpoint:
     - `whisper.cpp` server (`http://127.0.0.1:8080/inference`, multipart `file`)
     - OpenAI-compatible server (`http://127.0.0.1:8000/v1/audio/transcriptions`, multipart `file`)
     - Any raw `POST audio/wav` endpoint returning `{"text": "..."}` (e.g. local Parakeet / Sherpa-ONNX server)

## Quick Start

1. Download the latest release ZIP and copy **`yt_music_radio.asi`**, **`yt_music_radio.toml`**, and the native daemon for your OS into your runtime's `mods/` folder (e.g. `Larp/mods/`):
   - **Windows**: `gtavi-ytmusic-daemon.exe`
   - **Linux / Proton / Steam Deck**: `gtavi-ytmusic-daemon` (static musl binary — works on SteamOS, Arch/CachyOS, Ubuntu, Debian, Fedora)
2. *(Optional)* Edit `yt_music_radio.toml` to add custom `playlists`, set `cookies_file = "cookies.txt"` (if Chrome/Edge locks cookies on Windows), or tweak `dialogue_dip_db`, `car_to_earbuds`, and `auto_resume_secs`.
3. **Just launch GTA VI!** With `auto_start_daemon = true` (default):
   - On **Windows**, `yt_music_radio.asi` spawns `gtavi-ytmusic-daemon.exe` silently in the background (`CREATE_NO_WINDOW`).
   - On **Linux / Proton**, `yt_music_radio.asi` detects Wine/Proton and launches the native Linux `gtavi-ytmusic-daemon` directly on the host via `start.exe /unix` (+ `steam-runtime-launch-client --host` when inside Steam Linux Runtime) — no wrapper script, no terminal, no Python required!
   - *(Manual launch still works via `./start_daemon.sh` or `start_daemon.bat` if you set `auto_start_daemon = false`.)*
4. Tune to **YT MUSIC** on the Radio Wheel (in a car, on Earbuds, or on a world radio). Logs are written next to the `.asi` (`yt_music_radio.log` and `gtavi_ytmusic_daemon.log`).

> **Note on coexistence:** Because both this mod and `GTA-VI-Spotify-Radio` hook `FN_ROW_SCAN` (`0x0246_2970`) to render custom wheel icons, run only one of the two radio mods at a time.

## Building From Source

### Game Mod (`.asi`)
```bash
cd asi
rustup target add x86_64-pc-windows-gnu
cargo build --release --target x86_64-pc-windows-gnu
cp target/x86_64-pc-windows-gnu/release/yt_music_radio.dll ../yt_music_radio.asi
```

### Native Rust Daemon (`daemon-rs/`, Recommended)
```bash
cd daemon-rs
cargo build --release
./target/release/gtavi-ytmusic-daemon --config ../yt_music_radio.toml
```

## Architecture & Credits

- `asi/src/daemon_launch.rs` — automatic companion daemon bootstrap for both native Windows (`CREATE_NO_WINDOW`) and Linux/Proton (`start.exe /unix` + `steam-runtime-launch-client --host`, inspired by `vantajem`'s `linux_host.rs`).
- `asi/src/radio.rs` — station injection into `g_RadioAudioEntity`, `audWavePlayer::GenerateFrame` vtable hook, `CText::Get`, wheel metadata + world-radio stream-key caves, `FN_ROW_SCAN` (`0x0246_2970`), and dance groove hooks.
- `asi/src/cover.rs` — zero-detour Placed SRV (`0x04EC_C800`) 256×256 linear RGBA8 texture hot-swap on `audio_mix_vyb_01` with 4-slot low-40-bit UMA ring.
- `asi/src/prompts.rs` — native `CPromptSystem` (`0x09E2_5800`) wheel prompts with `type_mask |= 1 << 18`.
- `daemon-rs/` — native Rust loopback daemon (`gtavi-ytmusic-daemon`) with parallel feed/cover/5s-PCM RAM preloading serving 48 kHz stereo PCM (`127.0.0.1:8793`) and HTTP `/meta`, `/art`, `/next`, `/prev`, `/feed`, `/shuffle`, `/pause`, `/voice` (`127.0.0.1:8794`).
- `daemon/yt_music_daemon.py` — cross-platform Python fallback daemon with identical protocol.

Huge thanks to **[c4k3ss/GTA-VI-Spotify-Radio](https://github.com/c4k3ss/GTA-VI-Spotify-Radio)**, **[vantajem/GTA-VI-Spotify-Radio-Linux](https://github.com/vantajem/GTA-VI-Spotify-Radio-Linux)**, and **[fxceless/VISF](https://github.com/fxceless/VISF)** for pioneering GTA VI radio/prompt reverse engineering.

## License

MIT
