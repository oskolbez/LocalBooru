# LocalBooru

A personal media library (“booru”‑style) for Windows: browse, tag, search and
play your images, GIFs, videos and audio from one SQLite-backed collection —
on the desktop, in a browser/phone PWA served over your private network, or
through a small Android WebView app. The desktop and web interfaces are in
Russian; this README is in English.

## Features

- **Desktop app (`local_booru.exe`)** — egui/eframe UI for local libraries:
  grid browsing with fast thumbnails, tag/section/media filters, FTS5
  full‑text search (`images_fts`), sorting (default, random, duration,
  favorites, newest, unviewed), favorites, view history and resume positions
  (`watch_history`), series/episode grouping, audio facets (artist/album/
  category), copy image to clipboard, open in Explorer or an external viewer,
  and permanent delete (file + optional `.txt` sidecar + DB row).
- **Embedded playback** — video and audio are played through **libmpv**
  (`src/mpv_player.rs`, dynamic FFI, hardware decoding via `hwdec=auto-copy`,
  OpenGL render into the egui window, seek/volume/speed, audio & subtitle
  track selection, separate lightweight audio‑only player, mini‑player dock
  and system‑tray / hide‑to‑tray behaviour in `src/win_tray.rs`).
- **Server + Web UI (`local_booru_server.exe`)** — a `tiny_http` server (16
  worker threads, background rescan every 5 minutes) that serves the PWA in
  `web/index.html` (embedded into the binary with `include_str!`) plus a
  manifest/service worker. Media Session API integration gives lock‑screen /
  notification media controls in the browser and on Android.
- **On‑the‑fly transcoding** — the server can stream originals (`/media/…`)
  with HTTP Range support, or transcode with ffmpeg: audio to MP3
  (96/128/192/256 kbit/s, audio‑only extraction from video) and video to
  H.264 MP4 at 480p/720p/1080p (NVENC `h264_nvenc`, so an NVIDIA GPU is
  required for video transcoding). Thumbnails are cached under
  `img_thumbs/`, `video_thumbs/` and `audio_thumbs/` next to the executable.
- **Auto‑tagging / enrichment (`auto_enrich.py`)** — a background helper the
  desktop app spawns (no console window) with JSON progress on stdout:
  - **WD‑ViT v3 tagging** (`wd_vit_v3.onnx` + `wd_vit_v3_tags.csv`): images
    without tags get WD14 general tags (confidence ≥ 0.35), a rating, and
    `cat:`/`rating:`/`creator:` prefixed tokens written transactionally to
    `images`, `image_tags`, `tags` and the FTS index.
  - **WinRT OCR** for meme images (ru‑RU → en‑US → Windows profile languages).
  - **ffprobe metadata** for audio/video without duration: duration, bitrate
    and codec. Empty results are remembered in `enrich_attempts` so files are
    not re‑processed on every run.
- **Themes** — six built‑in desktop palettes (Catppuccin, Unslop,
  Bleachbooru, E621, Rule34, Booru Light), custom `themes/<name>.json` files
  next to the exe, and theme import from JSON, AIMP skins (`.acs4`/`.acs5`)
  or an image/screenshot (dominant‑colour palette extraction). The web UI has
  matching CSS themes stored in `localStorage`.
- **Android app (`android/`)** — a small Java WebView wrapper around the web
  UI with a `LocalBooruNative` JavaScript bridge: media‑notification service
  (`MediaPlaybackService`), lock‑screen controls, Picture‑in‑Picture for
  video, fullscreen/orientation handling, and a “change server address”
  dialog on the connection‑error screen. Build it with
  `android/build_apk.ps1`.

## Repository layout

| Path | Contents |
| --- | --- |
| `src/main.rs` | Desktop app (`local_booru` binary) |
| `src/server.rs` | HTTP server + API (`local_booru_server` binary) |
| `src/mpv_player.rs` | libmpv FFI video/audio players |
| `src/theme.rs` | Built‑in/custom themes, theme import |
| `src/win_tray.rs` | Windows tray icon and window helpers |
| `web/index.html` | Web UI / PWA (embedded into the server binary) |
| `auto_enrich.py` | WD‑ViT tagging, WinRT OCR, ffprobe enrichment |
| `wd_vit_v3_tags.csv` | WD‑ViT v3 label list used by the tagger |
| `android/` | Android WebView app sources, resources and `build_apk.ps1` |
| `mpv_include/mpv/` | libmpv C headers kept for reference |
| `check_deps.ps1` / `.bat` | Download `libmpv-2.dll` next to the exe if missing |
| `check_ffmpeg.ps1` / `.bat` | Download ffmpeg/ffprobe into `%LOCALAPPDATA%\ffmpeg` and add to PATH |
| `icon.png` / `icon.ico`, `IDEAS.md` | App icon; development backlog notes |

## Requirements

- Windows 10/11 (the code uses Win32 tray APIs, PowerShell dialogs and WinRT
  OCR, so it is Windows‑only).
- **libmpv**: run `check_deps.bat` (or copy `libmpv-2.dll` next to
  `local_booru.exe`; `%LOCALAPPDATA%\mpv\libmpv-2.dll` and the system PATH
  are also searched). Video/audio playback in the desktop app needs it.
- **ffmpeg/ffprobe**: run `check_ffmpeg.bat`, or put ffmpeg on PATH / set
  `LOCALBOORU_FFMPEG_DIR`. Needed for video thumbnails, duration probing,
  server transcoding and the `meta` enrichment stage. Video transcoding
  additionally needs an NVIDIA GPU (NVENC).
- **Database**: a SQLite database holding the library schema (`images`,
  `tags`, `image_tags`, `images_fts`, `watch_history`). By default it is
  `booru.db` next to the executable (override with `LOCALBOORU_DB`). The
  current code does **not** bootstrap the schema for a brand‑new empty file —
  place an existing/project `booru.db` next to the binaries, then use
  “Rescan” to index the media folders below. The database file itself is
  git‑ignored and is not shipped in the release zip.
- **WD‑ViT model (optional, for tagging)**: download `wd_vit_v3.onnx` and
  place it next to `auto_enrich.py`/`local_booru.exe` (the label CSV is in
  this repo). Python dependencies: `onnxruntime`, `numpy`, `Pillow`, and for
  the OCR stage on Windows the `winrt` packages. Set `LOCALBOORU_PYTHON` if
  the app should use a specific interpreter (otherwise
  `%LOCALAPPDATA%\Programs\Python\Python312\python.exe`, then `python` on
  PATH, are tried); set `LOCALBOORU_WD_MODEL` / `LOCALBOORU_WD_TAGS_CSV` to
  override the model/CSV locations.

## Media folders

By default the media roots are the standard Windows user folders —
`%USERPROFILE%\Pictures`, `%USERPROFILE%\Videos` and `%USERPROFILE%\Music`.
Point them at your real collection with environment variables (the desktop,
the server and `auto_enrich.py` all read the same variables; rescan infers
part of the category/section/creator metadata from folder names, so keep a
consistent folder structure):

```powershell
$env:LOCALBOORU_IMAGES_DIR = "D:\Media\Images"   # example only
$env:LOCALBOORU_VIDEOS_DIR = "D:\Media\Videos"
$env:LOCALBOORU_AUDIO_DIR  = "D:\Media\Audio"
.\local_booru.exe
```

Supported extensions: images `jpg/jpeg/png/gif/webp/bmp`; video
`mp4/webm/mkv/avi/mov/m4v`; audio
`mp3/flac/opus/wav/aac/m4a/ogg/3gpp/amr/wma` (plus `mkv` in audio folders).

## Configuration (environment variables & flags)

| Variable / flag |Used by | Meaning |
| --- | --- | --- |
| `LOCALBOORU_IMAGES_DIR` (alias `LOCALBOORU_IMG_DIR`) | desktop, server, tagger | Images root (default `%USERPROFILE%\Pictures`) |
| `LOCALBOORU_VIDEOS_DIR` (aliases `LOCALBOORU_VIDEO_DIR`, `LOCALBOORU_VID_DIR`) | desktop, server, tagger | Videos root (default `%USERPROFILE%\Videos`) |
| `LOCALBOORU_AUDIO_DIR` (alias `LOCALBOORU_AUD_DIR`) | desktop, server, tagger | Audio root (default `%USERPROFILE%\Music`) |
| `LOCALBOORU_DB` | desktop, server, tagger | SQLite path (default `<exe dir>\booru.db`) |
| `LOCALBOORU_FFMPEG_DIR` | desktop, server, tagger | Folder containing `ffmpeg.exe`/`ffprobe.exe` (or a `bin\` subfolder); otherwise `%LOCALAPPDATA%\ffmpeg\*\bin\`, the exe folder, then PATH |
| `LOCALBOORU_PYTHON` | desktop | Python interpreter for `auto_enrich.py` |
| `LOCALBOORU_WD_MODEL`, `LOCALBOORU_WD_TAGS_CSV` | tagger | WD‑ViT model / label CSV paths |
| `LOCALBOORU_PICASA_VIEWER` | desktop | Optional external image viewer (“Open in Picasa‑Rs” menu entry); unset → system default via `cmd start` |
| `LOCALBOORU_REMOTE_URL`, `--remote <url>`, `remote.txt` | desktop | Remote server mode: CLI flag wins, then the env var, then `remote.txt` next to the exe (first line = server base URL, e.g. `http://<your-server>:8787`). Without any of these the desktop uses the local DB. |
| `LOCALBOORU_BIND`, `--bind <addr>` | server | Listen address (e.g. `127.0.0.1:8787`); see Security below |

## Running

### Desktop (local library)

1. Put `booru.db` next to `local_booru.exe` (or set `LOCALBOORU_DB`), set the
   media‑folder variables above, and run `check_deps.bat` once so
   `libmpv-2.dll` sits next to the exe.
2. Run `local_booru.exe`. Use **Rescan** to index new files and the
   enrichment button to run WD‑ViT tagging / OCR / ffprobe metadata in the
   background (`auto_enrich.py` must sit next to the exe for that).
3. Remote mode instead of a local DB: create `remote.txt` with your server
   URL, set `LOCALBOORU_REMOTE_URL`, or pass `--remote http://<your-server>:8787`.

### Server + Web UI / phone

```powershell
.\local_booru_server.exe                  # default bind, see below
.\local_booru_server.exe --bind 127.0.0.1:8787
$env:LOCALBOORU_BIND = "127.0.0.1:8787"; .\local_booru_server.exe
```

Then open `http://<bind-address>/` in a browser. Useful endpoints:
`GET /api/health`, `/api/tags`, `/api/search`, `/api/series`,
`/api/audio_facets`, `/api/continue`, `/api/item/{id}`, `/api/meta/{id}`,
`POST /api/favorite/{id}`, `/api/view/{id}`, `/api/history/{id}?pos=…`,
`/api/rescan`, plus `/thumb/{id}`, `/media/{id}` (Range requests) and
`/transcode/{id}?ss=…&b=…|q=480|720|1080|audioonly=1`. The desktop app in
remote mode talks to the same API.

### Security warning

The server has **no authentication** and serves your whole library plus
mutating endpoints (favorite/history/rescan). By default it detects this
machine’s Tailscale IPv4 (`tailscale ip -4`, verified to be actually bound)
and listens **only** there; if Tailscale is not up it falls back to
`127.0.0.1:8787` with a warning. Use `--bind`/`LOCALBOORU_BIND` only on
interfaces you trust (loopback or your tailnet), and never port‑forward
8787 to the public internet — remote access is intended through Tailscale or
a similar private overlay/VPN.

### Android

Requires an Android SDK (`ANDROID_SDK_ROOT`/`ANDROID_HOME`, or the default
`%LOCALAPPDATA%\Android\Sdk` with installed build‑tools and the
`android-34` platform), a JDK (`javac`), and Python + Pillow for icon
generation. Run:

```powershell
.\android\build_apk.ps1   # writes <repo root>\LocalBooru.apk (debug-signed)
```

Install the APK, start `local_booru_server.exe` on the PC, and on the app’s
connection‑error screen choose **Change server address** (`Изменить адрес
сервера`) to enter your server URL — the bundled default is the loopback
placeholder `http://127.0.0.1:8787`.

## Tagger (`auto_enrich.py`) standalone

```powershell
python auto_enrich.py --dry-run                      # preview, write nothing
python auto_enrich.py --stages tags,ocr,meta         # all stages (default)
python auto_enrich.py --stages tags --limit-tags 20  # first 20 untagged images
python auto_enrich.py --db <path-to-booru.db> --images-dir <root>\Images `
    --videos-dir <root>\Videos --audio-dir <root>\Audio
```

Progress is emitted as JSON lines on stdout (`progress`, `item_error`,
`stage_error`, `done`), which is what the desktop HUD consumes. Only empty
fields are filled; media files themselves are never modified.

## Building from source

Requires Rust (rustup) with the `x86_64-pc-windows-gnullvm` target toolchain
available offline in this project’s environment:

```powershell
cargo +stable-x86_64-pc-windows-gnullvm test --offline
cargo +stable-x86_64-pc-windows-gnullvm build --release --offline
```

This produces `target\release\local_booru.exe` (desktop) and
`target\release\local_booru_server.exe` (server). Copy `auto_enrich.py` and
`wd_vit_v3_tags.csv` (plus your `wd_vit_v3.onnx`) next to the executables,
and run `check_deps.bat` / `check_ffmpeg.bat` for libmpv/ffmpeg.

To cut a release zip, copy the `.exe`(s) (and `WebView2Loader.dll` if the
binaries link it — check with
`llvm-objdump -p target\release\*.exe | Select-String "DLL Name:"`), this
README and `LICENSE` into `dist\LocalBooru-v0.1.0-windows-x64.zip`, and
record SHA‑256 hashes in `dist\SHA256SUMS.txt`.

## Limitations

- Windows‑only desktop/server (Win32, libmpv, WinRT OCR, PowerShell dialogs);
  the web UI itself runs anywhere a browser does.
- No database‑schema bootstrap: ship/provide an existing `booru.db` (see
  above). The WD‑ViT ONNX model is not bundled either.
- Server video transcoding requires NVENC; without ffmpeg/NVENC, original
  streaming (`/media/…`) still works where the client can decode the file.
- The rescan categorisation heuristics were tuned for the author’s folder
  layout (including Russian folder names); treat them as starting points.

## License

MIT — see [LICENSE](LICENSE) (Copyright (c) 2026 LocalBooru contributors).
Third‑party components keep their own licenses: eframe/egui, rusqlite
(bundled SQLite), tiny_http, image, ureq, serde, arboard, crossbeam‑channel,
libmpv/ffmpeg (obtained separately via the `check_*.ps1` scripts), and the
WD‑ViT model/labels (downloaded separately).
