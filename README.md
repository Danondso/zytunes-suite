# zytunes

[![CI](https://github.com/Danondso/zytunes-suite/actions/workflows/ci.yml/badge.svg)](https://github.com/Danondso/zytunes-suite/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.98%2B-orange.svg)](https://www.rust-lang.org)

A Rust tool for syncing music (and photos/videos on Zune) to a Microsoft Zune, classic iPod, or Philips GoGear from macOS and Linux.

## Status

**Active development.** Core functionality is working: device detection for Zune, iPod Classic, and Philips GoGear (ViBE UMS), MTPZ authentication (Zune), iTunesDB reads/writes (iPod), file listing, music push/remove, library sync (by artist, album, or track), and automatic transcoding of unsupported formats.

## What works

- **Multi-device detection** — scans for Microsoft Zune (VID `0x045e`, classic models + Zune HD PID `0x063e`), classic iPod via `rusb` plus mounted-volume probing, and Philips GoGear flash players (VID `0x0471`, ViBE PID `0x20b6` and other known MSC PIDs). CLI and TUI iterate registered backends and open a session against whichever device is connected. A GoGear that is plugged in but not mounted is still detected so the TUI can ask you to mount the volume (override with `GOGEAR_MOUNT_PATH`)
- **MTPZ authentication (Zune)** — the Zune requires Microsoft's encrypted MTPZ handshake before exposing storage. Handled automatically by `zune-mtp` (IOKit on macOS, libusb on Linux). Credentials are **not shipped**: copy a 5-line hex `.mtpz-data` file to `~/.mtpz-data`, or set `mtpz_data` / `ZYTUNES_MTPZ_DATA`. iPod sync does not use this file. Zunes on v1.0 firmware sync over plain MTP without it (see [Zune authentication](#zune-authentication))
- **iPod Classic sync** — full music sync via a pure-Rust `ipod-db` crate. iTunesDB parser/writer with hash58 signing, ArtworkDB + ITHMB thumbnails, from-scratch libgpod-ported mhit writer for new tracks, and raw blob replay for lossless round-trip of existing tracks
- **Philips GoGear sync** — USB mass-storage (no MTP). Music lands under `MUSIC/{Artist}/{Album}/` as MP3/WMA/WAV; other formats transcode to MP3. Firmware-owned `_system/` is never listed or deleted. Playlist/photo/video sync is not implemented. The ViBE indexes ID3 after you unplug
- **File listing** — `ls [path]` enumerates storage and prints the device's directory tree (device browser in the TUI shows human-readable `Artist/Album/Title.ext` paths on the iPod instead of the hashed F-dir filenames)
- **Music push** — `push <files...>` uploads music files to the device with proper metadata
- **Music removal** — `rm <device-paths...>` removes files/folders from the device (leaf-first for directories; firmware `DeleteObject` on a non-empty folder does not cascade)
- **Music dump** — `dump <dir>` copies every track off the connected Zune, iPod, or GoGear into `<dir>/Artist/Album/`, byte for byte (tags and art as the device holds them). iPod files, stored under hashed names, are named `NN - Title` from the iTunesDB. Nothing in `<dir>` is overwritten: a different file at a name gets a numbered sibling (`Song (2).mp3`). Re-running skips tracks already copied, so after an unplug or a dead USB session, replug and run it again to continue. In the TUI, `B` in Device mode does the same into `dump_dir` (config; default `~/zytunes-dump`)
- **Music library sync** — `sync <type> <name>` syncs tracks by artist, album, or track name by scanning a local music folder. Detects duplicates already on device and skips them. The TUI's queued sync replaces them instead: a track whose artist, album and title (ignoring case and a leading track number) match a copy on the device is uploaded again, and the old copy is removed only once the new one is there. A failed upload keeps the old copy. "Song (Live)", or the same title on another album, is not replaced
- **Duplicate report** — `dedupe` lists the songs an album holds more than once and says which copy is worth keeping. It only reads; nothing is moved or deleted. Narrow it with `--artist <name>` and `--album <name>` (any part of the name, repeatable). Tags suggest the candidates and the decoded audio decides, so a live take under the same title is not reported. Files that play to the end without errors come first, then lossless over lossy, then the higher bitrate, then the clearly longer copy. A copy that is only shorter than another is not taken for damaged (it may be another edit or master): the gap is marked `check`. Copies it is not sure about (other length, other track number or title, a format it cannot decode such as WMA or Opus) are marked `check` with the reason. Only copies within one album count. `--explain` adds how closely each pair matched
- **Duplicates screen** — `U` in Library mode compares the selected artist or album the same way (`A` there widens it to the whole library, and `]`/`s` and `[` step to the next or previous artist that has a second copy, passing over the ones that do not) and lists each song with the copy to keep and the copies to set aside. Sure copies start ticked, doubtful ones (`check`) do not, and each says why. `←`/`→` chooses another copy to keep. `Enter` asks, then moves the ticked copies to `Duplicates/` beside the music folder (or `dedupe_dir`), keeping the `Artist/Album/` path; nothing is deleted. Playlists point at the kept copy, a kept `Song (2)` takes the plain name the extra gave up, and cover art follows once a folder has no music left. The Set aside tab puts copies back where they were (`r`, or `u` for the last run) or sends them to the system trash (`x`), with their play counts, playlist places and cover art; a name taken since gets a numbered one. Files playing or being split, and everything during a device transfer, are left alone. Every move is written to a journal in the duplicates folder first, so a run cut off by a crash or power cut is repaired the next time the screen opens
- **Library scan** — `scan` pre-warms the directory-library cache without opening the TUI. With `fingerprinting` left on it also computes Chromaprint up front, so the TUI's background pass has nothing left to do
- **Photo & video sync (Zune)** — `photo-sync [dir]` and `video-sync [dir]` push images and videos to the Zune's Pictures/Video stores. Videos are transcoded to WMV2/WMAv2 via ffmpeg; photos are JPEG-normalised and resized to fit 240×320. iPod photo/video sync is not implemented
- **Auto-transcoding (audio)** — formats the connected device does not play natively are transcoded via pure-Rust symphonia + LAME (MP3) or ffmpeg (FLAC→ALAC on iPod). Default MP3 quality is LAME `-V 2` (~190 kbps VBR); override with `--quality` / `-q`, `ZYTUNES_TRANSCODE_QUALITY`, or `transcode_quality` in config (`v0` / `v2` / `v4` / `cbr-128` / `cbr-192` / `cbr-256` / `cbr-320`). Sync and push encode those tracks in parallel (rayon) before sequential USB upload. Zune album art is resized to 200×200 JPEG. The M4A/ALAC→MP3 path trims trailing silence leaked by symphonia's unapplied `elst` edit-list atoms
- **Native-format passthrough** — Zune natives (MP3, WMA, AAC) skip transcoding. iPod natives are broader (MP3, M4A, AAC, ALAC, WAV, AIFF); only OGG/OPUS drop to MP3 on iPod. GoGear natives are MP3, WMA, and WAV
- **Per-device lossless promotion** — FLAC library tracks pushed to iPod transcode to ALAC (lossless) instead of dropping to MP3. Zune still falls through to MP3 since its firmware has no lossless container. Controlled by `DeviceCapabilities::lossless_target`
- **CD playback** — on the CD view, Enter plays the track under the cursor straight off the disc; `n` / `p` and auto-advance walk the disc's tracks, Space pauses, `<` / `>` seek. On Linux it streams straight from the drive with the kernel's CD-audio read (the same reader the rip uses: playback starts in about 2 s from an idle drive, seeks in a fraction of a second); on macOS it plays the AIFF files the OS mounts. Playback stops while a rip reads the drive and when the disc is ejected. CD tracks aren't in the library, so they record no plays and `M` (stems) asks you to import first
- **CD import** — insert an audio CD and the footer flashes `▶ CD inserted — press v`. `v` opens the **CD view**: a 90s-game-styled panel where the disc flies into an animated drive whose LED blinks amber while MusicBrainz is asked, turns green once identified (blinking while ripping) or red for an unknown disc (the line under the drive says why — a failed lookup's error — and `R` asks again), above the disc's track list with each track's rip status (`★ DONE`, a live `▓▓▓░░ 42%` bar, `✗ FAILED`). The panel also shows whether the disc will eject after the rip (`⏏ AUTO-EJECT ON` / `⏏ EJECTS WHEN DONE`); when it does, the view stays up with the results while the disc slides back out of the drive, until you leave the view or put a disc in. The disc is identified via MusicBrainz (libdiscid reads the disc TOC and our pure-Rust `compute_disc_id` derives the MB disc ID from it; each disc is looked up once, not on every 5 s poll). Once matched, the import overlay opens by itself the first time you're on the CD view (`i` reopens it): toggle individual tracks, cycle through alternate release matches (`[` / `]`, here or on the CD view, which shows the chosen match's country, date and barcode), switch disc of a multi-disc set (`d` / `D`; the disc in the drive is chosen by itself when MusicBrainz knows its disc ID, else by track count), search MusicBrainz by artist and album when the lookup finds nothing or the wrong release (`/` on the CD view), pick a fidelity (FLAC, ALAC, WAV, AAC 256 kbps, or MP3 V2 / V0 / 320 CBR), and optionally auto-eject when done. Files land under `{music_dir}/{Artist}/{Album}/01 - Title.{ext}` (`1-01 - Title.{ext}`, `2-01 - …` on a multi-disc release, so every disc shares the album folder without clashing) with Picard-equivalent tags (identity, numbering, ISRC / barcode / catalog / label, and 6 MusicBrainz IDs — track, recording, release, release-group, release-artist, and track-artist — that the tag manager keys on). The album artist (tag and folder) is MusicBrainz's own name for each credited artist, not the per-release "credited as" spelling, with any featured guest dropped (`2Pac feat. Dr. Dre` rips under `2Pac`; the track artist keeps the full credit)
- **Library browsing** — `library [query]` browses/searches your music library
- **Directory scanning** — point zytunes at a music folder. It reads tags via lofty (FLAC, M4A, OGG, WAV, MP3, etc.) and infers metadata from the directory structure (`Artist/Album/Track.ext`) for untagged files. The library is browsable as soon as that tag pass finishes. Chromaprint fingerprinting then runs on its own thread, one file at a time, alongside playback (disable with `fingerprinting = false`). Files that cannot be fingerprinted are remembered and skipped until the file changes. Set `ZYTUNES_MUSIC_DIR` or add `music_dir` to `~/.config/zytunes/config.toml`. Drops go in `Automatically Add to Music`, a sibling of `music_dir` (not inside it), so the inbox never sorts among artist folders. zytunes creates that folder on its first inbox check each session; if it cannot, the log says so once and you can create it by hand
- **File into library** — drop files in that inbox (polled every ~5 s) or press `F` in Library mode on a sidebar artist or album, an album in the Albums panel, or a track row (which files that track's album). zytunes identifies the album on MusicBrainz (MBID, else AcoustID, else search), shows the same field-level tag diff as the tag manager, and on Enter writes tags and files into `{music_dir}/{AlbumArtist}/{Album}/` using MusicBrainz spelling, so feat folders move into the canonical path and empty leftovers are removed. A folder that already exists under another capitalization (`alice in chains` where MusicBrainz says `Alice In Chains`) is used as it is rather than renamed or duplicated, so filing never moves an album it was not asked about. A release credited `2Pac feat. …` lands under `2Pac`, and `A & B feat. C` under `A & B` (only the featured guest is dropped). Filing never replaces, overwrites or deletes a track. If the dest is already held by another file, the incoming file is filed beside it under the first free numbered name (`01 - Song (2).flac`, then `(3)`…), with the same tags, so duplicates sit together in the album and you deal with them separately; a toast names the numbered copy (the first one, with a count of the rest) and the log (`L`) names each one. This holds for `m` retags and `F` alike: a collision always files a numbered copy, never a replacement; deduplicating is a later step. Once the last track has left a folder, what sat beside the music (cover art, cue sheets, a `Scans/` folder) moves to the album's new folder (a cover above `CD1`/`CD2` too, and an `artist.jpg` goes beside the artist's albums) and the emptied folder is removed; a same-named file already there is kept and the incoming one gets a numbered name (`cover (2).jpg`), whatever it holds (nothing is deleted, `.DS_Store` included). A file something is still writing (`.part`, `.partial`, `.crdownload`, `.download`, `.tmp`, `.aria2`, `.!qB`) is left where it is, with its folder, and named in the log. Filing the album again leaves a numbered copy where it is while the plain name is held, and gives it the plain name once that is free. The same goes for two copies filed together (two rips of one album in the inbox): the first takes the plain name, the second the numbered one. Filing does not judge whether the numbered file is really a copy or a mismatched song; finding and resolving those is a separate step. When any track fails, the closing screen lists each one by file name with what became of it (not moved / moved, tags not written / tags not written) and the reason; the same lines go to the log (`L`). Esc from the diff skips that album for the rest of the session; the other albums from the same scan open one per poll without being re-read or re-fingerprinted. `q` ends the whole run instead, skipping every queued album too. The AcoustID track ID is written under Picard's name for each container (`ACOUSTID_ID` in FLAC/Ogg, `TXXX:Acoustid Id` in MP3, `----:com.apple.iTunes:Acoustid Id` in M4A). Playlists, play counts, the listen log, the now-playing queue, the device sync queue and cached stems follow every moved file (stems are reused only for files whose tags were not rewritten). A split running on a file that moves starts again at the new path, and an album stem batch carries on with the new paths. If the track-ID registry under `~/.cache/zytunes` cannot be read (a newer build wrote it, a permissions problem), nothing is moved and every track says so, since a file moved without its ID would come back as a new track. While one zytunes is filing, another one starting up (`zytunes-serve`) waits for it before scanning, and logs that it is waiting
- **Interactive TUI** — `zytunes-tui` launches a terminal UI (ratatui) for browsing your music library, connecting to the device, managing a sync queue, and monitoring sync progress. Library scanning runs in the background on startup. The left panel draws Zune-shaped ASCII art (same drawing for iPod) plus firmware / serial / model, a storage bar, loading spinner, track count, and queue count; the sidebar/header labels the connected family (`Zune` / `iPod` / `GoGear`). iPod titles use the iTunes-assigned name from `iPod_Control/iTunes/DeviceInfo` when present, otherwise a generation + capacity label composed from SysInfo `ModelNumStr` (libgpod suffix table covering 1G through Classic, plus mini / nano / shuffle), SysInfoExtended `FamilyID`, USB product ID, and storage size. The panel also shows USB PID, volume format (`FAT` / `HFS+`, including read-only; from the mount table on Linux and macOS), and firmware from SysInfo or — on Linux — the block-device revision in sysfs when SysInfo is empty. Capacity uses Apple marketing sizes when the measured disk is within ~15% of a shipped SKU; flash-modded volumes keep the measured GB.
- **Device content browsing** — `v` cycles Library → Device (when connected) → Playlists → CD (when a disc is in). Device mode organises tracks by artist/album; the sidebar auto-labels itself `Zune: …`, `iPod: …`, or `GoGear: …`. The Duration column is filled from the device (MTP `0xDC89` on Zune, iTunesDB mhit on iPod) with a library-tag fallback so matched tracks aren't blank while handles are still merging
- **Playlists** — a third browse mode for manual and generated playlists (Discover Weekly-style form). Create (`N`), rename (`e`), regenerate (`R`), generate from a library selection (`G`), add a library track (`+`), delete a playlist or drop a track (`d`). Playlists can be queued for device sync with `a` (on a plain-MTP Zune they land as `.zpl` files in `Playlists/`)
- **Device track removal** — in Device mode, `a` (and `A` on the track list) queues the current selection for removal; `D` confirms and executes the removal queue; `C` clears it. `U` dedupes copies on the device, keeping the newest. Progress is shown during removal and the device track list auto-refreshes afterward
- **Album-art rendering** — two renderers: unicode `halfblock` (default) and a 10-char luminance ramp `ascii` renderer. Press `T` to toggle; choice persists to `config.toml`. Per-album renderings are cached at `~/.cache/zytunes/art/` keyed by `(artist, album)` with `(mtime, size)` fingerprint invalidation so re-tagging refreshes automatically
- **Audio playback** — in-TUI preview of library tracks via rodio. `Space` play/pause, `n`/`p` next/previous, `<` / `>` (or `,` / `.`) scrub ±5 seconds. Press `P` to cycle the now-playing panel through auto → force-hidden → force-shown. The now-playing panel draws a live spectrum soundbar from the playing mix (stem mutes included). Each theme has its own layout, glyph alphabet (blocks, braille, ASCII, …), and colouring; `W` overrides the layout until you change theme. The bar is centered, only changes height, and shows graphic-EQ Hz under each band (`32` `64` `125` `1k` …; Pulse is a level mountain and has no Hz row). Selected rows marquee-scroll long titles
- **Stem-split playback** — press `M` while a track plays to split it into live-toggleable stems, muted/unmuted with the digit keys from a strip in the now-playing panel. Separation runs in the background — the original keeps playing and swaps into stem playback at the same position when the stems are ready — and results are cached under `~/.cache/zytunes/stems/` (10 GB LRU cap). Four recipes, selected with `recipe` in the `[stems]` table:
  - `demucs` (default) — six stems (vocals / drums / bass / guitar / piano / other) from a single Demucs `htdemucs_6s` pass, keys `1`–`6`
  - `sw` — the same six stems from a single jarredou BS-RoFormer-SW pass through [`audio-separator`](https://github.com/nomadkaraoke/python-audio-separator): better than `htdemucs_6s` on every stem, slow on CPU. `recipe = "hq"` (the retired BS-Roformer → `htdemucs_6s` cascade, which SW beats) still works and runs `sw`
  - `hq-harmony` — seven stems: the `sw` pass, then a Mel-Roformer karaoke pass splits its vocals into **lead** and **backing/harmony**. On the strip they share the Vocals cell (key `1`); press `0` to reach each one
  - `full` — fourteen stems in five passes. A crowd model runs first and pulls audience noise into its own **Crowd** stem (near-silent on studio tracks), then `sw` separates the crowd-free mix. Its vocals split into **lead** and **backing**, and the backing further into **male** and **female** voices; its drums split into **kick**, **snare**, **toms**, **hi-hat**, **ride**, and **crash** (the cymbals bleed into each other more than the shells do). The collapsed strip has seven cells (Vocals, Drums, Bass, Guitar, Piano, Other, Crowd); `0` opens Vocals, then Drums. Five model checkpoints (several GB) on first use, ~460 MB per track in the cache — this one really wants `gpu = true`

  Engines are Python subprocesses; on first use zytunes offers a one-time managed install via `uv` (CPU-only PyTorch, ~1.5 GB; the Roformer recipes also download model checkpoints of 200 MB–1 GB on first separation) after explicit consent — nothing installs at startup or during the library scan. Heads-up: Roformer inference on CPU is markedly slower than demucs — the Roformer recipes (`sw` / `hq-harmony` / `full`) really want `gpu = true`. Configure via the `[stems]` table in `~/.config/zytunes/config.toml` (`recipe`, `command`, `package`, `model`, `gpu`, `cache_max_gb`, `cache_dir` to relocate the stem cache off the default `~/.cache/zytunes/stems` — onto a roomier disk, or somewhere easy to grab the separated FLACs by hand — and `provision = "manual"` to opt out of auto-install). Separated stems are cached per **(track, recipe)** so flipping `recipe` back and forth replays instantly instead of re-separating — but each recipe in play keeps its own copy of a track's stems (sizes per recipe above; six-stem recipes run ~150–250 MB per track) against the same `cache_max_gb` (default 10), so comparing recipes across many tracks fills the cap correspondingly faster
- **Stem settings panel** — press `o` to pick the separation recipe in-TUI (engine, stem count, and CPU-cost hints per row; persists to config and takes effect on the next `M`), see which binary each engine resolved to and via which precedence rung (`[stems] command` → PATH → managed install), and see the resolved stem-cache directory and its size. Two maintenance actions from the panel: uninstall an engine (`u`) with its model checkpoints — optionally the stem cache too — or clear just the separated-stems cache (`c`) without touching any engine (the FLACs are derived data — they re-separate on the next split). Both confirm before deleting and report reclaimed space
- **Album stem pre-warming** — press `M` on an album in the sidebar to separate every track into the stem cache in the background (for offline or on-stage use). A confirmation shows track count, how many are already cached, projected disk against the cache cap, and the CPU-time expectation; progress shows in the footer (`3/12 (40%)`). Splitting a single track mid-batch suspends the batch and it resumes automatically afterwards; `M` on the album again cancels
- **Track-info inspector** — press `I` on the track list (Library, Device, or Playlists) to open a centered, scrollable popup. Library tracks show parsed metadata: title/artist/album, composer / conductor / lyricist, ISRC / barcode / catalog number, all seven MusicBrainz IDs (`mb_work_id` is scan-time only — CD rip writes the other six), ReplayGain values, audio properties (sample rate, bit depth, bitrate, channels), file size, encoder, and a lyrics preview. Device-side rows are thinner. Sections are suppressed when empty so lightly-tagged tracks stay terse. Long values (file paths, MB UUIDs) marquee-scroll inside the value column. `j`/`k` or arrows scroll, `g`/`G` top/end, `PageUp`/`PageDown` page, `Esc`/`q`/`I` close
- **Tag manager** — press `m` on a Library album or track to retag against MusicBrainz (search, pick a release, preview a field-level diff, apply). Uses the same `MusicBrainzClient` as CD import; library MBIDs auto-resolve when present. Inbox drops and `F` reuse this overlay so you confirm what will be written before files move. Artist+album search that returns nothing retries as Various Artists (soundtracks such as *Across the Universe*)
- **Playback-cache clear** — press `X` to confirm-delete the on-disk playback cache (`/tmp/zytunes-playback`)
- **Log export** — press `L` to dump the live log to `/tmp/zytunes-log.txt` and copy the path to the system clipboard
- **USB resilience** — both transports recover from transient pipe stalls with a one-shot retry (IOKit `ClearPipeStall` on macOS, libusb `clear_halt` on Linux). Read timeouts clear stalls on both bulk endpoints so the OUT pipe stays in sync with the device. When a sync/remove cascade indicates the USB session is truly gone (unplug, unrecoverable stall, read timeout) the TUI aborts remaining work, clears the session, and prompts a replug
- **Theming** — 16 built-in color themes (iTunes 2004, Gruvbox Dark/Light, Everforest Dark/Light, Tokyo Night, IBM Mainframe, Amber CRT, Windows 95, System 7, BIOS, Red Sands, Newport Lights, NeXTSTEP, WinAmp Classic, Zune Original) plus user-defined themes via `[themes."Name"]` tables in `~/.config/zytunes/config.toml`. Press `t` to open the theme picker
- **Platform USB transports** — `zune-mtp` talks MTP/MTPZ over IOKit on macOS (libusb's macOS backend fails Zune data-out transfers) and libusb on Linux. Both support listing, import, removal, track collection, and stall recovery. iPod sync is USB mass-storage + iTunesDB, not MTP
- **LAN streaming server** — `zytunes-serve` (the `zytunes-stream` crate) exposes the library over HTTP: browse/search/stream/download tracks with byte-`Range` seeking, plus on-demand stem splits served from the same cache the TUI's `M` key writes to. The Flutter client (`mobile/`) shares the TUI theme catalog (plus Bedfellow Light/Dark). The artist list speed-scrolls like an iPod click wheel: after about 20 names, further dragging ticks A→B→C with a haptic click and a list jump per letter, a large overlay, and a decaying coast after a hard flick. The client records a listen with `POST /tracks/{id}/play` once the iTunes threshold is crossed (50% of duration or 4 minutes), writing the same sidecar as the TUI. Android keeps a foreground notification so backgrounding the app does not kill the stream. Ships with a `Dockerfile` and `docker-compose.yml` that bind-mount the host music directory read-only, so the container reads tracks in place rather than copying them into a volume. See [What works: Streaming server](#streaming-server-zytunes-serve) and [`docs/stream-api.md`](docs/stream-api.md)

## Interactive TUI

<!-- TODO: add screenshot or GIF here -->

Launch the interactive terminal UI:

```
zytunes-tui
# or: cargo run --bin zytunes-tui
```

The TUI reads `music_dir` from `~/.config/zytunes/config.toml`, or falls back to the `ZYTUNES_MUSIC_DIR` env var. Every config key is listed with defaults in [`config.toml.example`](config.toml.example).

### Layout

```
┌──────────────────┬──────────────────────────────────┬──────────────┐
│  Device          │  Sidebar  │  Albums  │  Tracks   │  Keys        │
│  (Zune art,      │  (artists │  (per    │  (table   │  (context-   │
│   storage info)  │   albums  │  artist) │   or album│   sensitive  │
│                  │   or      │          │   detail  │   reference) │
├──────────────────┤   lists)  │          │   view)   │              │
│  Sync Queue      │           │          │           │              │
│                  │           │          │           │              │
├──────────────────┤           │          │           │              │
│  Log             ├──────────────────────────────────┤              │
│                  │  Footer (track count + hints)    │              │
└──────────────────┴──────────────────────────────────┴──────────────┘
```

- **Left column**: Device panel (Zune-shaped ASCII art for both families, plus a storage bar), sync queue, and log
- **Center**: 3-panel browser — sidebar, album list (when applicable), and track list
- **Right column**: Context-sensitive keybinding reference (toggle with `h`)

### Browse modes

`v` cycles through:

- **Library** (default) — browse your music library by Artists (`1`) or Albums (`2`). Digit keys become stem toggles instead while the stem strip is on screen (see Playback)
- **Device** — tracks on the connected device, organised by Artist/Album. Skipped in the cycle when nothing is connected. Sidebar header auto-labels itself "Zune: …", "iPod: …", or "GoGear: …"
- **Playlists** — manual and generated playlists. Reachable with `v` even with no device plugged in
- **CD** — the audio CD in the drive: an animated drive, the MusicBrainz match, and every track with its rip status. Skipped in the cycle when the drive is empty, and closes by itself when the disc leaves. While the footer shows `▶ CD inserted — press v` (a disc you haven't opened yet), `v` jumps straight here

The album detail view shows a ZIP disk ASCII art with album metadata (artist, album, year, track count, duration) alongside the track table.

### Keybindings

Bindings are context-sensitive. An open modal (search, help, CD import, tag manager, stem settings, confirms) consumes keys first. `1`/`2` are Artists/Albums unless the stem strip is visible and claiming those digits.

**Navigation**

| Key | Action |
|-----|--------|
| `Tab` / `Shift+Tab` | Cycle between panels |
| `Up` / `Down` | Navigate lists |
| `Left` / `Right` | Letter-group skip in the sidebar; year-group skip on the Albums panel |
| `Enter` | Sidebar: expand. Albums: open tracks. Track list: play. Sync queue: start sync |
| `1` / `2` | Switch sidebar to Artists / Albums (when stems are not claiming the digits) |
| `4` | Jump to sync queue (only if the queue is non-empty) |
| `v` | Cycle Library → Device (if connected) → Playlists → CD (if a disc is in). Jumps straight to CD while the footer's "CD inserted" alert shows |

**Library**

| Key | Action |
|-----|--------|
| `/` | Search sidebar (live filter, `Esc` to cancel). Matching folds Unicode compatibility forms, so `gore` finds an artist credited as `𝐺𝑂𝑅𝐸` |
| `s` | Cycle sort column (TrackList panel) |
| `I` | Track-info popup (TrackList panel, any browse mode) — `j`/`k` or arrows scroll, `g`/`G` top/end, `PageUp`/`PageDown` page, `Esc`/`q`/`I` close |
| `a` | Add current selection to the sync queue |
| `A` | Add all visible tracks (TrackList panel) |
| `m` | Open the MusicBrainz tag manager (Library Albums or TrackList, library loaded) |
| `F` | File + enrich: re-sort into `{AlbumArtist}/{Album}` after a MusicBrainz diff (Library mode). Sidebar artist files every album, sidebar album or Albums panel that album, TrackList the selected row's album |
| `U` | Duplicates screen for the selected artist or album (Library mode; same selection as `F`) |
| `+` | Add the selected track to a playlist (Library TrackList) |
| `G` | Open the playlist generation form (seeded by the focused artist/album/track when invoked from Library) |

**Playlists**

| Key | Action |
|-----|--------|
| `N` | New manual playlist |
| `e` | Rename the selected playlist |
| `R` | Regenerate the selected generated playlist |
| `G` | Open the generation form (Discover Weekly defaults) |
| `a` | Add the selected playlist to the sync queue |
| `d` | Delete playlist (sidebar) / drop track from playlist (track list) |

**Device**

| Key | Action |
|-----|--------|
| `c` | Connect (only when disconnected; USB detect, then MTPZ handshake on Zune or volume mount on iPod / GoGear) |
| `r` | Refresh device track list (when connected) |
| `d` | Disconnect (from any panel that does not claim `d` for dequeue / playlist delete). The iPod / GoGear volume stays mounted so `c` can reconnect without a replug |
| `a` | Queue the current selection for removal |
| `A` | Same as `a` on the current selection (not "remove all") |
| `D` | Confirm and execute the removal queue |
| `C` | Clear the removal queue |
| `U` | Dedupe copies on the device, keeping the newest |
| `B` | Dump: confirm, then copy every track off the device into `dump_dir` (default `~/zytunes-dump`). Progress shows in the sync bar; `Esc` stops it between tracks. Press it again later to pick up where it stopped |
| `X` | Confirm-clear the playback cache |

**Sync**

| Key | Action |
|-----|--------|
| `S` | Start sync (queue must be non-empty; also focuses the queue panel) |
| `Enter` (in queue) | Start sync |
| `d` (in queue) | Remove the selected queue item |
| `C` (in queue) | Clear the sync queue (Library/Playlists; Device mode `C` clears the removal queue instead) |
| `Esc` | Cancel a running sync |

**Playback & display**

| Key | Action |
|-----|--------|
| `Space` | Play / pause |
| `n` / `p` | Next / previous track |
| `<` / `>` (or `,` / `.`) | Scrub −5s / +5s while something is playing |
| `P` | Cycle now-playing panel (auto → hidden → always on) |
| `M` | Stem mixer — split the playing track into stems (first use offers a one-time engine install); press again to cancel a running job or return to normal playback. On an album in the Library sidebar, pre-warms every track into the stem cache |
| `1`–`7` | Toggle stems only while stem playback is Active **and** the stem strip is on screen (six cells, or seven under `full`, whose seventh is Crowd). A split source (lead/backing vocals under `hq-harmony`; lead/male/female vocals and six drum parts under `full`) is one cell that mutes or unmutes all its parts, shown half-filled (`◐`) when only some are audible. While `0` has a group open, the digits toggle its parts instead. Hidden player (`P`) falls digits through to Artists/Albums |
| `0` | Open the next split group on the stem strip (the vocal parts, then the drum parts under `full`) so the digits reach its parts; past the last group it collapses back. Only claimed while the strip is on screen and the recipe has a split group |
| `o` | Open the stem settings panel (pick recipe, view resolved engine + cache dir/size, uninstall engine, clear stem cache) |
| `T` | Toggle album-art style (halfblock / ASCII) |
| `W` | Cycle soundbar style (overrides the theme default until you pick a theme) |
| `L` | Dump log to `/tmp/zytunes-log.txt` and copy path to clipboard |
| `PageUp` / `PageDown` | Scroll the sync log (±10) |

Inside the stem settings panel (`o`):

| Key | Action |
|-----|--------|
| `↑` / `↓` (or `k` / `j`) | Move recipe selection |
| `Enter` | Set the highlighted recipe (takes effect on the next `M`) |
| `u` | Uninstall the selected recipe's engine — `Enter`/`y` removes the engine + model checkpoints, `Y` also deletes the stem cache |
| `c` | Clear the separated-stems cache only (confirm with `Enter`/`y`); no engine is touched |
| `Esc` | Close the panel |

**CD import**

| Key | Action |
|-----|--------|
| `i` | Always responds — opens the import overlay when the disc has a match (from the lookup or a search), otherwise toasts one of: "No optical drive detected" (no drive on the system) / "Insert a CD to import" (drive empty) / "Cannot import — {reason}" (TOC read but MB lookup failed — common reason: `musicbrainz_user_agent` not configured; `/` on the CD view searches instead) |
| `c` (during rip) | Cancel the active rip (stops the encoder and, on Linux, the disc read; skips remaining tracks). Falls through to `c` for connect when no rip is running |

In the CD view (the browser's keys — Tab, `a`, `/`, `s`… — do nothing there; app-wide keys such as `v`, `?`, Space, `n`/`p` keep working):

| Key | Action |
|-----|--------|
| `↑` / `↓` (`k` / `j`), `PgUp` / `PgDn`, `Home` / `End` | Move between tracks |
| `Enter` | Play the track off the disc (resumes / restarts it if it's the one loaded). Refused while ripping |
| `Space` | Play the track under the cursor when nothing is loaded; otherwise pause / resume |
| `i` | Open the import overlay (on the match the view shows) |
| `[` / `]` | Show the previous / next MusicBrainz match when the disc has several (country, date and barcode tell pressings apart); the rows retitle and the import overlay opens on it. Refused while ripping |
| `d` / `D` | Show the next / previous disc of a multi-disc set (`DISC 2/2` under the drive). The disc in the drive is picked by itself when MusicBrainz knows its disc ID, else by track count; this is for sets whose discs nothing tells apart. Refused while ripping |
| `/` | Search MusicBrainz by artist and album, for a disc the lookup doesn't know or matched wrongly. `Tab` switches field, `Enter` searches; releases with a disc as long as this one list first (`✓`). `Enter` on a hit makes it the disc's match (on the right disc of a set) and opens the import overlay on it; `Esc` goes back to the fields, then closes. Refused while ripping |
| `R` | Ask MusicBrainz about the disc again now, e.g. after a failed lookup (otherwise retried every 60 s). Stops CD playback; refused while ripping |
| `e` | Eject the disc (refused while a rip is reading it) |

Inside the import overlay:

| Key | Action |
|-----|--------|
| `Esc` / `q` | Cancel and close |
| `Tab` / `Shift+Tab` | Cycle focused field (Tracks → Fidelity → AlternateMatch → AutoEject) |
| `Up` / `Down` | Move track cursor (when Tracks focused) |
| `Space` | Toggle track include (Tracks) / Toggle eject preference (AutoEject) |
| `a` / `n` | Select all / none (Tracks) |
| `Left` / `Right` | Cycle the focused picker (Fidelity or AlternateMatch) |
| `[` / `]` | Cycle alternate match (any focus) |
| `d` / `D` | Next / previous disc of a multi-disc set: its tracks replace the list (any focus) |
| `f` / `F` | Cycle fidelity backward / forward (any focus) |
| `e` | Toggle auto-eject (any focus) |
| `Enter` | Start the rip |

**Tag manager** (`m`) / **File into library** (`F`, inbox)

| Key | Action |
|-----|--------|
| `q` | Close (blocked while an apply is in flight). In the search field it types the letter. Filing: end the run — this album and every queued one are skipped for the session. On the done screen it closes like any other key: a successful apply opens the next queued album, and a failed library reread holds that queue until the library reloads |
| `Esc` | Back one phase, or close from search. Filing (`F` or inbox): from the diff, close and skip that album for the session (`s` goes back to search); any filing close without an apply skips it too |
| `Tab` | Toggle artist/album search fields |
| `Enter` | Search / pick a release / apply the diff (tags + rename into `{AlbumArtist}/{Album}`). An overlay an inbox drop opened ignores the first Enter (every album of an `F` run takes it). A dest that already holds a copy is never replaced: the file is filed beside it as a numbered copy. When no field would change, the diff header says the tags already match MusicBrainz and `Enter` closes (moving on to the next queued album when filing). With changes proposed but every row turned off, `Enter` stays and asks you to select rows |
| `s` | Return to search |
| `Space` / `a` / `n` | Toggle focused field / enable all / enable none (diff preview) |
| `c` / `C` / `X`/`E` | Collapse focused track / collapse all / expand all |
| `j`/`k` or arrows | Move focus |
| `L` | On the done screen of an apply that failed on some tracks: dump the log (as `L` does elsewhere) and keep the list of failed tracks up. `Esc` there goes back to search if the library reread also failed; any other key closes |

**Duplicates** (`U`)

| Key | Action |
|-----|--------|
| `Tab` | Switch between Found and Set aside |
| `j`/`k` or arrows, `PgUp`/`PgDn` | Move |
| `Space` | Found: tick a copy, or on the kept row every copy of the song. Set aside: tick an entry |
| `←` / `→` | Found: choose the copy to keep. On a copy, keep that one; on the kept row, step through the copies. The copy kept until then is ticked to set aside; the others are unticked, since they were compared with it and not with the new choice |
| `]` / `s` | Next artist that holds a second copy; artists with none are passed over, first by their tags, then by their audio. The sidebar follows |
| `[` | Previous artist that holds a second copy |
| `p` | Play the highlighted copy (Set aside: the file in the duplicates folder); again to pause and resume. Moving to another copy of the same song and pressing `p` switches to it at the same position without a gap (staying paused if paused), to compare close matches by ear; another song starts from the top. These plays do not count in play stats, and setting aside or restoring stops them |
| `<` / `>` | Seek back / forward 5 seconds |
| `A` | Compare the whole library |
| `Enter` | Found: set the ticked copies aside, after a confirm. When the screen is on an artist, a clean run then goes on to the next artist that has copies; a run that left a file behind raises an alert and stays |
| `r` | Set aside: put the ticked entries back (the one under the cursor when none is ticked), after a confirm |
| `u` | Set aside: put the whole last run back, after a confirm |
| `x` | Set aside: move the ticked entries (the one under the cursor when none is ticked) to the system trash, after a confirm. Never a permanent delete: a file the trash will not take stays. An entry whose kept copy is no longer in the library is left, since it may be the last copy. Only the file recorded there is trashed (same size and time). On Linux, a copy on a drive whose own trash folder cannot be found or made stays set aside, instead of being copied whole to the home drive's trash. Play counts go to the kept copy; cover art goes too once nothing set aside from its folder is left and its music is not back in the library. Waits for a device transfer to finish |
| `L` | Dump the log, as elsewhere: what was left where it was, and why |
| `Esc` / `q` | Close; while moving, stop after the current song |

**General**

| Key | Action |
|-----|--------|
| `q` / `Ctrl+C` | Quit |
| `?` | Full help overlay |
| `h` | Toggle keybinding panel |
| `t` | Theme picker |

### Themes

16 built-in themes, selectable with `t`:

iTunes 2004, Gruvbox Dark, Gruvbox Light, Everforest Dark, Everforest Light, Tokyo Night, IBM Mainframe, Amber CRT, Windows 95, System 7, BIOS, Red Sands, Newport Lights, NeXTSTEP, WinAmp Classic, Zune Original

Selected theme is persisted to `~/.config/zytunes/config.toml`. You can also define your own themes by adding a `[themes."Name"]` table that inherits from a built-in `base` and overrides any colors, modifiers, border type, or accent animation:

```toml
theme = "My Custom"

[themes."My Custom"]
base = "Gruvbox Dark"
selection_bg = "#ff00aa"
progress_bar = "#00ffaa"
accent_anim = "pulse"
```

Custom themes appear in the picker alongside the built-ins. Malformed entries (unknown base, bad color, name collision with a built-in) are skipped with a stderr warning — a bad entry never breaks the picker.

### Terminal compatibility

The TUI works in any EAW-compliant terminal (Alacritty, kitty, wezterm, Zed's embedded terminal, iTerm2, Ghostty, etc.). One known exception:

- **cosmic-term** — CJK (Chinese / Japanese / Korean) text misaligns panel borders and zebra-row highlights. This is an upstream rendering bug in cosmic-term ([#325](https://github.com/pop-os/cosmic-term/issues/325), [#369](https://github.com/pop-os/cosmic-term/issues/369)): it advances the cursor by 1 cell for wide glyphs instead of the 2 cells required by Unicode East Asian Width. Our measurement code (via the `unicode-width` crate) is correct; use a different terminal for libraries with CJK metadata until cosmic-term is fixed upstream.

### Sync workflow

1. Browse your music library and press `a` to add artists, albums, or individual tracks to the sync queue
2. Press `c` to connect to the device (auto-detects via USB, performs MTPZ handshake on Zune / uses the mounted iPod or GoGear volume). A plugged-in GoGear that is not mounted still shows up so you can mount it and press `c` again (`GOGEAR_MOUNT_PATH` overrides)
3. Press `S` or switch to the queue and press `Enter` to start syncing
4. Formats the device does not play natively are transcoded (Zune → MP3 at the configured quality, default LAME `-V 2` ~190 kbps, with 200×200 art; iPod keeps WAV/AIFF/M4A/ALAC and promotes FLAC → ALAC; GoGear natives are MP3/WMA/WAV). `--quality` / `ZYTUNES_TRANSCODE_QUALITY` / `transcode_quality` select `v0`, `v2`, `v4`, or CBR 128–320; FLAC→ALAC ignores the MP3 setting
5. Progress and results appear in the log panel; device track list auto-refreshes on completion. A track already on the device (same artist, album and title) is replaced: the new copy is uploaded first, then the old one removed. If the upload fails, the old copy stays
6. If the device disconnects mid-sync (unplug, unrecoverable stall), the TUI aborts remaining items, drops the session, and tells you to replug

### CD import workflow

1. Insert an audio CD. Within ~5 seconds the footer flashes `▶ CD inserted — press v`. libdiscid reads the disc TOC, our pure-Rust `compute_disc_id` derives the MB disc ID locally, and MusicBrainz is asked for the artist/album
2. Press `v` to open the CD view. Once MusicBrainz has matched the disc the import overlay opens by itself (`i` reopens it after Esc; Enter on a track plays it off the disc). If it found nothing, or the wrong release, press `/` to search by artist and album
3. Toggle which tracks to import (`Space`), pick fidelity (`f` / `F` cycles MP3 V2 → MP3 V0 → AAC 256 → MP3 320 CBR → ALAC → FLAC → WAV — defaults to FLAC for lossless archival), cycle alternate match candidates if MusicBrainz returned more than one (`[` / `]`), switch disc of a set if it shows the wrong one (`d`), and toggle auto-eject (`e`, defaults to on)
4. Press `Enter` to start ripping. The overlay closes and the CD view shows each selected track's progress (`▓▓▓▓░░░░ 42%`, then `★ DONE` or `✗ FAILED`). Away from the view, the footer keeps a short `CD 3/12 42%` note; `c` cancels
5. Files land at `{music_dir}/{Artist}/{Album}/01 - Title.{ext}` — on a multi-disc release the disc number leads, `2-01 - Title.{ext}`, and every disc shares the album folder — with Picard-equivalent MusicBrainz tags (identity, numbering, ISRC / barcode / catalog / label, plus 6 MBIDs: track, recording, release, release-group, release-artist, and track-artist). A `.part` extension is used while writing so the dirlib scanner never sees a half-formed file
6. On completion the disc ejects automatically (unless you turned that off in the overlay, or with `cd_auto_eject = false`; the CD view shows which). The CD view stays on the results as the disc slides out, and the new tracks appear in your library on the next dirlib refresh

Set `musicbrainz_user_agent` in `~/.config/zytunes/config.toml` before first use (the public MusicBrainz host requires it per their ToS — format `app/version (contact)`, e.g. `zytunes/3.0.0-alpha (you@example.com)`). Point `musicbrainz_base_url` at a local mirror (`http://localhost:5000/ws/2`) to skip rate limits.

Other CD-import config knobs (all optional):

```toml
default_fidelity     = "flac"  # overlay default: "mp3-cbr-320" | "mp3-v0" | "mp3-v2" | "aac" | "alac" | "flac" | "wav"
cd_auto_eject        = true    # eject after a successful rip (defaults to true)
acoustid_fingerprint = true    # embed an AcoustID fingerprint at rip time (~1–15 s/track)
transcode_quality    = "v2"    # device-side MP3: "v0" | "v2" | "v4" | "cbr-128" | "cbr-192" | "cbr-256" | "cbr-320"
```

## Streaming server (zytunes-serve)

A separate binary (`zytunes-stream` crate) exposes the library over a LAN
HTTP API — browse/search/stream/download tracks, plus on-demand stem splits
served from the same cache the TUI's `M` key writes to. The Flutter client
in `mobile/` records listens via `POST /tracks/{id}/play` after the iTunes
threshold (50% or 4 minutes). Android playback keeps a foreground
notification so backgrounding the app does not kill the stream. Full API reference:
[`docs/stream-api.md`](docs/stream-api.md).

```bash
zytunes-serve [--bind 0.0.0.0] [--port 9847] --token SECRET [--music-dir PATH]
```

Configurable via CLI flags, `ZYTUNES_STREAM_*` environment variables, or a
`[stream]` table in `~/.config/zytunes/config.toml` (in that precedence
order). A **non-empty** token is required for any bind — including
loopback, which is reachable by other users on a shared host. Empty
`[stream] token` values count as unset. There is no `--allow-insecure`
escape hatch; leftover copies of that flag, `[stream] allow_insecure =
true`, or `ZYTUNES_STREAM_ALLOW_INSECURE` fail the process. Serving is
HTTP; put TLS in front on untrusted networks. The server refuses to start
otherwise, since `POST /tracks/{id}/stems` alone would let any
unauthenticated client trigger CPU-heavy separation jobs.

### Docker

```bash
cp .env.example .env   # set ZYTUNES_MUSIC_DIR and ZYTUNES_STREAM_TOKEN
docker compose up --build
```

`docker-compose.yml` builds `zytunes-stream/Dockerfile` and **bind-mounts**
your music directory read-only into the container — the library is read
straight from the host path, nothing is copied into a Docker volume. A
separate named volume persists the library/art/stem caches across restarts.
See the [Docker section of `docs/stream-api.md`](docs/stream-api.md#docker)
for the plain `docker build`/`docker run` equivalent.

## Claude Code commands

Custom [Claude Code](https://claude.ai/code) slash commands live in `.claude/commands/`:

| Command | What it does |
|---------|--------------|
| `/review` | Diffs the current branch against main, reviews for correctness, Rust idioms, cleanliness, readability, refactoring opportunities, and security. Posts findings as line-level comments on the PR, fixes them in priority order, and replies to each comment with the resolution commit. |
| `/fix-ci` | Finds the PR for the current branch, pulls failing CI check logs, correlates failures with local code, and produces a structured fix plan for approval before making changes. |
| `/triage-ci` | Same CI pull as `/fix-ci`, but stops at a categorized report (build / test / lint / flake / infra) with no code changes. |
| `/debug` | Spawns research agents on a non-trivial bug, aggregates findings into `DEBUG.md`, and ranks hypotheses with validation steps. |

`/review` and `/fix-ci` run `cargo fmt` and `cargo clippy -- -D warnings` as part of their fix workflow, and add meaningful test coverage (regression tests for bugs, edge cases for new logic) without test theatre.

## What's planned

- **Submit unknown discs to MusicBrainz** — when a CD's disc-id has no MB match, offer a one-key submission via OAuth (read endpoints don't need auth; writes do — this is the first place we'd need the OAuth flow)
- **Auto-queue ripped tracks to device** — optional toggle to enqueue freshly-ripped files for sync to a connected device, gated on `auto_queue_ripped_to_device` config

## Setup

### Prerequisites

```
brew install libusb            # required
brew install libdiscid         # required for CD detection / import (libdiscid is LGPL, dynamically linked)
brew install ffmpeg            # required for `video-sync`, CD ripping, and stem separation; optional for TUI playback of WMA files
```

On Debian/Ubuntu: `apt install libusb-1.0-0-dev libdiscid-dev ffmpeg`.

Stem-split playback (`M` in the TUI) additionally needs a Python engine: `demucs` for the default recipe, or [`audio-separator`](https://github.com/nomadkaraoke/python-audio-separator) for the `sw`/`hq-harmony`/`full` recipes. You don't have to preinstall either — on first use zytunes offers a one-time managed install via [`uv`](https://docs.astral.sh/uv/) — but an existing install works too: point `[stems] command` in `~/.config/zytunes/config.toml` at the engine binary. Both engines need `ffmpeg` on PATH to separate (audio-separator decodes through it; demucs ≥ 4.1 writes its FLAC stems through it) — already-cached stems play without it. The managed install pins `demucs==4.1.0` and `audio-separator==0.48.0`. Roformer model checkpoints download automatically on first separation into `~/.cache/zytunes/models/`.

### Zune authentication

Zune sync needs an MTPZ handshake before the session can do useful work.
zytunes does **not** ship the credentials that handshake needs. Obtain a
`.mtpz-data` file in the 5-line hex format used by the existing MTPZ /
libmtp ecosystem, then point zytunes at it (first match wins):

1. **`ZYTUNES_MTPZ_DATA`** — path to the file
2. **`mtpz_data`** in `~/.config/zytunes/config.toml`
3. **`~/.mtpz-data`** — default location

```
# copy into the default location
cp /path/to/.mtpz-data ~/.mtpz-data

# or keep it elsewhere and set the path
# ~/.config/zytunes/config.toml
mtpz_data = "/path/to/.mtpz-data"
```

Without a readable file at the resolved path, or when the handshake fails,
zytunes falls back to plain MTP (`SendObjectInfo`/`SendObject` into
`/Music/<Artist>/<Album>`, no album art). Zunes on v1.0 firmware don't
enforce MTPZ trust, so they sync this way with no credentials at all;
firmware that does enforce it rejects the writes. A playlist synced in plain
mode is written as a real `.zpl` file (track title, artist and album per
entry) into a root `Playlists` folder, replacing one of the same name; the
homebrew Zune shell reads those, matching entries to its library by tags. Set
`ZYTUNES_ZUNE_PLAIN_MTP=1` to skip the handshake even when keys are
present. The iPod backend does not use the file. See
[libmtp-zune](https://github.com/kbhomes/libmtp-zune) for protocol notes.

### Config file

Copy [`config.toml.example`](config.toml.example) to `~/.config/zytunes/config.toml` and uncomment what you need. Paths, TUI, scan/fingerprinting, MusicBrainz/AcoustID, CD import, device transcode quality, `[stems]`, `[stream]`, and custom `[themes."Name"]` tables are all there. `./install.sh --setup` copies that example (backing up any existing file) and uncomments only `music_dir`.

### Music library

Point zytunes at a folder of audio files:

1. **`ZYTUNES_MUSIC_DIR`** env var — highest priority
2. **`music_dir`** in `~/.config/zytunes/config.toml` — persistent fallback

```
export ZYTUNES_MUSIC_DIR="$HOME/Music"
```

The scanner reads tags via [lofty](https://crates.io/crates/lofty) for all common audio formats (MP3, FLAC, M4A, OGG, WAV, etc.) and falls back to the path structure (`Artist/Album/Track.ext`) when tags are missing.

### Install

```
./install.sh                  # CLI + TUI
./install.sh --setup          # write a new ~/.config/zytunes/config.toml, then install
./install.sh --setup --serve  # new config + zytunes-serve
```

This builds release binaries and installs `zytunes` (CLI) and `zytunes-tui` (interactive TUI) to `/usr/local/bin/`. The LAN streaming server (`zytunes-serve`) is optional — pass `--serve` (or `--all`) to build and install it too.

`--setup` is the first-time wizard: it asks for your music library (default `~/Music`, or `xdg-user-dir MUSIC` when that tool is on PATH), then copies [`config.toml.example`](config.toml.example) to `~/.config/zytunes/config.toml` with only `music_dir` uncommented (any existing file is moved to `config.toml.bak`). Photo/video, cache, stems, and MTPZ stay commented — uncomment them in the file when you need them. To uninstall:

```
./uninstall.sh
```

Or build and run directly without installing:

```
cargo build
cargo run
```

Connect a Zune, iPod, or GoGear via USB, then run the tool.

### Debugging

USB-level debug logging can be enabled via environment variables:

```
IOKIT_USB_DEBUG=1 cargo run       # Trace native IOKit USB reads/writes
ZYTUNES_DUMP_ART=1 cargo run      # Dump the exact JPEG bytes sent for album art to /tmp/zytunes-last-art.jpg
ZYTUNES_USB_RESET=1 cargo run     # Linux/libusb: reset the Zune on open (only for a device stuck in cold suspend)
```

Zune diagnostic probes (MTP session required):

```
zytunes probe props [format]      # properties the device advertises (default MP3)
zytunes probe playcount [obj]     # UseCount / Rating / SkipCount for an audio object
zytunes probe zmdb-dump <out>     # raw ZMDB binary (firmware 3.0+)
zytunes probe all-props [obj]     # every prop on an object, ignoring the supported list
zytunes probe vendor-op <code> …  # read-only vendor ops (allowlist)
```

## Architecture

### USB architecture

The Zune uses MTPZ — Microsoft's encrypted extension to MTP — which requires a cryptographic handshake before the device exposes any storage. That handshake involves data-out USB operations (host sending data to the device).

**macOS:** USB can go through libusb (`rusb`) or IOKit. Standard MTP ops (OpenSession, GetStorageIDs) work via libusb; MTPZ data-out (`SendWMDRMPDAppRequest` for the certificate exchange) returns `GeneralError (0x2002)` via libusb and succeeds via IOKit. zytunes therefore uses `rusb` only for descriptor-based detection, and `zune-mtp`'s IOKit transport for all MTP/MTPZ I/O.

**Linux:** libusb talks to the kernel USB stack directly, so the same `zune-mtp` session runs on `LibusbTransport`. Stall recovery (`clear_halt` + one-shot retry, dual-endpoint timeout clear, `UsbFatal` on unplug) matches the IOKit backend.

iPod Classic is USB mass-storage with an on-disk iTunesDB — no MTP.

### Native MTP backend (zune-mtp)

The `zune-mtp/` workspace crate provides a Rust MTP/MTPZ stack:
- **transport/iokit.rs** — macOS IOKit USB transport: device/interface discovery via `IOServiceMatching`, bulk pipe read/write via `IOUSBInterfaceInterface` vtables. Automatic `ClearPipeStall` recovery (with a one-shot retry) on recoverable IOKit errors; on read timeouts the transport clears stalls on both bulk endpoints. `read_container_with_timeout(secs)` lets callers supply longer windows for slow operations (e.g. album-art commits to flash)
- **transport/libusb.rs** — Linux libusb transport with the same stall-recovery / `UsbFatal` classification
- **container.rs** — MTP/PTP container format: command, data, and response container building and parsing
- **session.rs** — MTP session management: OpenSession, GetDeviceInfo (best-effort; some firmware returns `0x2006` and we fall back to device property `0xD404` for firmware strings), GetStorageIDs, GetStorageInfo, GetObjectHandles, GetObjectInfo, SendObjectInfo/SendObject, DeleteObject, SetDevicePropValue, GetObjectPropsSupported, GetObjectPropList, SetObjectPropValue, SendObjectPropList, GetObjectReferences, SetObjectReferences. `SetObjectPropValue` uses a 45 s response timeout because the Zune can take many seconds to commit large values (album art) to flash
- **mtpz.rs** — Full MTPZ handshake: SessionInitiatorVersionInfo setup, RSA-1024 signature, AES-128-CBC decryption, CMAC verification, certificate exchange
- **proplist.rs** — MTP ObjectPropList builder for SendObjectPropList: constructs binary property list payloads with string, u16, and u32 property types
- **transport/iokit_ffi.rs** — Raw FFI declarations for IOKit/CoreFoundation

The `NativeSession` in `app/src/mtp/native.rs` wraps `zune-mtp` and implements the `DeviceSession` trait, providing ls, import, rm, and track collection. Device-scoped caches (`track-cache`, library handles, sync progress) default under `$HOME` as `~/.zytunes-*-{serial}` and honor `ZYTUNES_CACHE_DIR` (the workspace `.cargo/config.toml` points it at `./.zytunes-cache`).

## What's known

| Topic | Details |
|---|---|
| USB Vendor ID | `0x045e` (Microsoft) |
| USB Product ID (media mode) | `0x0710` |
| USB Product ID (firmware update) | `0x0711` |
| USB Product ID (MTP alternate) | `0x0712` |
| USB Product ID (Zune HD media) | `0x063e` |
| Transfer protocol | MTPZ (MTP with encrypted Zune extensions) |
| Authentication | RSA-1024 certificate exchange + AES-128-CBC + CMAC |
| macOS USB transport | IOKit required for MTPZ data-out; libusb fails that path |
| Linux USB transport | libusb (`rusb`) with stall recovery |
| Device storage layout | Root dirs: Albums, Music, Podcasts, Series |
| Music organization | Music/{Artist}/{Album}/{Track} hierarchy |
| Play counts / ratings | MTP `0xDC91` UseCount, `0xDC8A` Rating, `0xDC92` SkipCount via bulk `GetObjectPropList` |
| MTP version | 1.0 with 85 supported operations |

## Zune MTP error codes

Error codes encountered during development and what they mean in the Zune context:

| Code | Name | Meaning on Zune |
|---|---|---|
| `0x2001` | OK | Success |
| `0x2002` | GeneralError | Operation rejected. On macOS with libusb: returned for ALL data-out MTP operations (the IOKit gap). Firmware also returns this for `DeleteObject` on a non-empty folder; `rm` walks children first so that path is not the user-facing `rm` behaviour. |
| `0x2006` | ParameterNotSupported | Seen from GetDeviceInfo on some firmware/states. The session still calls it after OpenSession and falls back to device property `0xD404` for the firmware string. |
| `0x2008` | InvalidStorageID | Storage ID doesn't exist (storages are hidden until MTPZ auth completes) |
| `0x200f` | SessionNotOpen | Returned by EnableTrustedFilesOperations when MTPZ confirmation step was not accepted by the device |
| `0x2013` | StoreNotAvailable | Returned for GetObjectHandles on all-storages before MTPZ authentication |
| `0x2016` | InvalidCodeFormat | File format not supported by device. The Zune rejects FLAC, OGG, WAV, OPUS. Only MP3, WMA, and AAC are accepted. |
| `0xa803` | InvalidObjectPropValue | A metadata property value was rejected. Triggered by embedded album art larger than ~200x200px. Resizing art to 200x200 JPEG before import fixes this. |
| `0x201d` | InvalidParameter | Returned by OpenSession when a session is already open. The Zune auto-opens a session on USB connect, so this is normal. |

## What's unknown

- **Firmware-dependent behavior** — product IDs and MTP behavior may vary across firmware versions. SkipCount (`0xDC92`) is in the same neighbourhood as UseCount/Rating; v1.4 may reject it, in which case the merge sees a zero delta

## Project structure

```
app/                 — CLI + TUI (Cargo package name `zytunes`)
  src/
    main.rs          — CLI entry point (ls, push, rm, dump, sync, library, scan, photo-sync, video-sync, probe)
    lib.rs           — public API, sync engine, SyncType enum; re-exports transcode
    transcode.rs     — audio transcode (symphonia + LAME; FLAC→ALAC ffmpeg) and video WMV ffmpeg
    device/
      mod.rs         — DeviceBackend trait, DeviceCapabilities, DeviceFamily
      zune.rs        — ZuneBackend: rusb-based scan, opens NativeSession
      ipod.rs        — IpodBackend: mounted-volume scan, opens IpodSession
    mtp/
      mod.rs         — DeviceSession trait, TrackMeta
      native.rs      — Zune session (NativeSession on zune-mtp)
      ipod_session.rs— iPod session (IpodSession on ipod-db)
      parse.rs       — DeviceEntry struct and parsing utilities
      zmdb.rs        — Zune Metadata Database parser (vendor op 0x9217)
    library.rs       — MusicLibrary trait and shared Track type
    library_layout.rs— inbox sibling path, album-artist clusters, filename sanitise
    dump.rs          — copy every track off a device into a local folder
    dirlib.rs        — DirectoryLibrary: recursive folder scanner (lofty tags + path fallback)
    cache.rs         — on-disk cache for the directory scanner
    paths.rs         — device-scoped cache paths (ZYTUNES_CACHE_DIR aware)
    cd/              — CD import (discid, drive, rip, metadata tagging)
    musicbrainz.rs   — MusicBrainz WS2 client
    tag_ops.rs       — tag-manager field diffs / apply
    playlist.rs / playlist_store.rs — playlist model + on-disk store
    stems.rs         — recipes, engines (demucs / audio-separator), stem cache (LRU)
    stems/
      process.rs     — shared engine-subprocess driver (drains, cancel, teardown)
      provision.rs   — stem-engine discovery + uv-managed install
    tui/
      main.rs        — TUI entry point (zytunes-tui binary)
      app.rs         — application state, panel navigation
      app/
        keys.rs      — keyboard dispatch (modals then global map)
        events.rs    — background-worker event handlers
      ui/mod.rs      — ratatui widget rendering (layout, panels, overlays, album-art cache)
      background.rs  — background worker thread (device I/O, sync, removal, library loading, album-art load)
      anim.rs        — theme-aware animations
      audio.rs       — local audio playback (rodio), stem playback commands
      audio/
        stem_mix.rs  — stem mixing Source with live per-stem gains
      theme.rs       — Theme struct, built-in presets, user-theme merge
      config.rs      — TOML config file (~/.config/zytunes/config.toml)
zune-mtp/            — native MTP/MTPZ library (workspace crate)
  src/
    lib.rs           — crate root, public API, MtpError
    transport/       — IOKit (macOS) and libusb (Linux) USB transports, ClearPipeStall / clear_halt recovery
    container.rs     — MTP/PTP container format
    session.rs       — MTP session
    mtpz.rs          — MTPZ authentication
    proplist.rs      — MTP ObjectPropList builder
  examples/          — standalone integration tests (connect, ls, tracks, import, MTPZ primitives)
ipod-db/             — pure-Rust iTunesDB parser/writer (workspace crate)
  src/
    lib.rs           — crate root
    itunesdb.rs      — iTunesDB reader
    itunesdb_write.rs— mhit/mhbd writer (libgpod-port), hash58 signing
    artwork/         — ArtworkDB + ITHMB thumbnail writer
    detect.rs        — iPod volume/mount detection
    fs.rs            — iPod_Control path helpers
    hash.rs          — hash58 signing
    encoding.rs      — UTF-16 helpers
zytunes-stream/      — LAN HTTP server (`zytunes-serve` binary)
mobile/              — Flutter LAN client
```

## Reference libraries

| Library | Role | Link |
|---|---|---|
| **libmtp-zune** | Protocol documentation. The `mtpz.md` file has the most detailed public description of the MTPZ handshake. zytunes does not vendor handshake credentials. | [kbhomes/libmtp-zune](https://github.com/kbhomes/libmtp-zune) |

### Other references

- [libmtp](https://github.com/libmtp/libmtp) — open-source MTP library with some Zune-specific code paths
- [OpenZDK](https://github.com/ZuneRedux/openZDK-quick-start-kit) — community effort to reverse-engineer Zune internals (Zune HD focused)
- [USB MTP spec](https://www.usb.org/document-library/media-transfer-protocol-v11-spec-and-mtp-v11-adopters-agreement) — the official MTP 1.1 specification

## License

MIT — see [LICENSE](LICENSE). Third-party notices in [THIRD_PARTY.md](THIRD_PARTY.md).

## Trademarks

"Zune" is a trademark of Microsoft Corporation. "GoGear" is a trademark of Koninklijke Philips N.V. "iPod" and "iTunes" are
trademarks of Apple Inc. zytunes is an independent interoperability tool and
is not affiliated with, endorsed by, or sponsored by Microsoft or Apple. All
product names are used under nominative fair use for the sole purpose of
describing compatibility with the named devices.
