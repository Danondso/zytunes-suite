# CLAUDE.md

## Commands

```bash
cargo build                   # app crate (default-members = app): CLI + TUI
cargo build --workspace       # all crates, incl. zytunes-stream
cargo run -- <command>        # CLI: ls, push, rm, dump, sync, library, photo-sync, video-sync, help
cargo run --bin zytunes-tui   # TUI
cargo test                    # app crate; --workspace for all, -p zune-mtp / -p ipod-db for one
cargo fmt && cargo clippy -- -D warnings
./install.sh [--setup] [--serve]   # release build into /usr/local/bin (--serve adds zytunes-serve)
./uninstall.sh
ZYTUNES_CD_TEST=1 cargo test --test cd_hardware -- --ignored   # needs a real disc in the drive
```

## What this is

Rust tool that syncs music (and, on the Zune, photos/videos) to a Microsoft Zune, classic iPod, or Philips GoGear from macOS and Linux, plus a ratatui TUI (`zytunes-tui`) for browsing the library/device, sync queue, playback, stem-split playback, CD import, and tag-based filing. The device is detected over USB and driven with the protocol it needs: MTPZ (encrypted MTP) for the Zune, iTunesDB writes over mass storage for the iPod, plain file copy under `MUSIC/` for GoGear.

## Map

Virtual Cargo workspace; all crates set `rust-version = "1.98"`.

- `app/` (package `zytunes`): CLI (`main.rs`) and TUI (`tui/`), plus the library logic in `src/`.
- `zune-mtp/`: MTP/MTPZ over direct IOKit FFI (macOS), libusb fallback for other hosts, MTP/IP (TCP) transport.
- `ipod-db/`: iTunesDB / ArtworkDB parser and writer, hash58.
- `zytunes-stream/`: `zytunes-serve` HTTP server.
- `mobile/`: Flutter LAN client (not a Cargo member).

Inside `app/src/`:
- `device/`: `DeviceBackend` + `DeviceCapabilities` per family (zune, ipod, gogear, `ipod_models` for model labels). CLI and TUI iterate backends (Zune, then iPod, then GoGear) rather than hardcoding one.
- `mtp/`: `DeviceSession` trait and its per-device implementations (`native.rs` Zune, `ipod_session.rs`, `gogear_session.rs`), `zmdb.rs` (Zune metadata DB fast path).
- `transcode.rs`: device transcode pipeline. `stems.rs` + `stems/`: stem recipes, engines, cache, subprocess driver, provisioning.
- `library.rs` / `dirlib.rs` / `cache.rs`: library trait, directory scanner, scan cache. `track_ids.rs`: stable track-ID registry. `tag_ops.rs` / `library_layout.rs` / `picard_keys.rs`: tagging, filing, inbox.
- `cd/`: disc ID, drive/TOC, Linux sector reader, rip, rip tagging. `musicbrainz.rs`: MB client.
- `paths.rs`: cache paths, MTPZ data path, `atomic_write_json`.
- `tui/`: `app.rs` state with input in `app/keys.rs` and background events in `app/events.rs`; `background.rs` worker thread (`BgCommand`/`BgEvent` over mpsc); `audio.rs` + `audio/` playback; `ui.rs` + `ui/` rendering; `theme.rs`; `config.rs` (`~/.config/zytunes/config.toml`).

`README.md` has longer user-facing architecture notes, Zune MTP error codes, and the project structure. `DEBUG.md` has the iPod bring-up investigation.

## Device constraints

### Zune
- Accepts only MP3, WMA, AAC; no lossless container, so FLAC is transcoded to MP3 (`lossless_target = None`).
- Use `zune-mtp`'s IOKit transport, not libusb, on macOS: libusb fails the data-out transfers the MTPZ handshake needs. `rusb` is used only for detection.
- MTPZ handshake credentials are not shipped. Path: `ZYTUNES_MTPZ_DATA`, then `mtpz_data` in config, then `~/.mtpz-data`. iPod/GoGear don't need them.
- Missing keys, a failed handshake, or `ZYTUNES_ZUNE_PLAIN_MTP` put `NativeSession` in plain mode: `SendObjectInfo`/`SendObject` under `/Music/<Artist>/<Album>`, no `SendObjectPropList`, no art. v1.0 firmware rejects the MTPZ certificate step (`0x2002`) but doesn't enforce trust. Plain mode must never issue the firmware-3.0 vendor ops (ZMDB, sync progress): a v1.0 responder can wedge on them instead of answering `0x2005`.
- The libusb transport doesn't reset the device on open (it re-enumerates and stales the handle); `ZYTUNES_USB_RESET=1` opts back in.
- The device auto-opens a session on connect, so OpenSession returning `0x201d` is normal. GetDeviceInfo is unsupported (`0x2006`), so skip it.
- SessionInitiatorVersionInfo (`0xD406`) must be set before the MTPZ handshake.
- Data-out operations need the container header and the payload sent as separate bulk writes.
- Album art: max 200x200 JPEG, since larger art fails with `0xa803`. `SetObjectPropValue` (art commits to flash) can take tens of seconds, so it uses a 45 s timeout; 30 s cascaded into wedged sessions. One bad art payload can poison the session, so `NativeSession` disables art for the rest of the session after the first failure. Art is re-encoded defensively (RGB8, quality 85, no ICC/EXIF) to dodge the firmware's JPEG decoder bug; `ZYTUNES_DUMP_ART=1` writes the last payload to `/tmp/zytunes-last-art.jpg`.
- Pre-3.0 firmware rejects `GetDeviceSyncProgress`. `save_sync_progress` must stay silent then, not warn on every sync.
- Transient pipe stalls are retried once after `ClearPipeStall`. On a read timeout, both bulk endpoints are cleared so the OUT pipe doesn't desync. A failed retry or a `ReadPipe` timeout (`0xe00002c0`, `0xe00002ed`) means the session is dead until a physical replug. The transport raises `MtpError::UsbFatal`, which becomes `DeviceError::DeviceGone`. The worker's `is_device_gone` (typed variant plus a string-sniffing fallback for paths that stringify early) then aborts the remaining queue and reports a disconnect. Don't let fallbacks (for example ZMDB → slow handle walk) cascade over a dead pipe.
- Folder deletes don't cascade: `DeleteObject` on an association leaves orphaned children. `rm` walks post-order (`delete_recursive`) and invalidates the library cache for the path. Stale cached artist/album handles passed to `send_object_prop_list` halt the OUT pipe on v1.4 and fail every queued track.

### iPod (classic)
- FAT-formatted only; HFS+ iPods are identified (shown read-only) but not writable.
- Some firmware paths match `.mp3`/`.m4a` case-sensitively, so files under `iPod_Control/Music/F00..F49/` get lowercased extensions.
- `id_0x24` must come from `mhbd+0x24`, not `db_id`. Otherwise the iPod silently discards the database.
- Existing tracks round-trip via raw mhit blob replay to keep unknown fields. New tracks get IDs from `FIRST_IPOD_ID = 52` and iTunes-matching constants.
- `Play Counts` is deleted after import (libgpod parity); otherwise stale entries accumulate.
- FLAC is promoted to ALAC via ffmpeg (`-c:a alac -vn`); `-vn` is deliberate, since art goes through ArtworkDB.
- The port is written from scratch against libgpod, not a wrapper. See `DEBUG.md`.

### GoGear (Philips ViBE and other flash models)
- USB mass storage, not MTP. Don't unmount on disconnect, and don't add sudo/udev rules to `install.sh`: the desktop session mounts the volume, and `GOGEAR_MOUNT_PATH` overrides when automount doesn't.
- Detection reports a plugged-in but unmounted stick so the TUI can ask for a mount instead of saying "No devices".
- Never list, import into, or delete firmware-owned `_system/`. No media DB (the device indexes ID3 after unplug). Native formats are MP3, WMA, and PCM WAV. Playlist/photo/video sync is out of scope.

## Transcoding

- `transcode_for_device` tries lossless promotion (device `lossless_target`), then the pure-Rust MP3 path (symphonia → LAME → id3 + art), then passthrough for native formats. ffmpeg is needed only for ALAC, `video-sync` (WMV2/WMAv2), CD ripping, stem separation, and WMA playback.
- Quality precedence: `--quality` > `ZYTUNES_TRANSCODE_QUALITY` > config `transcode_quality` > `v2`. An invalid CLI value errors; an invalid env or config value warns and falls back.
- Two symphonia versions are in the tree: rodio pulls 0.5 for playback, and the transcoder uses 0.6. `opt-simd` stays off on 0.6 because its FFT path changes AAC/Vorbis output in the last float bits.
- The 0.6 isomp4 demuxer ignores edit lists, so M4A decodes with AAC priming and padding untrimmed. The transcoder therefore holds back trailing zero frames and drops them at EOF. Zeros between non-zero audio are kept.
- `compute_fingerprint` decodes with `gapless(false)` so fingerprints match those made before the 0.6 upgrade. Known-answer tests pin the fingerprint and the PCM fed to LAME, not the MP3 bytes, which differ between arm64 and x86_64.
- Mono goes through `MonoPcm`, with the channel count from codec params. Use `FlushGap` on standalone flush.
- Temp outputs are `{stem}-{path-hash}.{ext}`, so two `01 - Intro.flac` files in one batch don't clobber each other.

## Library, track IDs, and filing

- Track IDs come from the `track_ids` registry (`track-ids-{root-hash}.json` in the shared cache root). Never derive an ID with `hash_path`; look the track up (`track_by_location`) or use the row's `library_id`. A file's first ID is the hash of its first path, so pre-registry IDs stay valid. Deleting the registry detaches moved tracks from their playlists, play stats, and stem-cache entries.
- The registry is looked up by the normalised root string, so the TUI must pass the root the library was scanned from (`App::music_root`), not the config value.
- A scan drops an entry only when the walk proves the file is gone (`Walk::proves_gone`). An unmounted volume or unreadable folder must not wipe the IDs of moved tracks.
- A registry that exists but can't be read is never overwritten: a scan keeps its cached IDs, and an apply that would move files is refused before anything moves. An unparseable registry is moved aside to `.corrupt`.
- Every read-modify-write holds a lock on a sibling `.json.lock`, so a second process (for example `zytunes-serve`) waits. The scan's directory walk runs inside that lock, because a walk taken before the wait would "prove" just-moved files gone.
- Anything that applies a tag diff and then reads the library calls `tag_ops::apply_and_record_moves`, not `apply_release_diff`. That way IDs move with the files and no ID-keyed store needs re-keying.
- Filing never replaces, overwrites, or deletes audio. A taken destination gets a numbered sibling (`01 - Song (2).flac`), enforced by the link-based move itself rather than a pre-check. Folders are never renamed; destination folder names adopt the spelling already on disk (case or Unicode-normal-form differences). Sidecars follow the audio once a folder is emptied of audio, never overwrite, and anything left behind is reported in `sidecar_errors`.
- `filing_model_tests.rs` checks filing invariants over random apply sequences. When filing gains a case, extend its vocabulary rather than adding one more example test.
- The dirlib cache has a `CACHE_SCHEMA_VERSION`. Bump it when `Track`'s on-disk shape changes, or new fields stay `None` until each file's mtime changes. New `Option` fields on `Track` use `#[serde(default, skip_serializing_if = "Option::is_none")]`.
- `tui/config.rs` `update_contents()` refuses to write over an unparseable config, so a stray keypress can't clobber hand-edited fields.

## Caches

- Device caches (`~/.zytunes-{track-cache,library-cache,sync-progress}-{serial}`) honor `ZYTUNES_CACHE_DIR`, which `.cargo/config.toml` sets to `./.zytunes-cache` per worktree.
- The shared root `~/.cache/zytunes` (or config `cache_dir`) deliberately ignores `ZYTUNES_CACHE_DIR`, so worktrees reuse one scan. It holds the dirlib cache, the track-ID registry, `stems/`, `models/` (audio-separator checkpoints; the engine's own default is under `/tmp`, which is wiped on reboot), and `art/`.
- Stem cache entries are keyed `{track_id:016x}-{cache_id}`, so recipes coexist and a filed track stays a hit. A hit also needs the `(mtime, size)` fingerprint to match, so a retagged file re-separates. Entries are staged in `{key}.tmp` and renamed into place. The cache is LRU-pruned to `[stems] cache_max_gb` (default 10) and can be moved with `[stems] cache_dir`. `zytunes-serve` uses the same key.

## Stems

- Recipes (`[stems] recipe`): `demucs` (default, 6 stems), `sw` (Roformer, 6), `hq-harmony` (7, adds lead/backing vocals), and `full` (14, five audio-separator passes). Legacy `hq` reads as `sw`. Bump a recipe's `cache_id` when its checkpoint changes. Checkpoints and both engine packages are version-pinned so the argv contract can't drift.
- A stem's index is its position in the active layout (UI cells, digit keys, gain slots, filenames). There is no global `StemKind` index.
- Engines are discovered at use time (`[stems] command`, then PATH, then `~/.local/share/zytunes/bin`) and installed through `uv` only after explicit consent in the TUI, never at startup. CPU installs pin PyTorch's CPU index for both engines. `--with numpy` is demucs-only.
- Engine subprocesses get their own process group and null stdin. A background-group child reading the TTY gets SIGTTIN and the kernel stops the whole group, which demucs' ffmpeg decode once did. Cancel kills the group, not just the child, so `curl | sh` grandchildren die too. Live children are swept on TUI quit because macOS has no PDEATHSIG, and an orphaned demucs holding the HuggingFace lock wedges every later separation. A child that already finished keeps its real outcome even if a cancel races it.
- Stem jobs carry a monotonic `job_gen` that every event echoes back; handlers ignore stale generations. A new job supersedes (cancels) the previous one. A track change detaches an in-flight split (bumps `job_gen` without cancelling) so it finishes into the cache; cancelling killed every CPU split longer than the rest of the song. An engine install keeps its Provisioning status, since resetting it invited a second consent that killed the running download.
- Stem playback mixes into one source (`StemMixerSource`), because parallel sinks drift on pause/scrub. Decoders are seeked before the mixer wraps them. Swap and scrub build the new source before touching the old one, so a build failure leaves playback running.
- Digit/`0` stem keys are claimed only while stems are Active and the strip is visible; a hidden strip must not swallow sidebar keys.
- Roformer recipes are much slower than demucs on CPU (`[stems] gpu = true`).

## CD import

- libdiscid is required at build time (pkg-config, no vendored copy) and at run time. It is dynamically linked because it's LGPL; it's attributed in `THIRD_PARTY.md`.
- ffmpeg is required for ripping. Detection works without it, and a rip fails fast with a friendly error.
- The public MusicBrainz host needs `musicbrainz_user_agent` (`app/version (contact)`); without it the disc shows UNKNOWN. Mirrors (`musicbrainz_base_url`) bypass the UA check and the 1 req/s limit. A mirror answers 503 for searches while reindexing; the retries make the worst case about 33 s on the worker thread.
- Detection polls every 5 s from the TUI tick; the worker has no timer. Only the TOC is re-read: MB answers are cached per disc ID (`DiscLookupCache`), and `R` clears that cache. `detect_in_flight` is cleared by the settled status, not by `Reading`. The poll is skipped while a CD plays, because it would make the drive seek away from the audio.
- On Linux, CD audio is read with the `CDROMREADAUDIO` ioctl (`cd::read::TrackReader`), not ffmpeg's libcdio input. libcdio treats the disc as one stream, so `-map 0:N` ripped the whole disc as track 1. It also probes for about 4 s per open and hangs (ignoring SIGTERM) on end-of-disc overread. The reader's output is byte-identical to ffmpeg's. A stopped reader must error with a non-`Interrupted` kind, because `io::copy` retries `Interrupted` forever. A read failure mid-track is `RipError::DiscRead` even if the encoder exited cleanly. On the playback callback, `CdSource` never blocks on the drive; scrubbing stops the old read first, because two reads thrash the drive. macOS encodes the mounted AIFF directly. There is no error correction.
- Rips write `{dest}.{ext}.part`, tag it, then rename it into place, so the extension-based scanner never sees partial files.
- Rip cancel is an `Arc<AtomicBool>` inside the `RipAndImport` request that the app sets directly. The worker runs the whole rip inside one command, so a cancel command would sit unread. A cancelled track doesn't count as failed. An auto-eject failure goes to the log, not the rip result.
- CD playback rows never resolve against the library, because the name fallback would match a ripped copy. That means no play stats and no stems for CD playback.
- The import overlay holds a clone of the disc data, so a re-detect mid-edit can't wipe the selection.
- The Disc view runs only its own keys and the app-wide keys (`handle_app_key`), never `handle_browser_key`, so browser bindings can't act on the hidden browser.
- Tagging writes Picard-compatible fields, spelled per container via `picard_keys.rs` (lofty's generic `Tag` can't hold arbitrary keys), and accepts any spelling on read. lofty quirks handled in `cd/metadata.rs`:
  - Vorbis/APE/RIFF INFO are saved through the concrete tag type, because the generic writers drop every field without an `ItemKey`.
  - ID3v2 comment/lyrics frames with a `\0\0\0` language are repaired before saving, because lofty refuses to write them. Repair never loses comment text.
  - An existing ID3v1 tag gets the edited values overlaid.
  - WAV is promoted to ID3v2.
  - Years come from `dirlib::tag_year`, not lofty 0.25's `Accessor::date`.
- Rip-time AcoustID fingerprinting (`acoustid_fingerprint`, default on) is separate from scan-time `fingerprinting`. AcoustID UUID lookup is parked; see `docs/acoustid-uuid-plan.md`.

## TUI notes

- Background event handlers can't reach `audio_tx`, so they queue audio commands through `pending_audio_commands`.
- rodio 0.22's `DeviceSink` `eprintln!`s on drop, which corrupts the TUI, so `log_on_drop(false)` is called right after construction. For the same reason, cache diagnostics go through a `Logger` that the TUI routes to the `SyncMessage` channel rather than stderr.
- Track-info popup: the library `Track` is resolved once on open, because a per-frame lookup is O(N) per tick. It's Library-mode only, because device tracks lack extended metadata.

## Known limitations

- cosmic-term renders CJK wide glyphs as 1 cell, so borders misalign (pop-os/cosmic-term#325, #369). Our `unicode-width` measurement is correct. Don't halve CJK widths or sniff `$TERM_PROGRAM`, because that breaks compliant terminals. Point users to another terminal.

## README sync mapping

When a user-facing change lands, the README places to update are:
- Keybindings and in-panel actions: the table under "Keybindings", plus any modal sub-table (stem settings panel, CD import overlay). Every key the input handler claims gets a row.
- Config keys: the `[stems]` / config knob lists and the matching bullet under "What works".
- New features: a bullet under "What works", or "What's planned" until it ships; move it when its status changes.
- CLI commands and flags: the command list and any workflow section that uses them.

## Releases

`.github/workflows/release.yml` computes the bump from commit prefixes on `main` since the last `v*` tag. Releases are tag-only: `main` is protected, so the workflow commits the version bump off `main`, tags it, and builds from the tag. Tags are the source of truth for the version. Don't bump `app/Cargo.toml` on `main`; it keeps its last hand-set version.

| Prefix | Bump |
|---|---|
| `feat:` | minor |
| `fix:`, `perf:` | patch |
| `feat!:` / `BREAKING CHANGE` | major |
| `docs:`, `chore:`, `refactor:`, `ci:`, `test:`, `style:` | none |

## Slash commands (`.claude/commands/`)

- `/review`: reviews the branch diff, posts PR line comments, fixes them, and replies to each.
- `/fix-ci`: diagnoses failing PR checks and proposes a fix plan.
- `/triage-ci`: categorises CI failures by type and severity; doesn't fix them.
- `/debug`: runs parallel research agents into `DEBUG.md` and produces ranked hypotheses.
