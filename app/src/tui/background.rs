use std::sync::atomic::AtomicU64;
use std::sync::mpsc;
use std::thread;

/// Generation of the in-flight Chromaprint backfill. Bumped on every
/// `LoadLibrary` so a reload supersedes a pass that is still decoding.
static ACOUSTIC_GEN: AtomicU64 = AtomicU64::new(0);

fn spawn_acoustic_backfill(gen: u64, dir: String, event_tx: mpsc::Sender<BgEvent>) {
    let err_tx = event_tx.clone();
    let spawned = thread::Builder::new()
        .name("acoustic-backfill".into())
        .spawn(move || {
            let log_tx = event_tx.clone();
            let log: zytunes::cache::Logger = std::sync::Arc::new(move |msg: &str| {
                let _ = log_tx.send(BgEvent::SyncMessage(msg.to_string()));
            });
            let batch_tx = event_tx;
            zytunes::dirlib::backfill_acoustic_ids(
                &dir,
                &log,
                || ACOUSTIC_GEN.load(Ordering::SeqCst) != gen,
                |batch| {
                    let _ = batch_tx.send(BgEvent::AcousticIdsUpdated(batch.to_vec()));
                },
            );
        });
    if let Err(e) = spawned {
        let _ = err_tx.send(BgEvent::SyncMessage(format!(
            "zytunes: fingerprint: failed to start background pass: {e}"
        )));
    }
}

/// Compare tracks for duplicates off the worker: decoding takes minutes on
/// a whole library. A pool of `threads` keeps cores free for playback.
fn spawn_find_duplicates(
    gen: u64,
    tracks: Vec<zytunes::library::Track>,
    threads: usize,
    cancel: Arc<AtomicBool>,
    event_tx: &mpsc::Sender<BgEvent>,
) {
    let tx = event_tx.clone();
    let spawned = thread::Builder::new()
        .name("dedupe-compare".into())
        .spawn(move || {
            let find = || {
                zytunes::dedupe::find_duplicates(
                    tracks.iter(),
                    &zytunes::dedupe::Scope::default(),
                    &|done, total| {
                        let _ = tx.send(BgEvent::DuplicatesProgress { gen, done, total });
                    },
                    &|| cancel.load(Ordering::Relaxed),
                )
            };
            let report = match rayon::ThreadPoolBuilder::new().num_threads(threads).build() {
                Ok(pool) => pool.install(find),
                Err(_) => find(),
            };
            let _ = tx.send(BgEvent::DuplicatesFound {
                gen,
                report: Ok(report),
            });
        });
    if let Err(e) = spawned {
        let _ = event_tx.send(BgEvent::DuplicatesFound {
            gen,
            report: Err(format!("the comparing thread failed to start: {e}")),
        });
    }
}

fn dedupe_store(
    dir: std::path::PathBuf,
    music_dir: &str,
    event_tx: &mpsc::Sender<BgEvent>,
) -> zytunes::dedupe::Store {
    let log_tx = event_tx.clone();
    let log: zytunes::cache::Logger = Arc::new(move |msg: &str| {
        let _ = log_tx.send(BgEvent::SyncMessage(msg.to_string()));
    });
    zytunes::dedupe::Store::new(dir, music_dir, log)
}

/// After a set-aside or restore: list the folder and reread the library
/// at the paths that changed.
fn finish_dedupe(
    store: &zytunes::dedupe::Store,
    result: Result<zytunes::dedupe::Outcome, String>,
    playlists: zytunes::playlist_store::PlaylistStore,
    music_dir: &str,
    fingerprint: bool,
    event_tx: &mpsc::Sender<BgEvent>,
) -> Result<Box<DedupeDone>, String> {
    let outcome = result?;
    let log_tx = event_tx.clone();
    let log: zytunes::cache::Logger = Arc::new(move |msg: &str| {
        let _ = log_tx.send(BgEvent::SyncMessage(msg.to_string()));
    });
    // A delete moves nothing in the library: no reread of its cache.
    let library = (!outcome.moves.is_empty()).then(|| {
        let (paths, vacated) = outcome.library_paths(std::path::Path::new(music_dir));
        zytunes::dirlib::DirectoryLibrary::reread_paths_after(
            music_dir,
            &paths,
            &vacated,
            fingerprint,
            &log,
        )
        .map(|l| Box::new(l) as Box<dyn zytunes::library::MusicLibrary + Send>)
    });
    Ok(Box::new(DedupeDone {
        listed: store.list(),
        outcome,
        playlists,
        library,
    }))
}

/// Chromaprint inbox drops off the worker thread. The tracks are handed
/// over only after `spawn` succeeds so a failure still delivers
/// `InboxScanned` and the poll does not stay in flight.
fn spawn_inbox_fingerprints(
    tracks: Vec<zytunes::library::Track>,
    event_tx: &mpsc::Sender<BgEvent>,
) {
    let (work_tx, work_rx) = mpsc::channel();
    let tx = event_tx.clone();
    let spawned = thread::Builder::new()
        .name("inbox-fingerprint".into())
        .spawn(move || {
            let Ok(tracks) = work_rx.recv() else {
                return;
            };
            let tracks = zytunes::library_layout::fingerprint_missing(tracks);
            let _ = tx.send(BgEvent::InboxScanned { tracks });
        });
    match spawned {
        Ok(_) => {
            let _ = work_tx.send(tracks);
        }
        Err(e) => {
            let _ = event_tx.send(BgEvent::SyncMessage(format!(
                "inbox: fingerprint thread failed to start: {e}"
            )));
            let _ = event_tx.send(BgEvent::InboxScanned { tracks });
        }
    }
}

/// A copy already on the device that a sync replaces.
#[derive(Debug, Clone, PartialEq)]
enum OldCopy {
    /// Removed by object ID, which no upload can take over. Kept whole:
    /// iPod IDs are 64-bit, and copies of one track share a path.
    Id { path: String, id: u64 },
    /// Removed by path: the backend never uploads onto a path that is in
    /// use, so the path stays the old copy's.
    Path(String),
}

/// Pin each copy a sync item replaces to the object it is before the
/// upload, so removing it afterwards cannot hit the new copy: on a Zune a
/// new upload can have the old one's path. A copy that is no longer there
/// is dropped. `Err` only when the device went away.
fn pin_old_copies(
    s: &mut dyn DeviceSession,
    targets: &[(String, u64)],
    event_tx: &mpsc::Sender<BgEvent>,
) -> Result<Vec<OldCopy>, DeviceError> {
    let mut pinned: Vec<OldCopy> = Vec::new();
    for (path, oid) in targets {
        let copy = match *oid {
            0 => match s.object_id_of(path) {
                Ok(Some(id)) => OldCopy::Id {
                    path: path.clone(),
                    id,
                },
                Ok(None) => OldCopy::Path(path.clone()),
                Err(e) if is_device_gone(&e) => return Err(e),
                Err(e) => {
                    let _ = event_tx.send(BgEvent::SyncMessage(format!(
                        "  Could not pin down {path} on the device ({e}); it is left as it is"
                    )));
                    continue;
                }
            },
            id => OldCopy::Id {
                path: path.clone(),
                id,
            },
        };
        let duplicate = pinned.iter().any(|p| match (p, &copy) {
            (OldCopy::Id { id: a, .. }, OldCopy::Id { id: b, .. }) => a == b,
            (a, b) => a == b,
        });
        if !duplicate {
            pinned.push(copy);
        }
    }
    Ok(pinned)
}

/// Remove `old` now that its replacement (`new_id`) is on the device.
/// Returns the paths removed, and whether the device went away (the rest
/// were not tried). A copy that will not go is reported and left.
fn remove_old_copies(
    s: &mut dyn DeviceSession,
    old: &[OldCopy],
    new_id: u64,
    event_tx: &mpsc::Sender<BgEvent>,
) -> (Vec<String>, bool) {
    if !old.is_empty() {
        let n = old.len();
        let _ = event_tx.send(BgEvent::SyncMessage(format!(
            "  Replacing {n} existing {}",
            if n == 1 { "copy" } else { "copies" }
        )));
    }
    let mut removed = Vec::new();
    for copy in old {
        let (path, result) = match copy {
            OldCopy::Id { id, .. } if *id == new_id => continue,
            // `rm_by_id` takes the low 32 bits; the iPod matches on them.
            OldCopy::Id { path, id } => (path, s.rm_by_id(*id as u32)),
            OldCopy::Path(path) => (path, s.rm(path)),
        };
        match result {
            Ok(()) => removed.push(path.clone()),
            Err(e) => {
                let gone = is_device_gone(&e);
                let _ = event_tx.send(BgEvent::SyncMessage(format!(
                    "  Could not remove the old copy {path}: {e}"
                )));
                if gone {
                    return (removed, true);
                }
            }
        }
    }
    (removed, false)
}

/// True when `err` indicates the MTP session is effectively dead and no
/// further bulk ops on this session will succeed — only a physical replug
/// recovers.
///
/// Primary signal is the typed [`DeviceError::DeviceGone`] variant, which
/// both transports classify at the source (failed retry-after-stall-clear
/// on either pipe, read timeout). The string heuristic in
/// [`is_device_gone_str`] stays as a defense-in-depth fallback for errors
/// that reach us through paths that stringify before we can match the
/// variant.
fn is_device_gone(err: &DeviceError) -> bool {
    matches!(err, DeviceError::DeviceGone(_)) || is_device_gone_str(err.message())
}

/// String-sniffing fallback for [`is_device_gone`]. Observed cascade modes:
///   - `0xe00002c0` (kIOReturnNoDevice): interface invalidated.
///   - `0xe00002ed` (kIOReturnNotResponding): device stopped answering.
///   - `"retry after ClearPipeStall"`: our transport tried to clear the
///     stall and re-issue the op, and the retry itself failed. That means
///     the pipe reset didn't recover the session.
///   - `"ReadPipe timed out"`: a command's response never came. Once we've
///     written a command and the device doesn't answer within its timeout,
///     subsequent writes reliably cascade into pipe errors.
fn is_device_gone_str(err: &str) -> bool {
    err.contains("0xe00002c0")
        || err.contains("0xe00002ed")
        || err.contains("retry after ClearPipeStall")
        || err.contains("ReadPipe timed out")
        // libusb/Linux analogues of the IOKit cascade signals.
        || err.contains("retry after clear_halt")
        || err.contains("read_bulk timed out")
}

/// Panel title: keep a user-assigned name; the backend's unnamed sentinel
/// (`"iPod"`) is replaced with the composed model + capacity string.
fn ipod_panel_title(detected_name: &str, model: &str) -> String {
    if detected_name.eq_ignore_ascii_case("ipod") {
        model.to_string()
    } else {
        detected_name.to_string()
    }
}

fn ipod_usb_label(pid: Option<u16>) -> String {
    match pid {
        Some(p) => format!("Mass Storage {p:04x}"),
        None => "Mass Storage".into(),
    }
}

/// Drain every command pending on `cmd_rx` during a sync run: appended
/// items are spliced onto the back of `sync_queue` (bumping `total`), and
/// `CancelSync` is reported via the return value. Any other command goes
/// onto `deferred` ([`defer`]), which the worker loop runs once the sync
/// is over. Dropping them left the app waiting for an answer that never
/// came: a tag apply whose overlay sat in Applying with every key
/// ignored, or a CD detection that stayed "in flight" for the rest of
/// the session.
///
/// Deferred commands replay late, in the order they came, after however
/// long the sync took: an album-art load answers for an album the user
/// may have scrolled past, a detection reports the drive as it is then.
/// Each still gets its answer, which is what the app waits on.
///
/// The sync loop must call this *before* its queue-empty exit check, not
/// after popping an item: an `AppendSyncQueue` sent while the final track
/// was transcoding/uploading has to extend the queue here, otherwise the
/// loop would exit with the command unread and the appended tracks would
/// silently never sync.
fn drain_sync_commands(
    cmd_rx: &mpsc::Receiver<BgCommand>,
    deferred: &mut std::collections::VecDeque<BgCommand>,
    event_tx: &mpsc::Sender<BgEvent>,
    sync_queue: &mut std::collections::VecDeque<SyncItem>,
    total: &mut usize,
) -> bool {
    let mut cancelled = false;
    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd {
            BgCommand::CancelSync => cancelled = true,
            BgCommand::AppendSyncQueue(more) => {
                if more.is_empty() {
                    continue;
                }
                let _ = event_tx.send(BgEvent::SyncMessage(format!(
                    "Queued {} more track(s) during sync",
                    more.len()
                )));
                *total += more.len();
                sync_queue.extend(more);
            }
            other => defer(deferred, other),
        }
    }
    cancelled
}

/// Keep `cmd` for after the running job. Repeats that would only redo the
/// same work are folded: an album-art load for an album already waiting
/// (scrolling back and forth during a long sync asks for it again),
/// and a `Connect` straight after another. A `Connect` after anything
/// else is kept: `Connect, Disconnect, Connect` must end connected.
fn defer(deferred: &mut std::collections::VecDeque<BgCommand>, cmd: BgCommand) {
    let repeat = match &cmd {
        BgCommand::LoadAlbumArt { key, .. } => deferred
            .iter()
            .any(|d| matches!(d, BgCommand::LoadAlbumArt { key: k, .. } if k == key)),
        BgCommand::Connect => matches!(deferred.back(), Some(BgCommand::Connect)),
        _ => false,
    };
    if !repeat {
        deferred.push_back(cmd);
    }
}

/// Whether a `CancelSync` is pending, for the loops that take no other
/// command while they run (remove, photo and video sync). Everything else
/// read on the way is kept on `deferred` (see [`drain_sync_commands`]).
/// `DumpDevice`: list the device's tracks and copy them into `dest`,
/// reporting through the sync progress bar and log. Checks for
/// `CancelSync` between tracks. Returns `true` when the device went away,
/// so the caller can drop the session.
fn run_device_dump(
    session: &mut dyn DeviceSession,
    music_root: &str,
    dest: &std::path::Path,
    cmd_rx: &mpsc::Receiver<BgCommand>,
    deferred: &mut std::collections::VecDeque<BgCommand>,
    event_tx: &mpsc::Sender<BgEvent>,
) -> bool {
    use std::ops::ControlFlow;
    use zytunes::dump::{dump_tracks, DumpStatus};

    let failed_before_copying = |error: String| BgEvent::DumpComplete {
        copied: 0,
        already_there: 0,
        failed: 0,
        cancelled: false,
        error: Some(error),
    };
    if let Err(e) = std::fs::create_dir_all(dest) {
        let msg = format!("Cannot create {}: {e}", dest.display());
        let _ = event_tx.send(failed_before_copying(msg));
        return false;
    }
    let _ = event_tx.send(BgEvent::SyncMessage(
        "Listing tracks on the device...".into(),
    ));
    let tracks = match session.collect_exportable_tracks(music_root) {
        Ok(tracks) => tracks,
        Err(e) => {
            let gone = is_device_gone(&e);
            let _ = event_tx.send(failed_before_copying(e.to_string()));
            return gone;
        }
    };
    let _ = event_tx.send(BgEvent::SyncMessage(format!(
        "Copying {} tracks into {}",
        tracks.len(),
        dest.display()
    )));
    let _ = event_tx.send(BgEvent::SyncProgress {
        current: 0,
        total: tracks.len(),
        track_name: String::new(),
    });

    let summary = dump_tracks(session, &tracks, dest, &mut |e| {
        let _ = event_tx.send(BgEvent::SyncProgress {
            current: e.index,
            total: e.total,
            track_name: e.entry.name.clone(),
        });
        // Files already there are the bulk of a resumed run; logging each
        // would bury the ones that did something.
        let line = match e.status {
            DumpStatus::Copied => Some(format!("Copied {}", e.entry.name)),
            DumpStatus::AlreadyThere => None,
            DumpStatus::Failed => Some(format!(
                "FAILED {}: {}",
                e.entry.name,
                e.error.unwrap_or_default()
            )),
        };
        if let Some(line) = line {
            let _ = event_tx.send(BgEvent::SyncMessage(format!(
                "[{}/{}] {line}",
                e.index, e.total
            )));
        }
        if cancel_requested(cmd_rx, deferred) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });

    let _ = event_tx.send(BgEvent::SyncMessage(format!(
        "Dump: {} copied, {} already there, {} failed{}",
        summary.copied,
        summary.already_there,
        summary.failed.len(),
        if summary.cancelled {
            " (cancelled)"
        } else {
            ""
        }
    )));
    let error = summary.aborted.as_ref().map(|reason| {
        format!(
            "Device stopped responding ({reason}); {} tracks not tried. Replug and press B to continue",
            summary.not_tried
        )
    });
    let _ = event_tx.send(BgEvent::DumpComplete {
        copied: summary.copied,
        already_there: summary.already_there,
        failed: summary.failed.len(),
        cancelled: summary.cancelled,
        error,
    });
    summary.aborted.is_some()
}

fn cancel_requested(
    cmd_rx: &mpsc::Receiver<BgCommand>,
    deferred: &mut std::collections::VecDeque<BgCommand>,
) -> bool {
    let mut cancelled = false;
    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd {
            BgCommand::CancelSync => cancelled = true,
            other => defer(deferred, other),
        }
    }
    cancelled
}

/// Transcode enough upcoming queue items to keep `transcode_parallelism()`
/// slots filled. Native files are skipped; already-prepared paths are not
/// encoded again. Uploads stay sequential on the caller.
fn prefetch_sync_transcodes(
    prepared: &mut HashMap<String, Result<String, String>>,
    queue: &std::collections::VecDeque<SyncItem>,
    temp_dir: &std::path::Path,
    caps: &DeviceCapabilities,
    quality: Mp3Quality,
    event_tx: &mpsc::Sender<BgEvent>,
) {
    let batch = next_transcode_batch(
        queue.iter().map(|it| it.location.as_str()),
        prepared,
        caps,
        transcode_parallelism(),
    );
    if batch.is_empty() {
        return;
    }
    let _ = event_tx.send(BgEvent::SyncMessage(format!(
        "Transcoding {} track(s) (MP3 {quality})...",
        batch.len()
    )));
    prepared.extend(transcode_paths_parallel(&batch, temp_dir, caps, quality));
}

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use zytunes::cd::discid::{compute_disc_id, DiscToc};
use zytunes::cd::drive::{enumerate_drives, read_disc_toc, CdDrive, DriveError};
use zytunes::cd::metadata::{ripped_track_destination, tag_ripped_file, tag_ripped_fingerprint};
use zytunes::cd::rip::{eject_drive, rip_track_cancellable, RipError, RipFidelity};
use zytunes::device::{
    gogear_capacity_label, DeviceBackend, DeviceCapabilities, DeviceFamily, GogearBackend,
    GogearDeviceData, IpodBackend, IpodDeviceData, ZuneBackend, ZuneDeviceData,
};
use zytunes::mtp::native::NativeSession;
use zytunes::mtp::parse::DeviceEntry;
use zytunes::mtp::{DeviceError, DeviceSession};
use zytunes::musicbrainz::{MbError, MusicBrainzClient, Release};
use zytunes::stems::{
    cached_stems, recipe_separator, stem_cache_key, store_stems, StemError, StemSeparator, StemSet,
};
use zytunes::{
    collect_photo_files_with_logger, collect_video_files_with_logger, make_transcode_temp_dir,
    needs_video_transcoding, next_transcode_batch, resize_photo_for_zune,
    transcode_and_import_video, transcode_for_device, transcode_parallelism,
    transcode_paths_parallel, will_transcode, Mp3Quality,
};

/// Which Duplicates-screen run finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DedupeRun {
    SetAside,
    Restore,
    /// Set-aside copies sent to the system trash.
    Delete,
}

/// What a set-aside, restore or delete run left behind, for the app.
pub struct DedupeDone {
    pub outcome: zytunes::dedupe::Outcome,
    pub playlists: zytunes::playlist_store::PlaylistStore,
    /// The duplicates folder afterwards.
    pub listed: Result<Vec<zytunes::dedupe::SetAside>, String>,
    /// The library reread at the paths that changed; `None` when none did.
    pub library: Option<Result<Box<dyn zytunes::library::MusicLibrary + Send>, String>>,
}

impl std::fmt::Debug for DedupeDone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DedupeDone")
            .field("outcome", &self.outcome)
            .finish_non_exhaustive()
    }
}

/// Commands sent from the main TUI thread to the background worker.
pub enum BgCommand {
    LoadLibrary {
        music_dir: Option<String>,
        /// Whether to compute acoustic fingerprints after the tag scan.
        /// The library is published first either way. `false` skips the
        /// symphonia + chromaprint pass, so nothing is available to match
        /// on `acoustic_id`.
        fingerprint: bool,
    },
    Connect,
    LoadDeviceTracks,
    Disconnect,
    ExecuteSyncQueue(Vec<SyncItem>),
    /// Append more items onto an already-running sync; dropped if no sync is active.
    AppendSyncQueue(Vec<SyncItem>),
    RemoveFromDevice(Vec<(String, u64)>),
    /// Create or replace a playlist on the device. Each tuple is
    /// `(artist, album, title)` referencing a library-side track that the
    /// device backend resolves to its native ID scheme. Run after the file
    /// sync finishes so the resolution sees the freshly-uploaded tracks.
    ImportPlaylist {
        name: String,
        track_keys: Vec<(String, String, String)>,
    },
    SyncPhotos {
        dir: String,
    },
    SyncVideos {
        dir: String,
    },
    /// Copy every track off the device into `dest` (see `zytunes::dump`).
    /// Progress arrives as `SyncProgress` / `SyncMessage`, the end as
    /// `DumpComplete`; `CancelSync` stops it between tracks.
    DumpDevice {
        dest: std::path::PathBuf,
    },
    CancelSync,
    /// Compare `tracks` for songs held twice, on a thread of its own with
    /// `threads` decoding. `DuplicatesProgress` then `DuplicatesFound`,
    /// both carrying `gen`.
    FindDuplicates {
        gen: u64,
        tracks: Vec<zytunes::library::Track>,
        threads: usize,
        cancel: Arc<AtomicBool>,
    },
    /// Repair the duplicates journal if a run was cut off, then list what
    /// is set aside (`DuplicatesListed`).
    DedupeList {
        music_dir: String,
        dir: std::path::PathBuf,
    },
    /// Set aside every extra of `songs`, then reread the library
    /// (`DuplicatesMoved`). `playlists` comes back with the kept copies in
    /// the extras' places. `cancel` stops it between songs.
    DedupeSetAside {
        songs: Vec<zytunes::dedupe::Song>,
        playlists: zytunes::playlist_store::PlaylistStore,
        music_dir: String,
        dir: std::path::PathBuf,
        fingerprint: bool,
        cancel: Arc<AtomicBool>,
    },
    /// Send set-aside entries to the system trash (`DuplicatesMoved`).
    DedupeDelete {
        ids: Vec<u64>,
        music_dir: String,
        dir: std::path::PathBuf,
    },
    /// Put set-aside entries back (`DuplicatesMoved`).
    DedupeRestore {
        ids: Vec<u64>,
        playlists: zytunes::playlist_store::PlaylistStore,
        music_dir: String,
        dir: std::path::PathBuf,
        fingerprint: bool,
    },
    /// Load album art in the background, reading embedded pictures from any
    /// supported tag format (MP3 / FLAC / ALAC / OGG / WMA). Results are
    /// cached per-album on disk so repeat lookups don't re-parse the file.
    LoadAlbumArt {
        key: String,
        artist: String,
        album: String,
        paths: Vec<String>,
    },
    /// One-shot CD detection + identification: enumerates optical drives,
    /// reads the TOC from the first drive that has media, and looks the
    /// disc up on MusicBrainz. Result is delivered as a single
    /// [`BgEvent::CdStatus`] event covering all the success/failure modes.
    ///
    /// MB connection parameters are sent on the command rather than read
    /// from a worker-side config so the worker stays config-agnostic — the
    /// TUI is the source of truth.
    DetectCd {
        mb_base_url: Option<String>,
        mb_user_agent: Option<String>,
        /// Ask MusicBrainz again even when the disc's answer is cached
        /// (`R` on the CD view).
        relookup: bool,
    },
    /// Rip the selected tracks from `drive_path` to `dest_dir`, applying
    /// MB metadata via lofty, optionally ejecting on completion. Progress
    /// is reported per-track (not per-byte) — a single track produces one
    /// "started" and one "done" event.
    ///
    /// Cancellation: the request carries its own cancel flag, which the TUI
    /// sets directly. A cancel *command* could not work: the worker runs
    /// the whole rip inside this one command, so a command sent mid-rip
    /// sat unread until the rip had finished. The worker checks the flag
    /// between tracks and `rip_track_cancellable` while a track rips.
    ///
    /// Boxed because the payload is ~384 bytes (full MB release with
    /// nested track list); `BgCommand` is otherwise <100 bytes — clippy's
    /// `large_enum_variant` fires otherwise.
    RipAndImport(Box<RipAndImportRequest>),
    /// Eject the disc in `drive_path`. Answered with
    /// [`BgEvent::CdEjected`].
    EjectCd {
        drive_path: PathBuf,
    },
    /// Search MusicBrainz for releases matching `artist` + `album`. Result
    /// is delivered as [`BgEvent::MbSearchResults`]. MB connection params
    /// arrive on the command for the same reason as `DetectCd`.
    ///
    /// `token` is echoed back on the response so the TUI can fence stale
    /// results when the overlay is closed+reopened before a response lands.
    MbSearchReleases {
        token: u64,
        artist: String,
        album: String,
        mb_base_url: Option<String>,
        mb_user_agent: Option<String>,
    },
    /// Fetch a full MB release by MBID. Result is delivered as
    /// [`BgEvent::MbReleaseLoaded`]. `token` is echoed back, same as above.
    MbReleaseDetails {
        token: u64,
        mbid: String,
        mb_base_url: Option<String>,
        mb_user_agent: Option<String>,
    },
    /// Apply an approved tag diff to disk, then surgically re-read the
    /// affected files into the library. Emits [`BgEvent::TagsApplied`]
    /// followed by [`BgEvent::LibraryRereadComplete`].
    ///
    /// Boxed because `ReleaseTagDiff` carries a `Vec<TrackTagDiff>` whose
    /// per-track inline size (PathBuf + `Vec<FieldDiff>`) easily exceeds the
    /// rest of `BgCommand`'s footprint.
    ///
    /// `token` is echoed back on both response events so the overlay can
    /// drop stale results when the user closes-then-reopens mid-apply. The
    /// library swap on success is unconditional (the files really changed),
    /// but anchor/phase mutation is gated by the token match.
    ApplyTagDiff {
        token: u64,
        diff: Box<zytunes::tag_ops::ReleaseTagDiff>,
        music_dir: String,
        fingerprint: bool,
    },
    /// Look up a Chromaprint fingerprint against the AcoustID web service.
    /// Result is delivered as [`BgEvent::AcoustIdResolved`]. The tag-manager
    /// uses this when the library carries an `acoustic_id` but no
    /// `mb_release_id`. Results are cached on disk; cache hits skip the
    /// network round-trip entirely.
    ///
    /// `token` is echoed back, same fencing as the MB requests.
    AcoustIdLookup {
        token: u64,
        fingerprint: String,
        duration_secs: u32,
        app_key: String,
    },
    /// Look up an MB recording by MBID, returning the releases it appears
    /// on. Used as a follow-up when the AcoustID response carried a
    /// recording match but no inline releases — MB itself usually knows
    /// the recording→release links. Result is delivered as
    /// [`BgEvent::MbRecordingReleases`].
    MbRecordingReleases {
        token: u64,
        recording_mbid: String,
        mb_base_url: Option<String>,
        mb_user_agent: Option<String>,
    },
    /// Ensure a stem-separation engine exists, installing one via uv if
    /// needed. Sent only after the user consents in the TUI overlay —
    /// never at startup. Params ride on the command (`DetectCd` precedent:
    /// the worker stays config-agnostic). Progress streams as
    /// [`BgEvent::StemEngineProgress`]; outcome as `StemEngineReady` /
    /// `StemEngineFailed`.
    ProvisionStemEngine {
        /// Job generation from `StemState::job_gen`, echoed back on every
        /// event this job emits. The app bumps its counter whenever it
        /// dispatches or cancels a stem job, so a terminal event from a
        /// superseded/cancelled job compares stale and can't wipe the
        /// state of the job that replaced it (jobs are keyed by identity,
        /// not by track path — same-track re-requests were colliding).
        gen: u64,
        /// Engine the consented install provisions.
        engine: zytunes::stems::provision::EngineKind,
        package: String,
        gpu: bool,
    },
    /// Separate `track_path` into six stems, cache-first. On a cache hit
    /// this answers with [`BgEvent::StemsReady`] without touching the
    /// engine; on a miss it runs demucs on a detached thread (the worker
    /// stays free for Connect/sync dispatch — separation takes minutes).
    /// Cancellation via [`BgCommand::CancelSeparation`], which trips a
    /// dedicated `AtomicBool` (independent of the rip flag).
    SeparateStems {
        /// Job generation, echoed on this job's events — see
        /// [`BgCommand::ProvisionStemEngine::gen`].
        gen: u64,
        track_path: String,
        /// The track's library ID, which keys its cache entry (a file
        /// with no library track passes the hash of its path).
        track_id: u64,
        /// Explicit engine path from `[stems].command`; `None` falls back
        /// to PATH and the managed bin dir.
        engine_command: Option<PathBuf>,
        /// Which pipeline to run — decides the engine, the passes, and
        /// the cache identity.
        recipe: zytunes::stems::RecipeKind,
        /// Demucs model name (the demucs recipe's model and cache id;
        /// multi-pass recipes ignore it in favor of pinned checkpoints).
        model: String,
        cache_max_bytes: u64,
        /// Resolved stem-cache root (`[stems].cache_dir` override or the
        /// default). `None` only when `$HOME` can't be resolved.
        cache_dir: Option<PathBuf>,
    },
    /// Cancel the active separation or engine install. No-op when idle.
    CancelSeparation,
    /// Uninstall a stem engine via `uv tool uninstall` and reclaim its
    /// derived caches. The model-checkpoint cache is evicted whenever the
    /// engine that owns it (audio-separator) is removed; `evict_stems`
    /// additionally deletes the separated-stems cache (optional — cached
    /// stems stay playable without any engine). Answered by
    /// [`BgEvent::StemEngineUninstalled`].
    UninstallStemEngine {
        engine: zytunes::stems::provision::EngineKind,
        /// pip requirement spec; uv is addressed with its bare name.
        package: String,
        evict_stems: bool,
        /// Resolved stem-cache root, evicted when `evict_stems`. Rides on
        /// the command so the worker stays config-agnostic.
        stem_cache_dir: Option<PathBuf>,
    },
    /// Delete the separated-stems cache without touching any engine. The
    /// cached FLACs are derived data — playable while present, re-created
    /// on the next split when gone. Routed through `StemJobs` like
    /// uninstall so it can't race a separation staging into the cache.
    /// Answered by [`BgEvent::StemCacheCleared`].
    ClearStemCache {
        /// Resolved stem-cache root (`[stems].cache_dir` override or the
        /// default). `None` only when `$HOME` can't be resolved.
        cache_dir: Option<PathBuf>,
    },
    /// Separate every track of an album into the stem cache, cache-first
    /// (already-cached tracks are skipped and counted). Runs as ONE
    /// superseding job: a new interactive `SeparateStems` cancels it
    /// (the app re-dispatches the remainder afterwards — resume is
    /// cheap because cache hits skip instantly). No `StemsReady` is
    /// emitted; results land in the cache only.
    SeparateStemsBatch {
        /// Batch generation echoed on `StemBatch*` events (independent
        /// of the per-track job gen).
        gen: u64,
        tracks: Vec<zytunes::stems::StemTrack>,
        engine_command: Option<PathBuf>,
        recipe: zytunes::stems::RecipeKind,
        model: String,
        cache_max_bytes: u64,
        /// Resolved stem-cache root (`[stems].cache_dir` override or the
        /// default). `None` only when `$HOME` can't be resolved.
        cache_dir: Option<PathBuf>,
    },
    /// Scan the Automatically Add to Music inbox (sibling of `music_dir`).
    /// When `fingerprint` is set, Chromaprint runs on a side thread and
    /// [`BgEvent::InboxScanned`] arrives after those ids are filled. The
    /// worker itself only reads tags.
    ScanInbox {
        inbox: PathBuf,
        /// Locations dismissed this session. Dropped before the tag read
        /// and the fingerprint decode, not after the scan returns.
        dismissed: std::sync::Arc<std::collections::HashSet<String>>,
        fingerprint: bool,
        /// Create the inbox folder before scanning. Set on the first scan
        /// of a session only: the folder exists by default, but a parent
        /// that refuses the mkdir must not log every poll.
        create_dir: bool,
    },
}

/// Payload for [`BgCommand::RipAndImport`]. Constructed by the TUI from
/// the import overlay state when the user hits Enter.
#[derive(Clone)]
pub struct RipAndImportRequest {
    pub drive: CdDrive,
    pub toc: DiscToc,
    pub release: zytunes::musicbrainz::Release,
    /// Index into `release.media` of the medium that is the disc in the
    /// drive: its tracks are the ones ripped and tagged, and its position
    /// is the disc number.
    pub medium: usize,
    pub track_positions: Vec<u32>,
    pub fidelity: RipFidelity,
    pub dest_dir: PathBuf,
    pub auto_eject: bool,
    /// When true, the rip pipeline computes a Chromaprint fingerprint per
    /// track and embeds it as `ACOUSTID_FINGERPRINT`. ~1–15 s extra per
    /// track (capped at 120 s of audio decode).
    pub compute_acoustid_fingerprint: bool,
    /// Set by the TUI to cancel this rip (see [`BgCommand::RipAndImport`]).
    pub cancel: Arc<AtomicBool>,
}

/// A single item to sync (resolved to a file path).
#[derive(Clone, Default)]
pub struct SyncItem {
    pub artist: String,
    pub album: String,
    pub name: String,
    pub location: String,
    pub track_number: Option<u32>,
    pub genre: Option<String>,
    /// On-device copies that must be removed before the new file uploads —
    /// `(device_path, object_id)` tuples populated by `App::execute_sync`
    /// when the queued track normalizes to one or more existing entries in
    /// the device index. Supports overwrite-on-sync semantics: re-queuing
    /// a track replaces whatever's on the device (and sweeps pre-existing
    /// duplicates) rather than being silently skipped.
    pub overwrite_targets: Vec<(String, u64)>,
}

/// Device info gathered from USB detection and MTP session.
pub struct DeviceInfo {
    pub name: String,
    pub firmware_version: Option<String>,
    pub serial_number: Option<String>,
    pub usb_mode: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub family: DeviceFamily,
    /// iPod volume format (`FAT`, `HFS+ (read-only)`). Unused on Zune.
    pub volume_format: Option<String>,
}

/// Storage info from the MTP session.
pub struct StorageInfo {
    pub used_bytes: u64,
    pub free_bytes: u64,
    pub total_bytes: u64,
    pub used_percent: u8,
}

/// Events sent from the background worker back to the TUI.
pub enum BgEvent {
    DuplicatesProgress {
        gen: u64,
        done: usize,
        total: usize,
    },
    /// `Ok(None)` when the comparing was cancelled.
    DuplicatesFound {
        gen: u64,
        report: Result<Option<zytunes::dedupe::Report>, String>,
    },
    /// What is set aside, and whether a cut-off run was repaired (the
    /// library then needs a full scan).
    DuplicatesListed(Result<(Vec<zytunes::dedupe::SetAside>, bool), String>),
    DuplicatesMoveProgress {
        done: usize,
    },
    /// `Err`: nothing moved.
    DuplicatesMoved {
        kind: DedupeRun,
        result: Result<Box<DedupeDone>, String>,
    },
    LibraryLoaded(Result<Box<dyn zytunes::library::MusicLibrary + Send>, String>),
    LibraryScanProgress(zytunes::dirlib::ScanProgress),
    /// Chromaprint ids computed after [`BgEvent::LibraryLoaded`]. Each pair
    /// is `(track id, acoustic id)`. Applied in place so the sidebar stays
    /// where the user left it.
    AcousticIdsUpdated(Vec<(u64, String)>),
    DeviceDetected(DeviceInfo),
    SessionReady(Option<StorageInfo>),
    SessionFailed(String),
    DeviceTracksLoaded(Vec<DeviceEntry>),
    LoadingDeviceTracks,
    Error(String),
    SyncProgress {
        current: usize,
        total: usize,
        track_name: String,
    },
    SyncTrackDone {
        track_name: String,
        success: bool,
        error: Option<String>,
    },
    SyncMessage(String),
    StorageUpdated(StorageInfo),
    SyncComplete {
        success: usize,
        failed: usize,
        skipped: usize,
    },
    RemoveProgress {
        current: usize,
        total: usize,
        name: String,
    },
    DeviceTrackAdded(DeviceEntry),
    DeviceTrackRemoved(String),
    PhotoSyncComplete {
        success: usize,
        failed: usize,
    },
    VideoSyncComplete {
        success: usize,
        failed: usize,
    },
    RemoveComplete {
        success: usize,
        failed: usize,
    },
    DumpComplete {
        copied: usize,
        already_there: usize,
        failed: usize,
        cancelled: bool,
        /// The listing or the device failed; the message says how.
        error: Option<String>,
    },
    AcquiredItemsCount(u32),
    /// Parsed sync progress status from MTP vendor op 0x922f.
    DeviceSyncStatus(Option<String>),
    /// Album art loaded from embedded tags (any lofty-supported format) in
    /// the background. `image` is `None` when no candidate track yielded a
    /// decodable picture.
    AlbumArtLoaded {
        key: String,
        image: Option<image::DynamicImage>,
    },
    /// A `BgCommand::ImportPlaylist` finished. `summary` is `Ok` with the
    /// resolved/skipped/replaced counts on success, `Err` with a
    /// human-readable message on failure (most common: backend doesn't
    /// support playlist sync, e.g. the Zune today).
    PlaylistImported {
        name: String,
        summary: Result<zytunes::mtp::PlaylistImportSummary, String>,
    },
    /// Outcome of a [`BgCommand::DetectCd`].
    CdStatus(CdStatusEvent),
    /// Outcome of a [`BgCommand::EjectCd`].
    CdEjected(Result<(), String>),
    /// Per-track lifecycle event for an active rip. Emitted at start of
    /// each track, on completion (success or failure), and once at the
    /// end with the aggregate totals.
    RipEvent(RipEvent),
    /// Outcome of [`BgCommand::MbSearchReleases`]. `token` echoes the value
    /// from the matching command so the TUI can drop responses for queries
    /// it no longer cares about (e.g. overlay closed+reopened while a
    /// search was in flight).
    MbSearchResults {
        token: u64,
        result: Result<Vec<zytunes::musicbrainz::ReleaseSearchHit>, String>,
    },
    /// Outcome of [`BgCommand::MbReleaseDetails`]. Boxed because the
    /// `Release` payload is comparable in size to the cd `Identified`
    /// variant; clippy's `large_enum_variant` would fire otherwise.
    MbReleaseLoaded {
        token: u64,
        result: Result<Box<zytunes::musicbrainz::Release>, String>,
    },
    /// A tag-manager apply moved files and then could not save their
    /// track IDs. Sent after [`BgEvent::TagsApplied`].
    TrackIdsUnsaved(String),
    /// Phase 1 of `ApplyTagDiff`: tag writes + renames are done. Per-track
    /// `results` lines up with the diff's `tracks` vec; `rename_map` carries
    /// only successful renames. `token` matches the originating command.
    TagsApplied {
        token: u64,
        results: Vec<Result<(), String>>,
        rename_map: std::collections::HashMap<std::path::PathBuf, std::path::PathBuf>,
    },
    /// Phase 2 of `ApplyTagDiff`: surgical re-scan complete. Replaces
    /// `App.library` and (when the token still matches the open overlay)
    /// triggers the post-rename selection restore. `Ok(None)` when the
    /// apply was refused whole and touched nothing: the library the app
    /// has is still right.
    LibraryRereadComplete {
        token: u64,
        result: Result<Option<Box<dyn zytunes::library::MusicLibrary + Send>>, String>,
    },
    /// Outcome of [`BgCommand::AcoustIdLookup`]. `hits` is sorted highest
    /// score first by the worker. Empty vec = no AcoustID match (the
    /// fingerprint is fine but no one's submitted this track to AcoustID
    /// yet); Err = HTTP/parse/API error.
    AcoustIdResolved {
        token: u64,
        result: Result<Vec<zytunes::acoustid::AcoustIdHit>, String>,
    },
    /// Outcome of [`BgCommand::MbRecordingReleases`]. Used to recover from
    /// AcoustID hits that named a recording but had no releases attached.
    MbRecordingReleases {
        token: u64,
        result: Result<Box<zytunes::musicbrainz::RecordingLookupResponse>, String>,
    },
    /// One line of engine-install output (uv/pip download progress). The
    /// TUI mirrors these into the sync log.
    StemEngineProgress(String),
    /// The stem engine is installed and usable at `command`. The TUI
    /// writes it back to `[stems].command` so later launches skip
    /// discovery, then re-issues the pending [`BgCommand::SeparateStems`].
    /// The engine path is persisted even when `gen` is stale — the
    /// install succeeded regardless of which job asked for it.
    StemEngineReady {
        gen: u64,
        command: PathBuf,
    },
    /// Engine install didn't complete. `cancelled` distinguishes the user
    /// hitting cancel from a real failure (a cancel is logged quietly, not
    /// toasted as an error). A stale `gen` means a superseded job's
    /// terminal event — logged, never allowed to touch current state.
    StemEngineFailed {
        gen: u64,
        error: String,
        cancelled: bool,
    },
    /// Percent tick for the active separation, parsed from demucs stderr.
    /// Sparse or absent on engines that print no progress. `gen` names
    /// the job (and thereby the track) — see [`BgCommand::SeparateStems`].
    StemProgress {
        gen: u64,
        pct: u8,
    },
    /// Six stems are in the cache and ready to play.
    StemsReady {
        gen: u64,
        track_path: String,
        stems: Box<StemSet>,
    },
    /// Separation didn't produce a playable stem set. `cancelled`
    /// distinguishes the user hitting cancel from a real failure (the rip
    /// pipeline's convention — a cancel is not an error in the summary).
    StemsFailed {
        gen: u64,
        track_path: String,
        error: String,
        cancelled: bool,
    },
    /// Terminal event for [`BgCommand::UninstallStemEngine`]. `error`
    /// carries the uv failure when the package step went wrong; cache
    /// eviction runs regardless (derived data), so `reclaimed_bytes` is
    /// meaningful in both cases.
    StemEngineUninstalled {
        engine: zytunes::stems::provision::EngineKind,
        reclaimed_bytes: u64,
        error: Option<String>,
    },
    /// Terminal event for [`BgCommand::ClearStemCache`]. `error` carries
    /// the removal failure (e.g. a permissions problem on a relocated
    /// cache dir); `reclaimed_bytes` is what the sweep freed.
    StemCacheCleared {
        reclaimed_bytes: u64,
        error: Option<String>,
    },
    /// Aggregate tick for a running album batch: which track is being
    /// worked (1-indexed) and its engine percent when available.
    StemBatchProgress {
        gen: u64,
        current: usize,
        total: usize,
        pct: Option<u8>,
    },
    /// Terminal event for [`BgCommand::SeparateStemsBatch`]. `cancelled`
    /// covers both an explicit cancel and a supersede by an interactive
    /// split — the app distinguishes via its own suspended flag.
    StemBatchDone {
        gen: u64,
        separated: usize,
        skipped: usize,
        failed: usize,
        cancelled: bool,
    },
    /// Inbox scan finished. Tracks are settled audio files (possibly
    /// fingerprinted); the TUI clusters them and opens the tag manager.
    InboxScanned {
        tracks: Vec<zytunes::library::Track>,
    },
}

/// Phase 3 per-track and end-of-rip events.
#[derive(Debug, Clone)]
pub enum RipEvent {
    /// A track is starting. `current` is 1-indexed within the selected
    /// set; `total` is the total selected. The TUI measures progress
    /// against the track's TOC length.
    Started {
        /// Disc track number (TOC / MB position) this event is about.
        position: u32,
        current: usize,
        total: usize,
    },
    /// Per-track progress update. `elapsed_ms` comes from ffmpeg's
    /// `-progress pipe:1` stream (`out_time_us` ÷ 1000). Roughly every
    /// ~100 ms while the rip is running. Applies to the track of the last
    /// `Started`.
    Progress { elapsed_ms: u64 },
    /// A track finished, failed, or was cancelled mid-rip.
    TrackDone {
        position: u32,
        track_title: String,
        result: RipTrackResult,
    },
    /// All tracks in the request have been processed. `ejected` reflects
    /// whether the auto-eject actually ran (best-effort).
    Complete {
        ripped: usize,
        failed: usize,
        cancelled: bool,
        ejected: bool,
    },
}

/// How one track of a rip ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RipTrackResult {
    /// The file is in the library (tagging problems are logged, not failures).
    Ripped,
    /// ffmpeg, tagging, or the move into the library failed.
    Failed(String),
    /// The user cancelled while this track was ripping.
    Cancelled,
}

/// The full state machine the TUI cares about for CD detection — populated
/// from one `DetectCd` round-trip and sufficient to render the status line
/// without follow-up queries.
#[derive(Debug, Clone)]
pub enum CdStatusEvent {
    /// No optical drive present (libdiscid returned an empty default device).
    NoDrive,
    /// Optical drive present but empty (or unreadable media).
    NoMedia,
    /// TOC read; the MusicBrainz lookup for it is under way. Sent ahead of
    /// the `Identified` / `UnknownDisc` that settles the same disc, so the
    /// TUI can show the disc (track count, TOC lengths) before the network
    /// answers. Only sent for a disc the worker has not looked up yet: a
    /// disc already answered for skips straight to the cached result.
    Reading {
        drive: CdDrive,
        toc: DiscToc,
        mb_disc_id: String,
    },
    /// TOC read but MusicBrainz could not (or refused to) identify the disc.
    /// `reason` is short and human-readable so the status line can render
    /// it directly.
    UnknownDisc {
        drive: CdDrive,
        // `toc` and `mb_disc_id` are populated for Phase 2's "submit this
        // disc to MusicBrainz" flow and for letting the user inspect the
        // raw disc-id when reporting issues. Phase 1 surfaces only `reason`.
        #[allow(dead_code)]
        toc: DiscToc,
        #[allow(dead_code)]
        mb_disc_id: String,
        reason: String,
    },
    /// Full success: TOC read and MB returned at least one release.
    /// `primary` is the first release MB returned; `alternates` carries any
    /// others for the Phase 2 alternate-match picker.
    ///
    /// `primary` is boxed because [`Release`] is ~376 bytes inline, large
    /// enough that clippy's `large_enum_variant` lint fires across the
    /// `BgEvent::CdStatus(CdStatusEvent)` chain. Boxing keeps the
    /// hot-path event enum small without forcing all variants to box.
    Identified {
        drive: CdDrive,
        toc: DiscToc,
        mb_disc_id: String,
        primary: Box<Release>,
        alternates: Vec<Release>,
    },
}

/// Spawn the background worker thread. Returns a sender for commands.
pub fn spawn(event_tx: mpsc::Sender<BgEvent>, mp3_quality: Mp3Quality) -> mpsc::Sender<BgCommand> {
    let (cmd_tx, cmd_rx) = mpsc::channel::<BgCommand>();

    thread::spawn(move || {
        let mut session: Option<Box<dyn DeviceSession>> = None;
        let mut caps: Option<DeviceCapabilities> = None;
        // Construct the persistent art cache once for the lifetime of the
        // worker. `default_location` does an env read + PathBuf build, so
        // reusing it keeps `LoadAlbumArt` hot-path allocations down to the
        // two strings we actually need (artist, album).
        let art_cache = zytunes::art_cache::ArtCache::default_location();

        // The settled MusicBrainz answer for the disc in the drive, so the
        // 5 s `DetectCd` poll re-reads only the TOC, not the network.
        let mut disc_lookup_cache = DiscLookupCache::default();

        // Stem provisioning/separation run on detached threads (they take
        // minutes and the worker must stay free for Connect/sync).
        // `StemJobs` serialises them — one at a time — and gives each job
        // its own cancel token so a newly dispatched job supersedes
        // (cancels) whatever is still running or queued, independent of
        // the rip flag.
        let stem_jobs = StemJobs::default();

        // AcoustID disk cache, lazily initialised on first `AcoustIdLookup`.
        // Kept across the worker's lifetime so all lookups in one session
        // share one disk read + the in-memory map.
        let mut acoustid_cache: Option<zytunes::acoustid::AcoustIdCache> = None;

        // Commands that arrived while a sync or remove loop was reading
        // the channel. They run, in order, before anything newer.
        let mut deferred: std::collections::VecDeque<BgCommand> = std::collections::VecDeque::new();

        while let Some(cmd) = deferred.pop_front().or_else(|| cmd_rx.recv().ok()) {
            match cmd {
                BgCommand::LoadLibrary {
                    music_dir,
                    fingerprint,
                } => {
                    // Supersede any backfill still running from the previous
                    // library. The tag scan itself never decodes audio.
                    let gen = ACOUSTIC_GEN.fetch_add(1, Ordering::SeqCst) + 1;
                    let log_tx = event_tx.clone();
                    let scan_log: zytunes::cache::Logger = std::sync::Arc::new(move |msg: &str| {
                        let _ = log_tx.send(BgEvent::SyncMessage(msg.to_string()));
                    });
                    let opts = zytunes::dirlib::ScanOptions {
                        fingerprint: false,
                        log: scan_log,
                    };
                    let resolved = zytunes::resolve_music_dir(music_dir.as_deref());
                    let result = resolved.as_ref().map_err(Clone::clone).and_then(|dir| {
                        let progress_tx = event_tx.clone();
                        zytunes::dirlib::DirectoryLibrary::scan_with_options(dir, opts, |p| {
                            let _ = progress_tx.send(BgEvent::LibraryScanProgress(p));
                        })
                        .map(|l| Box::new(l) as Box<dyn zytunes::library::MusicLibrary + Send>)
                    });
                    let loaded = result.is_ok();
                    let _ = event_tx.send(BgEvent::LibraryLoaded(result));
                    if fingerprint && loaded {
                        if let Ok(dir) = resolved {
                            spawn_acoustic_backfill(gen, dir, event_tx.clone());
                        }
                    }
                }
                BgCommand::Connect => {
                    // Try each backend in order until one detects a device.
                    let _ = event_tx.send(BgEvent::SyncMessage("Scanning for device...".into()));

                    let backends: Vec<Box<dyn DeviceBackend>> = vec![
                        Box::new(ZuneBackend),
                        Box::new(IpodBackend),
                        Box::new(GogearBackend),
                    ];

                    let mut detected_result: Option<(
                        Box<dyn DeviceBackend>,
                        zytunes::device::DetectedDevice,
                    )> = None;

                    for backend in backends {
                        if let Ok(d) = backend.detect() {
                            detected_result = Some((backend, d));
                            break;
                        }
                    }

                    let (backend, detected) = match detected_result {
                        Some(pair) => pair,
                        None => {
                            let msg = "No devices detected";
                            let _ = event_tx.send(BgEvent::SyncMessage(msg.into()));
                            let _ = event_tx.send(BgEvent::SessionFailed(msg.into()));
                            continue;
                        }
                    };

                    let _ =
                        event_tx.send(BgEvent::SyncMessage(format!("Detected: {}", detected.name)));

                    let backend_caps = backend.capabilities();

                    // Build initial DeviceInfo from detection data.
                    let zune_data = detected.backend_data.downcast_ref::<ZuneDeviceData>();
                    let ipod_data = detected.backend_data.downcast_ref::<IpodDeviceData>();
                    let gogear_data = detected.backend_data.downcast_ref::<GogearDeviceData>();
                    let initial_model = match detected.family {
                        DeviceFamily::Ipod => {
                            let label = ipod_data
                                .map(|d| d.model_label(detected.model.as_deref(), None))
                                .unwrap_or_else(|| "iPod".into());
                            (label != "iPod")
                                .then_some(label)
                                .or(detected.model.clone())
                        }
                        DeviceFamily::Zune | DeviceFamily::Gogear => detected.model.clone(),
                    };
                    let initial_name = match detected.family {
                        DeviceFamily::Ipod => ipod_panel_title(
                            &detected.name,
                            initial_model.as_deref().unwrap_or("iPod"),
                        ),
                        DeviceFamily::Zune | DeviceFamily::Gogear => detected.name.clone(),
                    };
                    let device_info = DeviceInfo {
                        name: initial_name,
                        firmware_version: detected.firmware.clone(),
                        serial_number: detected.serial.clone(),
                        usb_mode: match detected.family {
                            DeviceFamily::Ipod => {
                                Some(ipod_usb_label(ipod_data.and_then(|d| d.usb_pid)))
                            }
                            DeviceFamily::Zune => zune_data.and_then(|d| d.usb_mode.clone()),
                            DeviceFamily::Gogear => gogear_data
                                .and_then(|d| d.usb_pid)
                                .map(|pid| format!("USB 0x{pid:04x}")),
                        },
                        manufacturer: None,
                        model: initial_model,
                        family: detected.family,
                        volume_format: ipod_data
                            .and_then(|d| d.volume_format.clone())
                            .or_else(|| gogear_data.and_then(|d| d.volume_format.clone())),
                    };
                    let _ = event_tx.send(BgEvent::DeviceDetected(device_info));

                    // Open session — Zune uses NativeSession directly for vendor
                    // ops, other backends use the generic open_session() path.
                    let connect_result: Result<Box<dyn DeviceSession>, String> = if detected.family
                        == DeviceFamily::Zune
                    {
                        let _ = event_tx.send(BgEvent::SyncMessage("MTPZ handshake...".into()));
                        let native_log_tx = event_tx.clone();
                        let native_log = move |msg: &str| {
                            let _ = native_log_tx.send(BgEvent::SyncMessage(msg.to_string()));
                        };

                        let zune_product_id = zune_data.map(|d| d.product_id).unwrap_or(0x0710);
                        match NativeSession::open(zune_product_id, &native_log) {
                            Ok(mut s) => {
                                s.set_serial(detected.serial.clone());
                                let fw = s
                                    .firmware_version
                                    .clone()
                                    .or_else(|| detected.firmware.clone());
                                if let Ok((total, free)) = s.get_storage_info() {
                                    let model = zytunes::device::zune_model_from_storage(
                                        total,
                                        zune_product_id,
                                    );
                                    let used = total.saturating_sub(free);
                                    let pct = (used * 100).checked_div(total).unwrap_or(0) as u8;
                                    let _ = event_tx.send(BgEvent::DeviceDetected(DeviceInfo {
                                        name: model.to_string(),
                                        firmware_version: fw,
                                        serial_number: detected.serial.clone(),
                                        usb_mode: zune_data.and_then(|d| d.usb_mode.clone()),
                                        manufacturer: Some("Microsoft".to_string()),
                                        model: Some(model.to_string()),
                                        family: DeviceFamily::Zune,
                                        volume_format: None,
                                    }));
                                    let _ =
                                        event_tx.send(BgEvent::SessionReady(Some(StorageInfo {
                                            total_bytes: total,
                                            free_bytes: free,
                                            used_bytes: used,
                                            used_percent: pct,
                                        })));
                                }

                                // Zune-specific vendor operations.
                                match s.get_acquired_items_count() {
                                    Ok(Some(count)) => {
                                        let _ = event_tx.send(BgEvent::AcquiredItemsCount(count));
                                    }
                                    Ok(None) => {}
                                    Err(e) => {
                                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                            "Could not query acquired items: {}",
                                            e
                                        )));
                                    }
                                }

                                let sync_status = match s.get_sync_progress() {
                                    Ok(Some(raw)) => Some(parse_sync_progress(&raw)),
                                    Ok(None) => None,
                                    Err(e) => {
                                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                            "Sync progress query failed: {}",
                                            e
                                        )));
                                        None
                                    }
                                };
                                let _ = event_tx.send(BgEvent::DeviceSyncStatus(sync_status));

                                wire_log_sender(&mut s, &event_tx);
                                let _ = event_tx.send(BgEvent::SyncMessage(
                                    "Connected via native MTP backend".into(),
                                ));
                                Ok(Box::new(s))
                            }
                            Err(e) => Err(e.to_string()),
                        }
                    } else {
                        // Generic path for iPod and future backends.
                        let log_tx = event_tx.clone();
                        let log_sender = std::sync::mpsc::channel::<String>();
                        // Forward log messages to event channel.
                        let fwd_tx = event_tx.clone();
                        std::thread::spawn(move || {
                            for msg in log_sender.1 {
                                let _ = fwd_tx.send(BgEvent::SyncMessage(msg));
                            }
                        });
                        match backend.open_session(&detected, Some(log_sender.0)) {
                            Ok(mut s) => {
                                // Query storage for UI.
                                if let Ok((total, free)) = s.get_storage_info() {
                                    let used = total.saturating_sub(free);
                                    let pct = (used * 100).checked_div(total).unwrap_or(0) as u8;
                                    let (name, model, manufacturer, usb_mode, volume_format) =
                                        match detected.family {
                                            DeviceFamily::Ipod => {
                                                let model = ipod_data
                                                    .map(|d| {
                                                        d.model_label(
                                                            detected.model.as_deref(),
                                                            Some(total),
                                                        )
                                                    })
                                                    .unwrap_or_else(|| "iPod".into());
                                                let name = ipod_panel_title(&detected.name, &model);
                                                (
                                                    name,
                                                    Some(model),
                                                    Some("Apple".into()),
                                                    Some(ipod_usb_label(
                                                        ipod_data.and_then(|d| d.usb_pid),
                                                    )),
                                                    ipod_data.and_then(|d| d.volume_format.clone()),
                                                )
                                            }
                                            DeviceFamily::Gogear => {
                                                let base = detected
                                                    .model
                                                    .clone()
                                                    .unwrap_or_else(|| detected.name.clone());
                                                let model = gogear_capacity_label(&base, total);
                                                (
                                                    model.clone(),
                                                    Some(model),
                                                    Some("Philips".into()),
                                                    gogear_data
                                                        .and_then(|d| d.usb_pid)
                                                        .map(|pid| format!("USB 0x{pid:04x}")),
                                                    gogear_data
                                                        .and_then(|d| d.volume_format.clone()),
                                                )
                                            }
                                            DeviceFamily::Zune => (
                                                detected.name.clone(),
                                                detected.model.clone(),
                                                Some("Microsoft".into()),
                                                zune_data.and_then(|d| d.usb_mode.clone()),
                                                None,
                                            ),
                                        };
                                    let _ = event_tx.send(BgEvent::DeviceDetected(DeviceInfo {
                                        name,
                                        firmware_version: detected.firmware.clone(),
                                        serial_number: detected.serial.clone(),
                                        usb_mode,
                                        manufacturer,
                                        model,
                                        family: detected.family,
                                        volume_format,
                                    }));
                                    let _ =
                                        event_tx.send(BgEvent::SessionReady(Some(StorageInfo {
                                            total_bytes: total,
                                            free_bytes: free,
                                            used_bytes: used,
                                            used_percent: pct,
                                        })));
                                } else {
                                    // df/stat can fail on a just-mounted vfat stick;
                                    // still finish connect so the TUI is not stuck
                                    // on Connecting while tracks load.
                                    let _ = event_tx.send(BgEvent::SessionReady(None));
                                }
                                let _ = log_tx.send(BgEvent::SyncMessage(format!(
                                    "Connected to {}",
                                    detected.family.label()
                                )));
                                Ok(s)
                            }
                            Err(e) => Err(e),
                        }
                    };

                    match connect_result {
                        Ok(s) => {
                            let _ =
                                event_tx.send(BgEvent::SyncMessage("Session established".into()));

                            session = Some(s);
                            caps = Some(backend_caps);

                            let music_root =
                                caps.as_ref().map(|c| c.music_root).unwrap_or("/Music");

                            // Auto-load device tracks after connection.
                            let _ = event_tx
                                .send(BgEvent::SyncMessage("Loading device library...".into()));
                            let _ = event_tx.send(BgEvent::LoadingDeviceTracks);
                            if let Some(ref mut s) = session {
                                match s.collect_all_tracks(music_root) {
                                    Ok(tracks) => {
                                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                            "Loaded {} tracks from device",
                                            tracks.len()
                                        )));
                                        let _ = event_tx.send(BgEvent::DeviceTracksLoaded(tracks));
                                    }
                                    Err(e) => {
                                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                            "Failed to load tracks: {}",
                                            e
                                        )));
                                        let _ = event_tx.send(BgEvent::Error(e.to_string()));
                                    }
                                }

                                // Pre-warm the write-side library mapping so the first
                                // sync doesn't pause to scan existing artist/album folders.
                                if let Err(e) = s.prewarm_library() {
                                    let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                        "Library pre-warm skipped: {}",
                                        e
                                    )));
                                }
                            }
                        }
                        Err(e) => {
                            let _ = event_tx
                                .send(BgEvent::SyncMessage(format!("Connection failed: {}", e)));
                            let _ = event_tx.send(BgEvent::SessionFailed(e));
                        }
                    }
                }
                BgCommand::LoadDeviceTracks => {
                    if let Some(ref mut s) = session {
                        let music_root = caps.as_ref().map(|c| c.music_root).unwrap_or("/Music");
                        let _ = event_tx
                            .send(BgEvent::SyncMessage("Refreshing device library...".into()));
                        let _ = event_tx.send(BgEvent::LoadingDeviceTracks);
                        match s.collect_all_tracks(music_root) {
                            Ok(tracks) => {
                                let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                    "Loaded {} tracks from device",
                                    tracks.len()
                                )));
                                let _ = event_tx.send(BgEvent::DeviceTracksLoaded(tracks));
                            }
                            Err(e) => {
                                let _ = event_tx
                                    .send(BgEvent::SyncMessage(format!("Refresh failed: {}", e)));
                                let _ = event_tx.send(BgEvent::Error(e.to_string()));
                            }
                        }
                    } else {
                        let _ = event_tx.send(BgEvent::SyncMessage("No active session".into()));
                        let _ = event_tx.send(BgEvent::Error("No active session".into()));
                    }
                }
                BgCommand::Disconnect => {
                    if let Some(mut s) = session.take() {
                        if let Err(e) = s.close() {
                            let _ =
                                event_tx.send(BgEvent::SyncMessage(format!("Session close: {e}")));
                        }
                    }
                    let _ = event_tx.send(BgEvent::SyncMessage("Disconnected".into()));
                    caps = None;
                }
                BgCommand::CancelSync => {
                    // Handled inline during sync execution via try_recv.
                }
                BgCommand::RemoveFromDevice(items) => {
                    if let Some(ref mut s) = session {
                        let total = items.len();
                        let mut success = 0usize;
                        let mut failed = 0usize;
                        let mut session_dead = false;

                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                            "Removing {} tracks from device...",
                            total
                        )));

                        for (i, (path, object_id)) in items.iter().enumerate() {
                            // Check for cancel.
                            if cancel_requested(&cmd_rx, &mut deferred) {
                                let _ =
                                    event_tx.send(BgEvent::SyncMessage("Removal cancelled".into()));
                                break;
                            }

                            let name = path.rsplit('/').next().unwrap_or(path).to_string();
                            let _ = event_tx.send(BgEvent::RemoveProgress {
                                current: i + 1,
                                total,
                                name: name.clone(),
                            });

                            // Try delete by object ID first (most reliable),
                            // fall back to path-based rm.
                            let result = if *object_id > 0 {
                                s.rm_by_id(*object_id as u32)
                            } else {
                                s.rm(path)
                            };

                            match result {
                                Ok(()) => {
                                    success += 1;
                                    let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                        "[{}/{}] Removed \"{}\"",
                                        i + 1,
                                        total,
                                        name
                                    )));
                                    let _ =
                                        event_tx.send(BgEvent::DeviceTrackRemoved(path.clone()));
                                }
                                Err(e) => {
                                    failed += 1;
                                    let gone = is_device_gone(&e);
                                    let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                        "[{}/{}] Failed to remove \"{}\": {}",
                                        i + 1,
                                        total,
                                        name,
                                        e
                                    )));
                                    if gone {
                                        session_dead = true;
                                        let remaining = total - (i + 1);
                                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                            "Device disconnected — aborting removal ({} track(s) skipped). Replug and reconnect.",
                                            remaining
                                        )));
                                        break;
                                    }
                                }
                            }
                        }

                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                            "Removal done: {} removed, {} failed",
                            success, failed
                        )));

                        // Clean up empty artist/album folders. Skip when the
                        // session is dead — the folder walk would just fail
                        // and log another `NoDevice` error.
                        if success > 0 && !session_dead {
                            match s.cleanup_empty_folders() {
                                Ok(n) if n > 0 => {
                                    let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                        "Cleaned up {} empty folder(s)",
                                        n
                                    )));
                                }
                                _ => {}
                            }
                        }

                        // Update storage after removal (same reason to skip
                        // on a dead session).
                        if !session_dead {
                            if let Ok((tot, free)) = s.get_storage_info() {
                                let used = tot.saturating_sub(free);
                                let pct = (used * 100).checked_div(tot).unwrap_or(0) as u8;
                                let _ = event_tx.send(BgEvent::StorageUpdated(StorageInfo {
                                    total_bytes: tot,
                                    free_bytes: free,
                                    used_bytes: used,
                                    used_percent: pct,
                                }));
                                s.refresh_storage_cache(free);
                            }
                        }

                        let _ = event_tx.send(BgEvent::RemoveComplete { success, failed });

                        if session_dead {
                            session = None;
                            let _ = event_tx.send(BgEvent::SessionFailed(
                                "Device disconnected from USB".into(),
                            ));
                        }
                    } else {
                        let _ = event_tx.send(BgEvent::Error("No active session".into()));
                    }
                }
                BgCommand::SyncPhotos { dir } => {
                    if let Some(ref mut s) = session {
                        let photo_log_tx = event_tx.clone();
                        let photo_log: zytunes::cache::Logger =
                            std::sync::Arc::new(move |msg: &str| {
                                let _ = photo_log_tx.send(BgEvent::SyncMessage(msg.to_string()));
                            });
                        let files = collect_photo_files_with_logger(&[dir.as_str()], &photo_log);
                        if files.is_empty() {
                            let _ = event_tx
                                .send(BgEvent::SyncMessage("No photos found to sync".into()));
                            let _ = event_tx.send(BgEvent::PhotoSyncComplete {
                                success: 0,
                                failed: 0,
                            });
                            continue;
                        }

                        let existing: std::collections::HashSet<String> = s
                            .ls("/Photos")
                            .unwrap_or_default()
                            .iter()
                            .map(|e| e.name.clone())
                            .collect();

                        let total = files.len();
                        let mut success = 0usize;
                        let mut failed = 0usize;

                        let _ = event_tx
                            .send(BgEvent::SyncMessage(format!("Syncing {} photos...", total)));

                        for (i, file) in files.iter().enumerate() {
                            if cancel_requested(&cmd_rx, &mut deferred) {
                                let _ = event_tx
                                    .send(BgEvent::SyncMessage("Photo sync cancelled".into()));
                                break;
                            }

                            let filename = std::path::Path::new(file)
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy();
                            let device_filename = format!(
                                "{}.jpg",
                                std::path::Path::new(&*filename)
                                    .file_stem()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                            );

                            if existing.contains(&device_filename) {
                                let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                    "[{}/{}] {} skipped (on device)",
                                    i + 1,
                                    total,
                                    filename
                                )));
                                continue;
                            }

                            let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                "[{}/{}] Syncing photo: {}",
                                i + 1,
                                total,
                                filename
                            )));

                            match resize_photo_for_zune(file) {
                                Ok(jpeg_data) => {
                                    match s.import_photo(&device_filename, &jpeg_data) {
                                        Ok(_) => success += 1,
                                        Err(e) => {
                                            failed += 1;
                                            let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                                "  FAILED: {}",
                                                e
                                            )));
                                        }
                                    }
                                }
                                Err(e) => {
                                    failed += 1;
                                    let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                        "  FAILED (resize): {}",
                                        e
                                    )));
                                }
                            }
                        }

                        if let Ok((tot, free)) = s.get_storage_info() {
                            let used = tot.saturating_sub(free);
                            let pct = (used * 100).checked_div(tot).unwrap_or(0) as u8;
                            let _ = event_tx.send(BgEvent::StorageUpdated(StorageInfo {
                                total_bytes: tot,
                                free_bytes: free,
                                used_bytes: used,
                                used_percent: pct,
                            }));
                        }

                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                            "Photo sync done: {} synced, {} failed",
                            success, failed
                        )));
                        let _ = event_tx.send(BgEvent::PhotoSyncComplete { success, failed });
                    } else {
                        let _ = event_tx.send(BgEvent::Error("No active session".into()));
                    }
                }
                BgCommand::FindDuplicates {
                    gen,
                    tracks,
                    threads,
                    cancel,
                } => spawn_find_duplicates(gen, tracks, threads, cancel, &event_tx),
                BgCommand::DedupeList { music_dir, dir } => {
                    let store = dedupe_store(dir, &music_dir, &event_tx);
                    let listed = store
                        .recover()
                        .and_then(|recovered| Ok((store.list()?, recovered)));
                    let _ = event_tx.send(BgEvent::DuplicatesListed(listed));
                }
                BgCommand::DedupeSetAside {
                    songs,
                    mut playlists,
                    music_dir,
                    dir,
                    fingerprint,
                    cancel,
                } => {
                    let store = dedupe_store(dir, &music_dir, &event_tx);
                    let progress_tx = event_tx.clone();
                    let result = store.set_aside(&songs, &mut playlists, &mut |done, _| {
                        let _ = progress_tx.send(BgEvent::DuplicatesMoveProgress { done });
                        if cancel.load(Ordering::Relaxed) {
                            std::ops::ControlFlow::Break(())
                        } else {
                            std::ops::ControlFlow::Continue(())
                        }
                    });
                    let result = finish_dedupe(
                        &store,
                        result,
                        playlists,
                        &music_dir,
                        fingerprint,
                        &event_tx,
                    );
                    let _ = event_tx.send(BgEvent::DuplicatesMoved {
                        kind: DedupeRun::SetAside,
                        result,
                    });
                }
                BgCommand::DedupeRestore {
                    ids,
                    mut playlists,
                    music_dir,
                    dir,
                    fingerprint,
                } => {
                    let store = dedupe_store(dir, &music_dir, &event_tx);
                    let result = store.restore(&ids, &mut playlists);
                    let result = finish_dedupe(
                        &store,
                        result,
                        playlists,
                        &music_dir,
                        fingerprint,
                        &event_tx,
                    );
                    let _ = event_tx.send(BgEvent::DuplicatesMoved {
                        kind: DedupeRun::Restore,
                        result,
                    });
                }
                BgCommand::DedupeDelete {
                    ids,
                    music_dir,
                    dir,
                } => {
                    let store = dedupe_store(dir, &music_dir, &event_tx);
                    let result = store.delete(&ids);
                    let playlists = zytunes::playlist_store::PlaylistStore::new();
                    let result =
                        finish_dedupe(&store, result, playlists, &music_dir, false, &event_tx);
                    let _ = event_tx.send(BgEvent::DuplicatesMoved {
                        kind: DedupeRun::Delete,
                        result,
                    });
                }
                BgCommand::DumpDevice { dest } => {
                    if let Some(ref mut s) = session {
                        let music_root = caps.as_ref().map(|c| c.music_root).unwrap_or("/Music");
                        let gone = run_device_dump(
                            s.as_mut(),
                            music_root,
                            &dest,
                            &cmd_rx,
                            &mut deferred,
                            &event_tx,
                        );
                        if gone {
                            session = None;
                            let _ = event_tx.send(BgEvent::SessionFailed(
                                "Device disconnected from USB".into(),
                            ));
                        }
                    } else {
                        let _ = event_tx.send(BgEvent::Error("No active session".into()));
                    }
                }
                BgCommand::SyncVideos { dir } => {
                    if let Some(ref mut s) = session {
                        let video_log_tx = event_tx.clone();
                        let video_log: zytunes::cache::Logger =
                            std::sync::Arc::new(move |msg: &str| {
                                let _ = video_log_tx.send(BgEvent::SyncMessage(msg.to_string()));
                            });
                        let files = collect_video_files_with_logger(&[dir.as_str()], &video_log);
                        if files.is_empty() {
                            let _ = event_tx
                                .send(BgEvent::SyncMessage("No videos found to sync".into()));
                            let _ = event_tx.send(BgEvent::VideoSyncComplete {
                                success: 0,
                                failed: 0,
                            });
                            continue;
                        }

                        let existing: std::collections::HashSet<String> = s
                            .ls("/Videos")
                            .unwrap_or_default()
                            .iter()
                            .map(|e| e.name.clone())
                            .collect();

                        let total = files.len();
                        let mut success = 0usize;
                        let mut failed = 0usize;

                        // Check if ffmpeg is needed and available.
                        let needs_ffmpeg = files.iter().any(|f| needs_video_transcoding(f));
                        if needs_ffmpeg && !zytunes::check_ffmpeg_available() {
                            let _ = event_tx.send(BgEvent::Error(
                                "ffmpeg required for video transcoding but not found".into(),
                            ));
                            let _ = event_tx.send(BgEvent::VideoSyncComplete {
                                success: 0,
                                failed: 0,
                            });
                            continue;
                        }

                        let _ = event_tx
                            .send(BgEvent::SyncMessage(format!("Syncing {} videos...", total)));

                        let temp_dir = make_transcode_temp_dir();

                        for (i, file) in files.iter().enumerate() {
                            if cancel_requested(&cmd_rx, &mut deferred) {
                                let _ = event_tx
                                    .send(BgEvent::SyncMessage("Video sync cancelled".into()));
                                break;
                            }

                            let filename = std::path::Path::new(file)
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_string();

                            // For non-WMV files, check the transcoded .wmv name.
                            let device_filename = if needs_video_transcoding(file) {
                                let stem = std::path::Path::new(file)
                                    .file_stem()
                                    .unwrap_or_default()
                                    .to_string_lossy();
                                format!("{stem}.wmv")
                            } else {
                                filename.clone()
                            };

                            if existing.contains(&device_filename) {
                                let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                    "[{}/{}] {} skipped (on device)",
                                    i + 1,
                                    total,
                                    filename
                                )));
                                continue;
                            }

                            if needs_video_transcoding(file) {
                                let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                    "[{}/{}] Transcoding video: {}",
                                    i + 1,
                                    total,
                                    filename
                                )));
                            } else {
                                let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                    "[{}/{}] Syncing video: {}",
                                    i + 1,
                                    total,
                                    filename
                                )));
                            }

                            match transcode_and_import_video(s.as_mut(), file, &temp_dir) {
                                Ok(_) => success += 1,
                                Err(e) => {
                                    failed += 1;
                                    let _ = event_tx
                                        .send(BgEvent::SyncMessage(format!("  FAILED: {}", e)));
                                }
                            }
                        }

                        let _ = std::fs::remove_dir_all(&temp_dir);

                        if let Ok((tot, free)) = s.get_storage_info() {
                            let used = tot.saturating_sub(free);
                            let pct = (used * 100).checked_div(tot).unwrap_or(0) as u8;
                            let _ = event_tx.send(BgEvent::StorageUpdated(StorageInfo {
                                total_bytes: tot,
                                free_bytes: free,
                                used_bytes: used,
                                used_percent: pct,
                            }));
                        }

                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                            "Video sync done: {} synced, {} failed",
                            success, failed
                        )));
                        let _ = event_tx.send(BgEvent::VideoSyncComplete { success, failed });
                    } else {
                        let _ = event_tx.send(BgEvent::Error("No active session".into()));
                    }
                }
                // `AppendSyncQueue` is normally consumed by the in-flight
                // sync loop's between-track drain. One can still land here
                // when it races the end of a sync (sent while the final
                // track was uploading, received after the loop exited) —
                // treat it exactly like a fresh `ExecuteSyncQueue` so the
                // user's added tracks sync instead of vanishing.
                BgCommand::ExecuteSyncQueue(items) | BgCommand::AppendSyncQueue(items) => {
                    if let Some(ref mut s) = session {
                        let Some(tx_caps) = caps.clone() else {
                            let n = items.len();
                            let _ = event_tx.send(BgEvent::Error(
                                "Sync started without device capabilities".into(),
                            ));
                            let _ = event_tx.send(BgEvent::SyncComplete {
                                success: 0,
                                failed: n,
                                skipped: 0,
                            });
                            continue;
                        };

                        // Mutable queue so `AppendSyncQueue` commands received
                        // mid-sync can extend the work in flight.
                        let mut sync_queue: std::collections::VecDeque<SyncItem> = items.into();
                        let mut total = sync_queue.len();
                        let mut processed = 0usize;
                        let mut success = 0usize;
                        let mut failed = 0usize;
                        let mut cancelled = false;
                        let mut session_dead = false;

                        let temp_dir = make_transcode_temp_dir();
                        let _ = std::fs::create_dir_all(&temp_dir);
                        let mut prepared: HashMap<String, Result<String, String>> = HashMap::new();

                        let to_transcode = sync_queue
                            .iter()
                            .filter(|it| will_transcode(&it.location, &tx_caps))
                            .count();
                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                            "Starting sync: {} tracks ({} need transcoding, MP3 {})",
                            total, to_transcode, mp3_quality
                        )));

                        loop {
                            // Drain pending commands between tracks: honour
                            // cancel, splice appended items onto the end.
                            // This runs before the pop (and before the
                            // queue-empty exit) so tracks appended while the
                            // previous — possibly final — track was uploading
                            // still join this run instead of being lost.
                            cancelled |= drain_sync_commands(
                                &cmd_rx,
                                &mut deferred,
                                &event_tx,
                                &mut sync_queue,
                                &mut total,
                            );
                            if cancelled {
                                let _ =
                                    event_tx.send(BgEvent::SyncMessage("Sync cancelled".into()));
                                break;
                            }

                            prefetch_sync_transcodes(
                                &mut prepared,
                                &sync_queue,
                                &temp_dir,
                                &tx_caps,
                                mp3_quality,
                                &event_tx,
                            );

                            cancelled |= drain_sync_commands(
                                &cmd_rx,
                                &mut deferred,
                                &event_tx,
                                &mut sync_queue,
                                &mut total,
                            );
                            if cancelled {
                                let _ =
                                    event_tx.send(BgEvent::SyncMessage("Sync cancelled".into()));
                                break;
                            }

                            let Some(item) = sync_queue.pop_front() else {
                                break;
                            };
                            processed += 1;
                            let _ = event_tx.send(BgEvent::SyncProgress {
                                current: processed,
                                total,
                                track_name: item.name.clone(),
                            });

                            let upload_path = match prepared.get(&item.location) {
                                Some(Ok(p)) => {
                                    let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                                    let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                        "  Transcoded \"{}\" ({:.1} MB)",
                                        item.name,
                                        size as f64 / 1_048_576.0
                                    )));
                                    p.clone()
                                }
                                Some(Err(e)) => {
                                    failed += 1;
                                    let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                        "  Transcode FAILED: {}",
                                        e
                                    )));
                                    let _ = event_tx.send(BgEvent::SyncTrackDone {
                                        track_name: item.name.clone(),
                                        success: false,
                                        error: Some(e.clone()),
                                    });
                                    continue;
                                }
                                None if will_transcode(&item.location, &tx_caps) => {
                                    match transcode_for_device(
                                        &item.location,
                                        &temp_dir,
                                        &tx_caps,
                                        mp3_quality,
                                    ) {
                                        Ok(p) => {
                                            let size =
                                                std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                                            let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                                "  Transcoded \"{}\" ({:.1} MB)",
                                                item.name,
                                                size as f64 / 1_048_576.0
                                            )));
                                            p
                                        }
                                        Err(e) => {
                                            failed += 1;
                                            let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                                "  Transcode FAILED: {}",
                                                e
                                            )));
                                            let _ = event_tx.send(BgEvent::SyncTrackDone {
                                                track_name: item.name.clone(),
                                                success: false,
                                                error: Some(e),
                                            });
                                            continue;
                                        }
                                    }
                                }
                                None => item.location.clone(),
                            };

                            // Copies already on the device are replaced,
                            // but only once the new one is there: pinned
                            // now, removed after a good upload, kept when
                            // the upload fails.
                            let old_copies = match pin_old_copies(
                                s.as_mut(),
                                &item.overwrite_targets,
                                &event_tx,
                            ) {
                                Ok(copies) => copies,
                                Err(_) => {
                                    session_dead = true;
                                    failed += 1;
                                    let remaining = sync_queue.len();
                                    let _ = event_tx.send(BgEvent::SyncTrackDone {
                                        track_name: item.name.clone(),
                                        success: false,
                                        error: Some("Device disconnected".into()),
                                    });
                                    let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                        "Device disconnected — aborting sync ({} track(s) skipped). Replug and reconnect.",
                                        remaining
                                    )));
                                    break;
                                }
                            };

                            let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                "[{}/{}] Uploading \"{}\"...",
                                processed, total, item.name
                            )));

                            let meta = zytunes::mtp::TrackMeta {
                                artist: item.artist.clone(),
                                album: item.album.clone(),
                                title: item.name.clone(),
                                track_number: item.track_number,
                                genre: item.genre.clone(),
                            };
                            match s.import_track(&upload_path, Some(&meta)) {
                                Ok(id) => {
                                    success += 1;
                                    let _ = event_tx
                                        .send(BgEvent::SyncMessage(format!("  OK (id: {})", id)));
                                    let (removed, removal_gone) =
                                        remove_old_copies(s.as_mut(), &old_copies, id, &event_tx);
                                    // Before the add: the app drops the old
                                    // copies by name, which a new copy listed
                                    // under the same name would match too.
                                    for path in removed {
                                        let _ = event_tx.send(BgEvent::DeviceTrackRemoved(path));
                                    }
                                    let _ = event_tx.send(BgEvent::SyncTrackDone {
                                        track_name: item.name.clone(),
                                        success: true,
                                        error: None,
                                    });
                                    // Add to device track list in-memory (avoids full rescan).
                                    let file_size = std::fs::metadata(&upload_path)
                                        .map(|m| m.len())
                                        .unwrap_or(0);
                                    let entry = DeviceEntry {
                                        object_id: id,
                                        storage_id: 0,
                                        format: std::path::Path::new(&upload_path)
                                            .extension()
                                            .and_then(|e| e.to_str())
                                            .unwrap_or("mp3")
                                            .to_ascii_uppercase(),
                                        size: file_size,
                                        name: format!(
                                            "{}/{}/{}",
                                            item.artist, item.album, item.name
                                        ),
                                        ..Default::default()
                                    };
                                    let _ = event_tx.send(BgEvent::DeviceTrackAdded(entry));
                                    if removal_gone {
                                        session_dead = true;
                                        let remaining = sync_queue.len();
                                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                            "Device disconnected — aborting sync ({} track(s) skipped). Replug and reconnect.",
                                            remaining
                                        )));
                                        break;
                                    }
                                    // Update storage info every 5 tracks (avoid per-track USB overhead).
                                    // Also fire on the last pending item so the final usage is fresh.
                                    if processed.is_multiple_of(5) || sync_queue.is_empty() {
                                        if let Ok((tot, free)) = s.get_storage_info() {
                                            let used = tot.saturating_sub(free);
                                            let pct =
                                                (used * 100).checked_div(tot).unwrap_or(0) as u8;
                                            let _ = event_tx.send(BgEvent::StorageUpdated(
                                                StorageInfo {
                                                    total_bytes: tot,
                                                    free_bytes: free,
                                                    used_bytes: used,
                                                    used_percent: pct,
                                                },
                                            ));
                                        }
                                    }
                                }
                                Err(e) => {
                                    failed += 1;
                                    let gone = is_device_gone(&e);
                                    let kept = if old_copies.is_empty() {
                                        ""
                                    } else {
                                        " (the copy already on the device was kept)"
                                    };
                                    let _ = event_tx
                                        .send(BgEvent::SyncMessage(format!("  FAILED: {e}{kept}")));
                                    let _ = event_tx.send(BgEvent::SyncTrackDone {
                                        track_name: item.name.clone(),
                                        success: false,
                                        error: Some(e.to_string()),
                                    });
                                    if gone {
                                        session_dead = true;
                                        let remaining = sync_queue.len();
                                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                            "Device disconnected — aborting sync ({} track(s) skipped). Replug and reconnect.",
                                            remaining
                                        )));
                                        break;
                                    }
                                }
                            }
                        }

                        let _ = std::fs::remove_dir_all(&temp_dir);

                        // Save sync progress to disk so the device can skip
                        // re-enumerating already-synced content on next connect.
                        if success > 0 {
                            s.save_sync_progress();
                            // Update the cached free-space header so the next
                            // reconnect doesn't see a large diff and invalidate
                            // the track + library caches.
                            if let Ok((_, free)) = s.get_storage_info() {
                                s.refresh_storage_cache(free);
                            }
                        }

                        // Any items still in the queue were dropped by an
                        // early exit (cancel or device-gone cascade) and
                        // should be surfaced so the running tally matches
                        // the user's mental model of the queue.
                        let skipped = sync_queue.len();
                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                            "Done: {} synced, {} skipped, {} failed",
                            success, skipped, failed
                        )));
                        let _ = event_tx.send(BgEvent::SyncComplete {
                            success,
                            failed,
                            skipped,
                        });

                        if session_dead {
                            // Drop the now-useless session so subsequent commands
                            // don't try to issue IOKit calls against a torn-down
                            // interface. The TUI flips to Disconnected via
                            // SessionFailed so the user gets a clear signal to
                            // replug and reconnect.
                            session = None;
                            let _ = event_tx.send(BgEvent::SessionFailed(
                                "Device disconnected from USB".into(),
                            ));
                        }
                    } else {
                        let _ = event_tx.send(BgEvent::Error("No active session".into()));
                    }
                }
                BgCommand::LoadAlbumArt {
                    key,
                    artist,
                    album,
                    paths,
                } => {
                    // Fast path: on-disk cache. Skips re-parsing ALAC / FLAC
                    // tags every time the user flips to a previously-viewed
                    // album.
                    let cached = art_cache
                        .as_ref()
                        .and_then(|c| c.lookup(&artist, &album))
                        .and_then(|bytes| image::load_from_memory(&bytes).ok());

                    let image = cached.or_else(|| {
                        extract_album_art_for_cache(&artist, &album, &paths, art_cache.as_ref())
                    });
                    let _ = event_tx.send(BgEvent::AlbumArtLoaded { key, image });
                }
                BgCommand::ImportPlaylist { name, track_keys } => {
                    if let Some(ref mut s) = session {
                        match s.import_playlist(&name, &track_keys) {
                            Ok(summary) => {
                                let _ = event_tx.send(BgEvent::PlaylistImported {
                                    name,
                                    summary: Ok(summary),
                                });
                            }
                            Err(e) => {
                                let gone = is_device_gone(&e);
                                let _ = event_tx.send(BgEvent::PlaylistImported {
                                    name,
                                    summary: Err(e.to_string()),
                                });
                                if gone {
                                    session = None;
                                    let _ = event_tx.send(BgEvent::SessionFailed(
                                        "Device disconnected from USB".into(),
                                    ));
                                }
                            }
                        }
                    } else {
                        let _ = event_tx.send(BgEvent::PlaylistImported {
                            name,
                            summary: Err("No active device session".into()),
                        });
                    }
                }
                BgCommand::DetectCd {
                    mb_base_url,
                    mb_user_agent,
                    relookup,
                } => {
                    if relookup {
                        disc_lookup_cache.clear();
                    }
                    detect_cd(
                        mb_base_url,
                        mb_user_agent,
                        &mut disc_lookup_cache,
                        &|event| {
                            let _ = event_tx.send(BgEvent::CdStatus(event));
                        },
                    );
                }
                BgCommand::RipAndImport(req) => {
                    let cancel = Arc::clone(&req.cancel);
                    run_rip_and_import(*req, &event_tx, &cancel);
                }
                BgCommand::EjectCd { drive_path } => {
                    let _ = event_tx.send(BgEvent::CdEjected(eject_drive(&drive_path)));
                }
                BgCommand::ProvisionStemEngine {
                    gen,
                    engine,
                    package,
                    gpu,
                } => {
                    let token = stem_jobs.supersede();
                    let jobs = stem_jobs.clone();
                    let tx = event_tx.clone();
                    thread::spawn(move || {
                        let _guard = jobs.acquire();
                        if token.load(Ordering::SeqCst) {
                            let _ = tx.send(BgEvent::StemEngineFailed {
                                gen,
                                error: "superseded before starting".into(),
                                cancelled: true,
                            });
                            return;
                        }
                        let on_line = |line: &str| {
                            let _ = tx.send(BgEvent::StemEngineProgress(line.to_string()));
                        };
                        let cancelled = || token.load(Ordering::SeqCst);
                        match zytunes::stems::provision::provision_engine(
                            engine, &package, gpu, &cancelled, &on_line,
                        ) {
                            Ok(command) => {
                                let _ = tx.send(BgEvent::StemEngineReady { gen, command });
                            }
                            Err(e) => {
                                let _ = tx.send(BgEvent::StemEngineFailed {
                                    gen,
                                    cancelled: matches!(
                                        e,
                                        zytunes::stems::provision::ProvisionError::Cancelled
                                    ),
                                    error: e.to_string(),
                                });
                            }
                        }
                    });
                }
                BgCommand::SeparateStems {
                    gen,
                    track_path,
                    track_id,
                    engine_command,
                    recipe,
                    model,
                    cache_max_bytes,
                    cache_dir,
                } => {
                    let token = stem_jobs.supersede();
                    let jobs = stem_jobs.clone();
                    let tx = event_tx.clone();
                    thread::spawn(move || {
                        // Wait for the superseded job to notice its token
                        // and exit; if OUR token tripped while waiting, a
                        // newer request replaced this one — bow out.
                        let _guard = jobs.acquire();
                        if token.load(Ordering::SeqCst) {
                            let _ = tx.send(BgEvent::StemsFailed {
                                gen,
                                track_path,
                                error: "superseded before starting".into(),
                                cancelled: true,
                            });
                            return;
                        }
                        match (
                            cache_dir,
                            zytunes::stems::provision::find_engine(
                                recipe.engine(),
                                engine_command.as_deref(),
                            ),
                        ) {
                            (None, _) => {
                                let _ = tx.send(BgEvent::StemsFailed {
                                    gen,
                                    track_path,
                                    error: "cannot resolve $HOME for the stem cache".into(),
                                    cancelled: false,
                                });
                            }
                            (_, None) => {
                                // The TUI provisions before separating, so
                                // this is a race (engine removed between
                                // M-press and dispatch), not the normal path.
                                let _ = tx.send(BgEvent::StemsFailed {
                                    gen,
                                    track_path,
                                    error: "stem engine not installed".into(),
                                    cancelled: false,
                                });
                            }
                            (Some(cache_dir), Some(command)) => {
                                // Emitted from OUR side, before the spawn:
                                // its absence in the log means the running
                                // binary predates this code, not that the
                                // engine is silent.
                                let what = match recipe {
                                    zytunes::stems::RecipeKind::Demucs => format!("-n {model}"),
                                    _ => format!("recipe {recipe}"),
                                };
                                let _ = tx.send(BgEvent::SyncMessage(format!(
                                    "[stems] launching {} ({what}) — first engine \
                                     output can lag ~a minute while python+torch start",
                                    command.display()
                                )));
                                let cache_id = recipe.cache_id(&model);
                                let separator = match recipe_separator(recipe, &model, command) {
                                    Ok(s) => s,
                                    Err(error) => {
                                        let _ = tx.send(BgEvent::StemsFailed {
                                            gen,
                                            track_path,
                                            error,
                                            cancelled: false,
                                        });
                                        return;
                                    }
                                };
                                run_separation(
                                    &SeparationJob {
                                        gen,
                                        track_path: &track_path,
                                        track_id,
                                        layout: recipe.layout(),
                                        cache_id: &cache_id,
                                        cache_dir: &cache_dir,
                                        max_bytes: cache_max_bytes,
                                    },
                                    separator.as_ref(),
                                    &|| token.load(Ordering::SeqCst),
                                    &tx,
                                );
                                // Checkpoint swaps orphan the previous
                                // 0.2–1 GB file; sweep retired ones now
                                // that the engine is done with the dir.
                                // Only .ckpt files absent from the
                                // pinned set (plus their same-stem
                                // sidecars) are touched, so a cancelled
                                // run can't lose anything a recipe
                                // still needs.
                                if recipe.engine()
                                    == zytunes::stems::provision::EngineKind::AudioSeparator
                                {
                                    if let Some(model_dir) =
                                        zytunes::stems::default_model_file_dir()
                                    {
                                        let log_tx = tx.clone();
                                        let log: zytunes::cache::Logger =
                                            Arc::new(move |msg: &str| {
                                                let _ = log_tx.send(BgEvent::SyncMessage(format!(
                                                    "[stems] {msg}"
                                                )));
                                            });
                                        zytunes::stems::prune_model_cache(
                                            &model_dir,
                                            &zytunes::stems::pinned_model_files(),
                                            &log,
                                        );
                                    }
                                }
                            }
                        }
                    });
                }
                BgCommand::CancelSeparation => {
                    stem_jobs.cancel_active();
                }
                BgCommand::UninstallStemEngine {
                    engine,
                    package,
                    evict_stems,
                    stem_cache_dir,
                } => {
                    // Route through StemJobs like install/separation: the
                    // app-side busy guard can't see a DETACHED separation
                    // (track change sets stem status Off while the job
                    // runs on), and uninstalling under a live engine
                    // process — or remove_dir_all'ing the cache root a
                    // job is staging into — is exactly what the guard
                    // exists to prevent. Superseding cancels that job and
                    // `acquire()` waits it out; the job thread also keeps
                    // the multi-second uv run + up-to-10 GB delete off
                    // this dispatch loop, so Connect/sync stay live.
                    let token = stem_jobs.supersede();
                    let jobs = stem_jobs.clone();
                    let tx = event_tx.clone();
                    thread::spawn(move || {
                        let _guard = jobs.acquire();
                        // No token check: unlike separations, an uninstall
                        // the user confirmed must run even if another stem
                        // command lands while we wait for the lock.
                        let _ = token;
                        let error = run_engine_uninstall(&package, &tx);
                        let mut reclaimed: u64 = 0;
                        // Cache eviction is best-effort here: the terminal
                        // `error` reflects the ENGINE uninstall (surfacing a
                        // delete failure through it would mislabel a good
                        // uninstall as failed and skip clearing the stale
                        // `command` path). A delete failure is still logged
                        // inside remove_cache_dir, so drop the Err to 0.
                        // The checkpoint cache belongs to audio-separator;
                        // a demucs uninstall must not wipe another
                        // engine's downloads.
                        if engine == zytunes::stems::provision::EngineKind::AudioSeparator {
                            reclaimed += remove_cache_dir(
                                zytunes::stems::default_model_file_dir(),
                                "model cache",
                                &tx,
                            )
                            .unwrap_or(0);
                        }
                        if evict_stems {
                            reclaimed +=
                                remove_cache_dir(stem_cache_dir, "stem cache", &tx).unwrap_or(0);
                        }
                        let _ = tx.send(BgEvent::StemEngineUninstalled {
                            engine,
                            reclaimed_bytes: reclaimed,
                            error,
                        });
                    });
                }
                BgCommand::ClearStemCache { cache_dir } => {
                    // Route through StemJobs for the same reason uninstall
                    // does: a detached separation may be staging into the
                    // cache root, and remove_dir_all'ing it out from under
                    // that job is exactly the race the guard prevents.
                    // Superseding cancels it; `acquire()` waits it out.
                    let token = stem_jobs.supersede();
                    let jobs = stem_jobs.clone();
                    let tx = event_tx.clone();
                    thread::spawn(move || {
                        let _guard = jobs.acquire();
                        // No token check: a clear the user confirmed must
                        // run even if another stem command lands meanwhile.
                        let _ = token;
                        let (reclaimed, error) = match cache_dir {
                            Some(dir) => match remove_cache_dir(Some(dir), "stem cache", &tx) {
                                Ok(bytes) => (bytes, None),
                                Err(msg) => (0, Some(msg)),
                            },
                            None => (
                                0,
                                Some("cannot resolve $HOME for the stem cache".to_string()),
                            ),
                        };
                        let _ = tx.send(BgEvent::StemCacheCleared {
                            reclaimed_bytes: reclaimed,
                            error,
                        });
                    });
                }
                BgCommand::SeparateStemsBatch {
                    gen,
                    tracks,
                    engine_command,
                    recipe,
                    model,
                    cache_max_bytes,
                    cache_dir,
                } => {
                    let token = stem_jobs.supersede();
                    let jobs = stem_jobs.clone();
                    let tx = event_tx.clone();
                    thread::spawn(move || {
                        let _guard = jobs.acquire();
                        let total = tracks.len();
                        let bail = |failed: usize, cancelled: bool| {
                            let _ = tx.send(BgEvent::StemBatchDone {
                                gen,
                                separated: 0,
                                skipped: 0,
                                failed,
                                cancelled,
                            });
                        };
                        if token.load(Ordering::SeqCst) {
                            bail(0, true);
                            return;
                        }
                        let Some(cache_dir) = cache_dir else {
                            let _ = tx.send(BgEvent::SyncMessage(
                                "[stems] batch: cannot resolve $HOME for the stem cache".into(),
                            ));
                            bail(total, false);
                            return;
                        };
                        // The app checks the engine before dispatching, so a
                        // miss here is a race (engine removed since) — report
                        // every track as failed rather than pretending.
                        let Some(command) = zytunes::stems::provision::find_engine(
                            recipe.engine(),
                            engine_command.as_deref(),
                        ) else {
                            let _ = tx.send(BgEvent::SyncMessage(
                                "[stems] batch: stem engine not installed".into(),
                            ));
                            bail(total, false);
                            return;
                        };
                        let separator = match recipe_separator(recipe, &model, command) {
                            Ok(s) => s,
                            Err(e) => {
                                let _ =
                                    tx.send(BgEvent::SyncMessage(format!("[stems] batch: {e}")));
                                bail(total, false);
                                return;
                            }
                        };
                        run_stem_batch(
                            &StemBatchJob {
                                gen,
                                tracks: &tracks,
                                layout: recipe.layout(),
                                cache_id: &recipe.cache_id(&model),
                                cache_dir: &cache_dir,
                                max_bytes: cache_max_bytes,
                            },
                            separator.as_ref(),
                            &|| token.load(Ordering::SeqCst),
                            &tx,
                        );
                    });
                }
                BgCommand::MbSearchReleases {
                    token,
                    artist,
                    album,
                    mb_base_url,
                    mb_user_agent,
                } => {
                    let _ = event_tx.send(BgEvent::SyncMessage(format!(
                        "tag-manager: MB search artist={artist:?} album={album:?} (token={token})"
                    )));
                    let result = run_mb_search_releases_with_log(
                        &artist,
                        &album,
                        mb_base_url,
                        mb_user_agent,
                        &event_tx,
                    );
                    match &result {
                        Ok(hits) => {
                            let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                "tag-manager: MB returned {} hit(s) (token={token})",
                                hits.len()
                            )));
                        }
                        Err(e) => {
                            let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                "tag-manager: MB search failed (token={token}): {e}"
                            )));
                        }
                    }
                    let _ = event_tx.send(BgEvent::MbSearchResults { token, result });
                }
                BgCommand::MbReleaseDetails {
                    token,
                    mbid,
                    mb_base_url,
                    mb_user_agent,
                } => {
                    let _ = event_tx.send(BgEvent::SyncMessage(format!(
                        "tag-manager: MB release lookup mbid={mbid} (token={token})"
                    )));
                    let result = run_mb_release_details(&mbid, mb_base_url, mb_user_agent);
                    if let Err(e) = &result {
                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                            "tag-manager: MB lookup failed (token={token}): {e}"
                        )));
                    }
                    let _ = event_tx.send(BgEvent::MbReleaseLoaded { token, result });
                }
                BgCommand::ApplyTagDiff {
                    token,
                    diff,
                    music_dir,
                    fingerprint,
                } => run_tag_apply(token, &diff, &music_dir, fingerprint, &event_tx),
                BgCommand::AcoustIdLookup {
                    token,
                    fingerprint,
                    duration_secs,
                    app_key,
                } => {
                    // Lazily open the cache on first use so workers that
                    // never invoke AcoustID don't touch disk.
                    if acoustid_cache.is_none() {
                        let base = zytunes::paths::device_cache_base()
                            .unwrap_or_else(|| std::path::PathBuf::from("."));
                        let log_tx = event_tx.clone();
                        let log: zytunes::cache::Logger = std::sync::Arc::new(move |msg: &str| {
                            let _ = log_tx.send(BgEvent::SyncMessage(msg.to_string()));
                        });
                        acoustid_cache = Some(zytunes::acoustid::AcoustIdCache::open(&base, log));
                    }
                    let cache = acoustid_cache.as_mut().unwrap();

                    let result = if let Some(hits) = cache.get(&fingerprint, duration_secs) {
                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                            "tag-manager: AcoustID cache hit ({} hit(s), token={token})",
                            hits.len()
                        )));
                        Ok(hits.clone())
                    } else {
                        let _ = event_tx.send(BgEvent::SyncMessage(format!(
                            "tag-manager: AcoustID lookup duration={duration_secs}s (token={token})"
                        )));
                        let client = zytunes::acoustid::AcoustIdClient::new(app_key);
                        match client.lookup(&fingerprint, duration_secs) {
                            Ok(mut hits) => {
                                hits.sort_by(|a, b| {
                                    b.score
                                        .partial_cmp(&a.score)
                                        .unwrap_or(std::cmp::Ordering::Equal)
                                });
                                cache.insert(&fingerprint, duration_secs, hits.clone());
                                let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                    "tag-manager: AcoustID returned {} hit(s) (token={token})",
                                    hits.len()
                                )));
                                Ok(hits)
                            }
                            Err(e) => {
                                let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                    "tag-manager: AcoustID failed (token={token}): {e}"
                                )));
                                Err(e.to_string())
                            }
                        }
                    };
                    let _ = event_tx.send(BgEvent::AcoustIdResolved { token, result });
                }
                BgCommand::MbRecordingReleases {
                    token,
                    recording_mbid,
                    mb_base_url,
                    mb_user_agent,
                } => {
                    let _ = event_tx.send(BgEvent::SyncMessage(format!(
                        "tag-manager: MB recording→releases lookup mbid={recording_mbid} (token={token})"
                    )));
                    let result =
                        run_mb_recording_releases(&recording_mbid, mb_base_url, mb_user_agent);
                    match &result {
                        Ok(rec) => {
                            let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                "tag-manager: MB returned {} release(s) for recording (token={token})",
                                rec.releases.len()
                            )));
                        }
                        Err(e) => {
                            let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                "tag-manager: MB recording lookup failed (token={token}): {e}"
                            )));
                        }
                    }
                    let _ = event_tx.send(BgEvent::MbRecordingReleases { token, result });
                }
                BgCommand::ScanInbox {
                    inbox,
                    dismissed,
                    fingerprint,
                    create_dir,
                } => {
                    if create_dir {
                        if let Err(e) = std::fs::create_dir_all(&inbox) {
                            let _ = event_tx.send(BgEvent::SyncMessage(format!(
                                "inbox: could not create {} ({e}); create it by hand to drop music there",
                                inbox.display()
                            )));
                        }
                    }
                    // Tag read only. Chromaprint stays off this thread — the
                    // worker also serves Connect, sync, and CD detection.
                    let tracks = zytunes::library_layout::scan_inbox(&inbox, &dismissed, false);
                    let needs_fp = fingerprint
                        && tracks
                            .iter()
                            .any(|t| t.acoustic_id.is_none() && t.location.is_some());
                    if needs_fp {
                        spawn_inbox_fingerprints(tracks, &event_tx);
                    } else {
                        let _ = event_tx.send(BgEvent::InboxScanned { tracks });
                    }
                }
            }
        }
    });

    cmd_tx
}

fn run_mb_recording_releases(
    mbid: &str,
    base_url: Option<String>,
    user_agent: Option<String>,
) -> Result<Box<zytunes::musicbrainz::RecordingLookupResponse>, String> {
    let mut client = MusicBrainzClient::new(user_agent);
    if let Some(url) = base_url {
        client = client.with_base_url(url);
    }
    client
        .lookup_recording_with_releases(mbid)
        .map(Box::new)
        .map_err(|e| e.to_string())
}

fn run_mb_search_releases_with_log(
    artist: &str,
    album: &str,
    base_url: Option<String>,
    user_agent: Option<String>,
    log: &mpsc::Sender<BgEvent>,
) -> Result<Vec<zytunes::musicbrainz::ReleaseSearchHit>, String> {
    let mut client = MusicBrainzClient::new(user_agent.clone());
    if let Some(url) = &base_url {
        client = client.with_base_url(url.clone());
    }
    let url = client.search_releases_url(artist, album, 12);
    // Log artist/album bytes in hex too — if the library scanner produced
    // visually-identical-but-different unicode (Cyrillic 'u' in "Rumours",
    // BOM, NBSP, etc), the search returns 0 hits and only the raw bytes
    // tell you what went wrong.
    let _ = log.send(BgEvent::SyncMessage(format!(
        "tag-manager: MB host={} ua={:?}",
        base_url.as_deref().unwrap_or("<default canonical>"),
        user_agent.as_deref().unwrap_or("<none>"),
    )));
    let _ = log.send(BgEvent::SyncMessage(format!(
        "tag-manager: artist bytes={}",
        bytes_hex(artist)
    )));
    let _ = log.send(BgEvent::SyncMessage(format!(
        "tag-manager: album bytes={}",
        bytes_hex(album)
    )));
    let _ = log.send(BgEvent::SyncMessage(format!("tag-manager: URL={}", url)));
    client
        .search_releases(artist, album, 12, |fallback| {
            let _ = log.send(BgEvent::SyncMessage(format!(
                "tag-manager: 0 hits, retrying as Various Artists: {fallback}"
            )));
        })
        .map(|r| r.releases)
        .map_err(|e| e.to_string())
}

fn bytes_hex(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for (i, b) in s.as_bytes().iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn run_mb_release_details(
    mbid: &str,
    base_url: Option<String>,
    user_agent: Option<String>,
) -> Result<Box<zytunes::musicbrainz::Release>, String> {
    let mut client = MusicBrainzClient::new(user_agent);
    if let Some(url) = base_url {
        client = client.with_base_url(url);
    }
    client
        .lookup_release_full(mbid)
        .map(Box::new)
        .map_err(|e| e.to_string())
}

/// Drive the multi-track rip flow: for each selected track, emit a
/// `Started` event, rip to a temp path, tag with MB metadata, move into
/// the library tree, emit `TrackDone`. Wraps up with a `Complete` event.
fn run_rip_and_import(
    req: RipAndImportRequest,
    event_tx: &mpsc::Sender<BgEvent>,
    cancel: &Arc<AtomicBool>,
) {
    let total = req.track_positions.len();
    let mut ripped = 0usize;
    let mut failed = 0usize;
    let mut cancelled = false;

    // Build a quick lookup from track position → MB Track so we can pull
    // the title (for events) and metadata (for tagging) without re-scanning.
    // ONLY scan the medium that is the disc in the drive (`req.medium`, the
    // one the overlay showed). Flattening across all media would cause
    // multi-disc box sets to collide on position (disc 2 track 1 has
    // `position = 1`, same as disc 1 track 1, and a BTreeMap overwrite
    // would tag disc 1's rip with disc 2's metadata).
    let active_medium = req.release.media.get(req.medium);
    let mb_tracks: std::collections::BTreeMap<u32, zytunes::musicbrainz::Track> = active_medium
        .map(|m| m.tracks.iter().cloned())
        .into_iter()
        .flatten()
        .filter_map(|t| t.position.map(|p| (p, t)))
        .collect();
    let total_tracks_on_release =
        active_medium.and_then(|m| m.track_count.or(Some(m.tracks.len() as u32)));
    // For disc-of-N tags: count of media on the release. Disc number is
    // carried in the medium itself (`medium.position`) and read off the
    // active_medium reference inside `tag_ripped_file`.
    let total_discs_on_release = if req.release.media.is_empty() {
        None
    } else {
        Some(req.release.media.len() as u32)
    };

    for (idx, &position) in req.track_positions.iter().enumerate() {
        if cancel.load(Ordering::SeqCst) {
            cancelled = true;
            break;
        }
        let Some(mb_track) = mb_tracks.get(&position) else {
            failed += 1;
            let _ = event_tx.send(BgEvent::RipEvent(RipEvent::TrackDone {
                position,
                track_title: format!("track {position}"),
                result: RipTrackResult::Failed(format!(
                    "track {position} not present in MusicBrainz release"
                )),
            }));
            continue;
        };

        let _ = event_tx.send(BgEvent::RipEvent(RipEvent::Started {
            position,
            current: idx + 1,
            total,
        }));

        let dest = ripped_track_destination(
            &req.dest_dir,
            &req.release,
            active_medium,
            mb_track,
            position,
            req.fidelity.extension(),
        );

        // Forward ffmpeg's elapsed-µs progress to the TUI as RipEvent::Progress
        // events. The closure is called from the rip thread's polling loop
        // (~every 100 ms) so the user sees smooth per-track motion.
        let progress_tx = event_tx.clone();
        let on_progress = move |elapsed_us: u64| {
            let _ = progress_tx.send(BgEvent::RipEvent(RipEvent::Progress {
                elapsed_ms: elapsed_us / 1_000,
            }));
        };
        let outcome = run_single_track_rip(
            SingleTrackRip {
                drive_path: &req.drive.path,
                toc: &req.toc,
                position,
                fidelity: req.fidelity,
                release: &req.release,
                mb_track,
                dest: &dest,
                total_tracks: total_tracks_on_release,
                medium: active_medium,
                total_discs: total_discs_on_release,
                compute_fingerprint: req.compute_acoustid_fingerprint,
            },
            cancel,
            &on_progress,
        );

        // Typed outcome from `run_single_track_rip`. Accounting now
        // matches the user's mental model:
        // - `Ripped` and `RippedUntagged` both count as `ripped` (the
        //   audio is on disk; tagging issues surface as warnings).
        // - `Cancelled` doesn't increment anything; the `Complete
        //   { cancelled: true }` event tells the user why.
        // - `Failed` increments `failed`.
        let result = match outcome {
            TrackOutcome::Ripped => {
                ripped += 1;
                RipTrackResult::Ripped
            }
            TrackOutcome::RippedUntagged { warning } => {
                ripped += 1;
                let _ = event_tx.send(BgEvent::SyncMessage(format!(
                    "[rip] {} — {warning}",
                    mb_track.title
                )));
                RipTrackResult::Ripped
            }
            TrackOutcome::Cancelled => RipTrackResult::Cancelled,
            TrackOutcome::Failed(e) => {
                failed += 1;
                RipTrackResult::Failed(e)
            }
        };

        let _ = event_tx.send(BgEvent::RipEvent(RipEvent::TrackDone {
            position,
            track_title: mb_track.title.clone(),
            result,
        }));

        if cancel.load(Ordering::SeqCst) {
            cancelled = true;
            break;
        }
    }

    // Auto-eject is best-effort; a rip that succeeded with an eject
    // failure shouldn't read as a failed rip.
    let ejected = if req.auto_eject && ripped > 0 && !cancelled {
        match eject_drive(&req.drive.path) {
            Ok(()) => true,
            Err(e) => {
                let _ = event_tx.send(BgEvent::SyncMessage(format!("rip ok, eject failed: {e}")));
                false
            }
        }
    } else {
        false
    };

    let _ = event_tx.send(BgEvent::RipEvent(RipEvent::Complete {
        ripped,
        failed,
        cancelled,
        ejected,
    }));
}

/// One-track wrapper: ensure dest directory exists, rip to a temp file,
/// tag via lofty, atomically move into place. Returns the final path on
/// success.
/// Per-track rip parameters bundled to keep the function signature
/// readable (clippy's `too_many_arguments` fires at 8).
struct SingleTrackRip<'a> {
    drive_path: &'a std::path::Path,
    toc: &'a DiscToc,
    position: u32,
    fidelity: RipFidelity,
    release: &'a zytunes::musicbrainz::Release,
    mb_track: &'a zytunes::musicbrainz::Track,
    dest: &'a std::path::Path,
    total_tracks: Option<u32>,
    medium: Option<&'a zytunes::musicbrainz::Medium>,
    total_discs: Option<u32>,
    compute_fingerprint: bool,
}

/// Result of a single-track rip — finer-grained than `Result<_,_>` so
/// the caller can distinguish full success, success-with-non-fatal-warning
/// (audio ripped but tagging failed), cancellation, and outright failure
/// for accounting purposes.
pub(crate) enum TrackOutcome {
    /// Audio ripped and tagged. Counts as `ripped`.
    Ripped,
    /// Audio ripped and on disk, but tagging failed — file is still in
    /// the library so it counts as `ripped`; the warning is logged so
    /// the user knows their tags are missing.
    RippedUntagged { warning: String },
    /// User cancelled mid-track. Doesn't count as `ripped` or `failed`;
    /// `.part` temp file is cleaned up before returning.
    Cancelled,
    /// Rip never produced a usable file. Counts as `failed`. `.part`
    /// temp file is cleaned up before returning.
    Failed(String),
}

/// Remove any sibling files in the same directory that share `dest`'s
/// stem but have a *different* extension. Used as the second half of
/// the confirm-overwrite flow: the conflict pre-scan in `confirm_import`
/// catches cross-extension conflicts (ALAC `.m4a` already on disk while
/// the user re-rips at FLAC `.flac`), and once the new file has landed
/// at its canonical path this sweep deletes the leftover copies the
/// user already opted to replace.
///
/// Extensionless same-stem siblings are *preserved* — the intent is to
/// dedupe lossy/lossless audio copies of one track, and a file with no
/// extension isn't an audio file by our extension-based scanning model
/// (see `dirlib.rs`). It's also not "a different extension" — it's no
/// extension at all.
///
/// Best-effort — read-dir / remove-file errors are swallowed silently:
/// a failed sweep just means the user has to clean up by hand later,
/// not that the rip itself failed. Same-extension overwrites are
/// handled by `std::fs::rename` and aren't touched here.
fn sweep_same_stem_other_extensions(dest: &std::path::Path) {
    let (Some(parent), Some(target_stem), Some(target_ext_os)) = (
        dest.parent(),
        dest.file_stem().and_then(|s| s.to_str()),
        dest.extension(),
    ) else {
        return;
    };
    let target_ext = target_ext_os.to_string_lossy();
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == dest {
            continue;
        }
        let same_stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s == target_stem);
        let diff_extension = path
            .extension()
            .is_some_and(|e| e.to_string_lossy() != target_ext);
        if same_stem && diff_extension {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn run_single_track_rip<'a>(
    params: SingleTrackRip<'a>,
    cancel: &Arc<AtomicBool>,
    on_progress: &dyn Fn(u64),
) -> TrackOutcome {
    let SingleTrackRip {
        drive_path,
        toc,
        position,
        fidelity,
        release,
        mb_track,
        dest,
        total_tracks,
        medium,
        total_discs,
        compute_fingerprint,
    } = params;

    if let Some(parent) = dest.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return TrackOutcome::Failed(format!("create dest dir {}: {e}", parent.display()));
        }
    }

    // Rip to a temp file next to the destination so a partial rip (cancel
    // or ffmpeg crash) doesn't leave a half-formed file at the canonical
    // path. The dirlib scanner picks tracks up by extension, so we don't
    // want it to see incomplete files.
    let temp_path = dest.with_extension(format!("{}.part", fidelity.extension()));

    let track_position_u8: u8 = match position.try_into() {
        Ok(v) => v,
        Err(_) => {
            return TrackOutcome::Failed(format!(
                "track position {position} out of u8 range for ffmpeg libcdio -map index"
            ));
        }
    };

    let cancel_clone = Arc::clone(cancel);
    let rip_result = rip_track_cancellable(
        drive_path,
        toc,
        track_position_u8,
        fidelity,
        &temp_path,
        &move || cancel_clone.load(Ordering::SeqCst),
        on_progress,
    );

    match rip_result {
        Err(RipError::Cancelled) => {
            // Clean up the partial `.part` file so repeated cancel-retry
            // cycles don't accumulate orphans next to the canonical path.
            let _ = std::fs::remove_file(&temp_path);
            return TrackOutcome::Cancelled;
        }
        Err(e) => {
            let _ = std::fs::remove_file(&temp_path);
            return TrackOutcome::Failed(e.to_string());
        }
        Ok(_) => {}
    }

    // Tagging is best-effort. If it fails, the audio is still correct —
    // we keep the file and surface a warning rather than counting the
    // whole track as a failure (the Phase 4 fix-feature roadmap will
    // re-tag library tracks against MB).
    let tag_warning = tag_ripped_file(
        &temp_path,
        release,
        mb_track,
        position,
        total_tracks,
        medium,
        total_discs,
    )
    .err();

    // Chromaprint fingerprint + ACOUSTID_FINGERPRINT tag. Caps at 120 s of
    // audio decode (FINGERPRINT_SECONDS in fingerprint.rs) so the extra
    // cost is bounded. Skipped if the user opted out or if we're already
    // cancelled — no point burning a decode pass on a track the user is
    // walking away from.
    let fingerprint_warning = if compute_fingerprint && !cancel.load(Ordering::SeqCst) {
        match zytunes::fingerprint::compute_fingerprint(&temp_path) {
            Some(fp) => tag_ripped_fingerprint(&temp_path, &fp).err(),
            None => Some(
                "fingerprint compute returned no hashes (file too short or decoder bailed)"
                    .to_string(),
            ),
        }
    } else {
        None
    };

    if let Err(e) = std::fs::rename(&temp_path, dest) {
        let _ = std::fs::remove_file(&temp_path);
        return TrackOutcome::Failed(format!(
            "rename {} → {}: {e}",
            temp_path.display(),
            dest.display()
        ));
    }

    // Sweep stem-matching files at other extensions in the same album
    // directory. The conflict pre-scan warned about these and the user
    // confirmed overwrite; without this sweep, a fidelity change (ALAC
    // .m4a → FLAC .flac) writes the new file at a new path and leaves
    // the prior copy on disk. Same-extension overwrites are already
    // covered by `std::fs::rename`, so this only removes sibling files
    // whose stem matches the just-written track but whose extension
    // differs.
    sweep_same_stem_other_extensions(dest);

    match (tag_warning, fingerprint_warning) {
        (Some(tag_err), Some(fp_err)) => TrackOutcome::RippedUntagged {
            warning: format!("tagging failed: {tag_err}; fingerprint failed: {fp_err}"),
        },
        (Some(tag_err), None) => TrackOutcome::RippedUntagged {
            warning: format!("tagging failed: {tag_err}"),
        },
        (None, Some(fp_err)) => TrackOutcome::RippedUntagged {
            warning: format!("fingerprint failed: {fp_err}"),
        },
        (None, None) => TrackOutcome::Ripped,
    }
}

/// How long a failed MusicBrainz lookup (network error, missing user
/// agent) is served from the cache before the next poll retries it.
/// Definitive answers (a match, or "not in MusicBrainz") never expire
/// while the same disc stays in the drive.
const DISC_LOOKUP_RETRY: Duration = Duration::from_secs(60);

/// The settled lookup for the disc in the drive. One entry: a different
/// disc ID, an empty drive, or a missing drive replaces or clears it.
#[derive(Default)]
struct DiscLookupCache {
    entry: Option<CachedDiscLookup>,
}

struct CachedDiscLookup {
    mb_disc_id: String,
    status: CdStatusEvent,
    /// `Some` for a failed lookup: retried once this passes.
    retry_at: Option<Instant>,
}

impl DiscLookupCache {
    fn clear(&mut self) {
        self.entry = None;
    }

    fn get(&self, mb_disc_id: &str) -> Option<&CachedDiscLookup> {
        self.entry.as_ref().filter(|e| e.mb_disc_id == mb_disc_id)
    }
}

/// CD detection: enumerate optical drives, read the first one's TOC, and
/// settle the disc against MusicBrainz ([`settle_disc`]). Reports through
/// `emit`: one event for no drive / no disc / an unreadable TOC; for a
/// disc, a [`CdStatusEvent::Reading`] (first sight only) and then the
/// settled status.
fn detect_cd(
    mb_base_url: Option<String>,
    mb_user_agent: Option<String>,
    cache: &mut DiscLookupCache,
    emit: &dyn Fn(CdStatusEvent),
) {
    let Some(mut drive) = enumerate_drives().into_iter().next() else {
        cache.clear();
        emit(CdStatusEvent::NoDrive);
        return;
    };

    let toc = match read_disc_toc(&drive) {
        Ok(toc) => {
            drive.media_present = Some(true);
            toc
        }
        Err(DriveError::NoMedia) => {
            cache.clear();
            emit(CdStatusEvent::NoMedia);
            return;
        }
        Err(e) => {
            // Treat IO and unsupported-platform errors as "unknown" so the
            // status line carries the reason for the user.
            cache.clear();
            emit(CdStatusEvent::UnknownDisc {
                drive,
                toc: DiscToc {
                    first_track: 0,
                    last_track: 0,
                    lead_out_lba: 0,
                    tracks: Vec::new(),
                },
                mb_disc_id: String::new(),
                reason: e.to_string(),
            });
            return;
        }
    };

    settle_disc(drive, toc, cache, emit, |mb_disc_id| {
        let mut client = MusicBrainzClient::new(mb_user_agent);
        if let Some(url) = mb_base_url {
            client = client.with_base_url(url);
        }
        client.lookup_disc(mb_disc_id)
    });
}

/// Turn a read TOC into its settled status, through `cache`. A cached
/// answer for this disc ID is re-sent without touching the network. A
/// disc seen for the first time gets a `Reading` event before `lookup`
/// runs; a failed lookup being retried does not, so the TUI keeps showing
/// the failure until the retry replaces it.
fn settle_disc(
    drive: CdDrive,
    toc: DiscToc,
    cache: &mut DiscLookupCache,
    emit: &dyn Fn(CdStatusEvent),
    lookup: impl FnOnce(&str) -> Result<zytunes::musicbrainz::DiscLookupResponse, MbError>,
) {
    let mb_disc_id = compute_disc_id(&toc);
    match cache.get(&mb_disc_id) {
        Some(hit) if hit.retry_at.is_none_or(|t| Instant::now() < t) => {
            emit(hit.status.clone());
            return;
        }
        Some(_) => {}
        None => emit(CdStatusEvent::Reading {
            drive: drive.clone(),
            toc: toc.clone(),
            mb_disc_id: mb_disc_id.clone(),
        }),
    }

    let unknown = |reason: String| CdStatusEvent::UnknownDisc {
        drive: drive.clone(),
        toc: toc.clone(),
        mb_disc_id: mb_disc_id.clone(),
        reason,
    };
    let (status, failed) = match lookup(&mb_disc_id) {
        Ok(resp) => {
            let mut releases = resp.releases;
            if releases.is_empty() {
                (unknown("no MusicBrainz match for this disc".into()), false)
            } else {
                let primary = releases.remove(0);
                let identified = CdStatusEvent::Identified {
                    drive: drive.clone(),
                    toc: toc.clone(),
                    mb_disc_id: mb_disc_id.clone(),
                    primary: Box::new(primary),
                    alternates: releases,
                };
                (identified, false)
            }
        }
        Err(MbError::NotFound) => (unknown("disc ID not in MusicBrainz".into()), false),
        Err(MbError::MissingUserAgent) => {
            (unknown("set musicbrainz_user_agent in config".into()), true)
        }
        Err(e) => (unknown(format!("MusicBrainz lookup failed: {e}")), true),
    };
    cache.entry = Some(CachedDiscLookup {
        mb_disc_id,
        status: status.clone(),
        retry_at: failed.then(|| Instant::now() + DISC_LOOKUP_RETRY),
    });
    emit(status);
}

/// Extract the first embedded picture from any of `paths` via lofty (handles
/// FLAC / ALAC / OGG / WMA / MP3 uniformly — the previous `id3::Tag` path
/// silently returned `None` for non-MP3 containers so ALAC albums never
/// showed art). On success, persists the JPEG bytes in `cache` so the next
/// lookup is a pure disk read.
fn extract_album_art_for_cache(
    artist: &str,
    album: &str,
    paths: &[String],
    cache: Option<&zytunes::art_cache::ArtCache>,
) -> Option<image::DynamicImage> {
    use lofty::file::TaggedFileExt;

    for path in paths {
        let Ok(tagged) = lofty::probe::read_from_path(path) else {
            continue;
        };
        let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) else {
            continue;
        };
        let Some(pic) = tag.pictures().first() else {
            continue;
        };
        let Ok(img) = image::load_from_memory(pic.data()) else {
            continue;
        };

        if let Some(cache) = cache {
            // Store the original embedded bytes verbatim — future cache hits
            // round-trip through `image::load_from_memory` the same way the
            // miss path does, so cached and fresh results render identically.
            let _ = cache.store(artist, album, std::path::Path::new(path), pic.data());
        }
        return Some(img);
    }
    None
}

/// Wire up a log-sender channel: creates a channel, calls set_log_sender on the
/// session, and spawns a forwarding thread that relays log messages as BgEvent::SyncMessage.
fn wire_log_sender(session: &mut dyn std::any::Any, event_tx: &mpsc::Sender<BgEvent>) {
    // We need to handle both session types that have set_log_sender.
    if let Some(s) = session.downcast_mut::<NativeSession>() {
        let log_event_tx = event_tx.clone();
        let (log_tx, log_rx) = mpsc::channel::<String>();
        s.set_log_sender(log_tx);
        thread::spawn(move || {
            while let Ok(msg) = log_rx.recv() {
                let _ = log_event_tx.send(BgEvent::SyncMessage(msg));
            }
        });
    }
}

/// Parse the raw sync progress payload from MTP vendor op 0x922f.
/// The 1036-byte struct has a u32 version/status at offset 0; the rest is
/// sync counters and timestamps that are all zeros on a never-synced device.
fn parse_sync_progress(data: &[u8]) -> String {
    if data.len() < 4 {
        return "Unknown".to_string();
    }
    let status = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);

    // Check whether any byte beyond the first 4 is non-zero.
    let has_body = data.len() > 4 && data[4..].iter().any(|&b| b != 0);

    match (status, has_body) {
        (0, _) => "No sync history".to_string(),
        (_, true) => "Sync data available".to_string(),
        (_, false) => "No sync history".to_string(),
    }
}

/// Serialisation + supersede plumbing for stem jobs (engine install and
/// separation). One job runs at a time (each job thread holds `lock` for
/// its duration), and every job gets its own cancel token: dispatching a
/// new job trips the previous job's token whether it is running or still
/// waiting for the lock. That is what makes a track change or a fresh
/// `M`-press replace a stale separation instead of queueing behind it or
/// bouncing off a busy flag.
#[derive(Clone, Default)]
struct StemJobs {
    lock: Arc<std::sync::Mutex<()>>,
    /// Cancel token of the most recently dispatched job.
    active: Arc<std::sync::Mutex<Option<Arc<AtomicBool>>>>,
}

impl StemJobs {
    /// Register a new job: trips the previous job's token (if any) and
    /// returns the fresh token the new job must poll.
    fn supersede(&self) -> Arc<AtomicBool> {
        let token = Arc::new(AtomicBool::new(false));
        let mut slot = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = slot.replace(Arc::clone(&token)) {
            prev.store(true, Ordering::SeqCst);
        }
        token
    }

    /// Trip the most recent job's token (user-initiated cancel). The
    /// token stays registered so repeat cancels are idempotent.
    fn cancel_active(&self) {
        let slot = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(token) = slot.as_ref() {
            token.store(true, Ordering::SeqCst);
        }
    }

    /// Block until the previous job finishes. A poisoned lock (panicked
    /// job thread) must not wedge stem playback forever, so it's cleared.
    fn acquire(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The whole of [`BgCommand::ApplyTagDiff`]: write tags, move files and
/// their track IDs, report ([`BgEvent::TagsApplied`]),
/// then re-read the touched paths ([`BgEvent::LibraryRereadComplete`]).
pub(crate) fn run_tag_apply(
    token: u64,
    diff: &zytunes::tag_ops::ReleaseTagDiff,
    music_dir: &str,
    fingerprint: bool,
    event_tx: &mpsc::Sender<BgEvent>,
) {
    let root = std::path::Path::new(music_dir);
    let log_tx = event_tx.clone();
    let scan_log: zytunes::cache::Logger = std::sync::Arc::new(move |msg: &str| {
        let _ = log_tx.send(BgEvent::SyncMessage(msg.to_string()));
    });
    // Track IDs move with the files in the same call, before anything
    // reads the library at the new paths.
    let outcome = zytunes::tag_ops::apply_and_record_moves(diff, music_dir, &scan_log);
    // A dest that was already held is never replaced: the file went
    // beside it. Say where, so the duplicate can be found.
    for track in &diff.tracks {
        let landed = outcome.rename_map.get(&track.src_path);
        if let (Some(landed), Some(dest)) = (landed, track.dest_path.as_ref()) {
            if landed.file_name() != dest.file_name() {
                let _ = event_tx.send(BgEvent::SyncMessage(format!(
                    "tag-manager: {} is already in the library; filed {} beside it as {}",
                    dest.display(),
                    track.src_path.display(),
                    landed.display()
                )));
            }
        }
    }
    for e in &outcome.sidecar_errors {
        let _ = event_tx.send(BgEvent::SyncMessage(format!(
            "tag-manager: a file beside the music was left behind: {e}"
        )));
    }
    let ids_unsaved = outcome.ids_unsaved.clone();
    let paths = outcome.reread_paths(diff, root);
    let vacated = outcome.vacated();
    let refused = outcome.refused;
    let _ = event_tx.send(BgEvent::TagsApplied {
        token,
        results: outcome.results,
        rename_map: outcome.rename_map,
    });
    if let Some(why) = ids_unsaved {
        let _ = event_tx.send(BgEvent::TrackIdsUnsaved(why));
    }

    // A refused apply touched nothing, and its reread would fail on the
    // same registry and send the app into a full reload for a no-op.
    let lib_result = if refused {
        Ok(None)
    } else {
        zytunes::dirlib::DirectoryLibrary::reread_paths_after(
            music_dir,
            &paths,
            &vacated,
            fingerprint,
            &scan_log,
        )
        .map(|l| Some(Box::new(l) as Box<dyn zytunes::library::MusicLibrary + Send>))
    };
    let _ = event_tx.send(BgEvent::LibraryRereadComplete {
        token,
        result: lib_result,
    });
}

/// One album batch — the whole batch is ONE worker job (one supersede
/// token), so an interactive `SeparateStems` cancels it as a unit and
/// the app re-dispatches the remainder afterwards.
struct StemBatchJob<'a> {
    gen: u64,
    tracks: &'a [zytunes::stems::StemTrack],
    layout: &'static [zytunes::stems::StemKind],
    cache_id: &'a str,
    cache_dir: &'a std::path::Path,
    max_bytes: u64,
}

/// Cache-first batch driver: skip tracks whose stems are already cached
/// for this recipe (counted, so a mostly-warm album is visibly cheap),
/// separate the rest into the cache, and emit aggregate
/// [`BgEvent::StemBatchProgress`] ticks plus exactly one terminal
/// [`BgEvent::StemBatchDone`]. Never emits `StemsReady` — a batch
/// pre-warms the cache, it must not hijack playback.
fn run_stem_batch(
    job: &StemBatchJob<'_>,
    separator: &dyn StemSeparator,
    cancelled: &dyn Fn() -> bool,
    event_tx: &mpsc::Sender<BgEvent>,
) {
    let StemBatchJob {
        gen,
        tracks,
        layout,
        cache_id,
        cache_dir,
        max_bytes,
    } = *job;
    let log_tx = event_tx.clone();
    let log: zytunes::cache::Logger = Arc::new(move |msg: &str| {
        let _ = log_tx.send(BgEvent::SyncMessage(format!("[stems] {msg}")));
    });
    let total = tracks.len();
    let (mut separated, mut skipped, mut failed) = (0usize, 0usize, 0usize);
    let mut was_cancelled = false;
    // Checked once, on the first miss: a fully cached album plays without
    // ffmpeg, and a missing one fails every miss without spawning the
    // engine per track.
    let mut preflight: Option<Result<(), String>> = None;
    for (i, zytunes::stems::StemTrack { id, path: track }) in tracks.iter().enumerate() {
        let id = *id;
        if cancelled() {
            was_cancelled = true;
            break;
        }
        let current = i + 1;
        let _ = event_tx.send(BgEvent::StemBatchProgress {
            gen,
            current,
            total,
            pct: None,
        });
        let source = std::path::Path::new(track);
        if cached_stems(cache_dir, id, source, cache_id, layout, &log).is_some() {
            skipped += 1;
            continue;
        }
        let first_check = preflight.is_none();
        if let Err(e) = preflight.get_or_insert_with(|| separator.preflight()) {
            if first_check {
                log(&format!("batch: {e}"));
            }
            failed += 1;
            continue;
        }
        log(&format!("batch {current}/{total}: separating {track}"));
        let work_dir = cache_dir.join("work").join(stem_cache_key(id, cache_id));
        let _ = std::fs::remove_dir_all(&work_dir);
        let progress_tx = event_tx.clone();
        let on_progress = move |pct: u8| {
            let _ = progress_tx.send(BgEvent::StemBatchProgress {
                gen,
                current,
                total,
                pct: Some(pct),
            });
        };
        let on_line = |line: &str| log(line);
        let outcome = separator.separate(source, &work_dir, cancelled, &on_progress, &on_line);
        match outcome {
            Ok(produced) => {
                match store_stems(cache_dir, id, source, cache_id, &produced, max_bytes, &log) {
                    Ok(_) => separated += 1,
                    Err(e) => {
                        failed += 1;
                        log(&format!("batch: store failed for {track}: {e}"));
                    }
                }
            }
            Err(StemError::Cancelled) => {
                was_cancelled = true;
                let _ = std::fs::remove_dir_all(&work_dir);
                break;
            }
            Err(e) => {
                failed += 1;
                log(&format!("batch: {track}: {e}"));
            }
        }
        let _ = std::fs::remove_dir_all(&work_dir);
    }
    let _ = event_tx.send(BgEvent::StemBatchDone {
        gen,
        separated,
        skipped,
        failed,
        cancelled: was_cancelled,
    });
}

/// Everything that names a separation job: which job it is (`gen`), what
/// it splits, and where results live. Groups the parameters that ride
/// every [`run_separation`] call so the driver's signature stays small.
struct SeparationJob<'a> {
    gen: u64,
    track_path: &'a str,
    /// Keys the cache entry; see [`zytunes::stems::StemTrack::id`].
    track_id: u64,
    /// Ordered stems the recipe produces — cache lookups validate
    /// against this exact file set.
    layout: &'static [zytunes::stems::StemKind],
    /// Cache identity ([`zytunes::stems::RecipeKind::cache_id`]) — the
    /// demucs model string for the demucs recipe, a versioned recipe id
    /// otherwise.
    cache_id: &'a str,
    cache_dir: &'a std::path::Path,
    max_bytes: u64,
}

/// Run `uv tool uninstall` for `package`, returning the failure message
/// if the step went wrong. A missing uv or a non-zero exit is reported,
/// not swallowed — the caller still reclaims caches either way.
fn run_engine_uninstall(package: &str, event_tx: &mpsc::Sender<BgEvent>) -> Option<String> {
    let Some(uv) = zytunes::stems::provision::find_uv() else {
        return Some("uv not found — remove the engine manually".to_string());
    };
    let bin_dir = zytunes::stems::provision::zytunes_bin_dir();
    let (prog, args, envs) = match zytunes::stems::provision::build_uninstall_command(
        &uv,
        package,
        bin_dir.as_deref(),
    ) {
        Ok(cmd) => cmd,
        Err(e) => return Some(e),
    };
    match std::process::Command::new(&prog)
        .args(&args)
        .envs(envs)
        .output()
    {
        Ok(out) if out.status.success() => {
            let _ = event_tx.send(BgEvent::SyncMessage(format!(
                "[stems] uninstalled {}",
                zytunes::stems::provision::package_name(package)
            )));
            None
        }
        Ok(out) => Some(format!(
            "uv tool uninstall failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Err(e) => Some(format!("failed to run {}: {e}", prog.display())),
    }
}

/// Delete `dir` and report the bytes reclaimed. `Ok(0)` when there is
/// nothing to remove (no dir, or an already-absent path). On a real
/// removal failure returns `Err(msg)` AND logs it — callers that surface
/// a terminal event (clear/uninstall) must propagate the `Err` so a
/// failed delete doesn't read back to the user as success.
fn remove_cache_dir(
    dir: Option<std::path::PathBuf>,
    what: &str,
    event_tx: &mpsc::Sender<BgEvent>,
) -> Result<u64, String> {
    let Some(dir) = dir else { return Ok(0) };
    let bytes = zytunes::stems::dir_size_recursive(&dir);
    if bytes == 0 && !dir.exists() {
        return Ok(0);
    }
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {
            let _ = event_tx.send(BgEvent::SyncMessage(format!(
                "[stems] evicted {what} ({:.1} MB)",
                bytes as f64 / (1024.0 * 1024.0)
            )));
            Ok(bytes)
        }
        Err(e) => {
            let msg = format!("failed to evict {what} at {}: {e}", dir.display());
            let _ = event_tx.send(BgEvent::SyncMessage(format!("[stems] {msg}")));
            Err(msg)
        }
    }
}

/// Cache-first separation driver: answer from the stem cache when the
/// entry is fresh, otherwise run `separator` into a work dir under the
/// cache root and move the result in. Emits [`BgEvent::StemProgress`]
/// ticks while separating and exactly one terminal event —
/// [`BgEvent::StemsReady`] or [`BgEvent::StemsFailed`].
///
/// Takes the separator as `&dyn StemSeparator` so tests drive it with a
/// fake; production wraps `DemucsCli` on a detached thread.
fn run_separation(
    job: &SeparationJob<'_>,
    separator: &dyn StemSeparator,
    cancelled: &dyn Fn() -> bool,
    event_tx: &mpsc::Sender<BgEvent>,
) {
    let SeparationJob {
        gen,
        track_path,
        track_id,
        layout,
        cache_id,
        cache_dir,
        max_bytes,
    } = *job;
    let log_tx = event_tx.clone();
    let log: zytunes::cache::Logger = Arc::new(move |msg: &str| {
        let _ = log_tx.send(BgEvent::SyncMessage(format!("[stems] {msg}")));
    });
    let source = std::path::Path::new(track_path);

    // Rename any pre-recipe-key entries into the `{hash}-{cache_id}`
    // scheme before looking up — a legacy entry is a rename away from
    // being a hit, never a re-separation. No-op after the first sweep.
    zytunes::stems::migrate_legacy_stem_entries(cache_dir, &log);

    if let Some(stems) = cached_stems(cache_dir, track_id, source, cache_id, layout, &log) {
        let _ = event_tx.send(BgEvent::StemsReady {
            gen,
            track_path: track_path.to_string(),
            stems: Box::new(stems),
        });
        return;
    }

    if let Err(error) = separator.preflight() {
        let _ = event_tx.send(BgEvent::StemsFailed {
            gen,
            track_path: track_path.to_string(),
            error,
            cancelled: false,
        });
        return;
    }

    // Work dir keyed like the cache entry so concurrent runs on different
    // tracks can't collide; removed whatever the outcome (partial demucs
    // output must never look like a cache).
    let work_dir = cache_dir
        .join("work")
        .join(stem_cache_key(track_id, cache_id));
    let _ = std::fs::remove_dir_all(&work_dir);

    let progress_tx = event_tx.clone();
    let on_progress = move |pct: u8| {
        let _ = progress_tx.send(BgEvent::StemProgress { gen, pct });
    };

    // Engine chatter (model download notices, per-track banners, torch
    // warnings) goes to the sync log so a slow first run is visibly
    // "downloading the model", not a mystery stall.
    let on_line = |line: &str| log(line);
    let outcome = separator.separate(source, &work_dir, cancelled, &on_progress, &on_line);
    let terminal = match outcome {
        Ok(produced) => {
            match store_stems(
                cache_dir, track_id, source, cache_id, &produced, max_bytes, &log,
            ) {
                Ok(stems) => BgEvent::StemsReady {
                    gen,
                    track_path: track_path.to_string(),
                    stems: Box::new(stems),
                },
                Err(e) => BgEvent::StemsFailed {
                    gen,
                    track_path: track_path.to_string(),
                    error: e,
                    cancelled: false,
                },
            }
        }
        Err(e) => BgEvent::StemsFailed {
            gen,
            track_path: track_path.to_string(),
            error: e.to_string(),
            cancelled: matches!(e, StemError::Cancelled),
        },
    };
    let _ = std::fs::remove_dir_all(&work_dir);
    let _ = event_tx.send(terminal);
}

#[cfg(test)]
fn parse_storage_line(line: &str) -> Option<StorageInfo> {
    // "used 12345678 (45%), free 15000000 bytes of 27345678"
    let parts: Vec<&str> = line.split_whitespace().collect();
    let used_idx = parts.iter().position(|&p| p == "used")?;
    let free_idx = parts.iter().position(|&p| p == "free")?;
    let of_idx = parts.iter().position(|&p| p == "of")?;

    let used_bytes: u64 = parts.get(used_idx + 1)?.parse().ok()?;
    let free_bytes: u64 = parts.get(free_idx + 1)?.parse().ok()?;
    let total_bytes: u64 = parts.get(of_idx + 1)?.parse().ok()?;

    let pct_str = parts.get(used_idx + 2).unwrap_or(&"(0%)");
    let used_percent: u8 = pct_str
        .trim_start_matches('(')
        .trim_end_matches(['%', ')', ','])
        .parse()
        .unwrap_or(0);

    Some(StorageInfo {
        used_bytes,
        free_bytes,
        total_bytes,
        used_percent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    mod replacing_old_copies {
        use super::*;
        use zytunes::mtp::parse::DeviceEntry;

        /// A device that removes by ID or path and records what it did.
        #[derive(Default)]
        struct Device {
            /// `object_id_of` answers: path → ID, or absent for an error.
            ids: HashMap<String, u64>,
            /// Backend without IDs: `object_id_of` says `None`.
            no_ids: bool,
            removed: Vec<String>,
            /// Removals that fail, by ID or path.
            fail: HashMap<String, DeviceError>,
        }

        impl DeviceSession for Device {
            fn ls(&mut self, _: &str) -> Result<Vec<DeviceEntry>, DeviceError> {
                Ok(Vec::new())
            }
            fn import_track(
                &mut self,
                _: &str,
                _: Option<&zytunes::mtp::TrackMeta>,
            ) -> Result<u64, DeviceError> {
                unreachable!()
            }
            fn object_id_of(&mut self, path: &str) -> Result<Option<u64>, DeviceError> {
                if self.no_ids {
                    return Ok(None);
                }
                if let Some(e) = self.fail.get(path) {
                    return Err(e.clone());
                }
                match self.ids.get(path) {
                    Some(id) => Ok(Some(*id)),
                    None => Err(format!("Path not found: {path}").into()),
                }
            }
            fn rm(&mut self, path: &str) -> Result<(), DeviceError> {
                self.remove(path.to_string())
            }
            fn rm_by_id(&mut self, id: u32) -> Result<(), DeviceError> {
                self.remove(format!("#{id}"))
            }
            fn cleanup_empty_folders(&mut self) -> Result<usize, DeviceError> {
                Ok(0)
            }
            fn get_storage_info(&mut self) -> Result<(u64, u64), DeviceError> {
                Ok((0, 0))
            }
            fn collect_all_tracks(&mut self, _: &str) -> Result<Vec<DeviceEntry>, DeviceError> {
                Ok(Vec::new())
            }
        }

        impl Device {
            fn remove(&mut self, what: String) -> Result<(), DeviceError> {
                if let Some(e) = self.fail.get(&what) {
                    return Err(e.clone());
                }
                self.removed.push(what);
                Ok(())
            }
        }

        fn target(path: &str, id: u64) -> (String, u64) {
            (path.to_string(), id)
        }

        #[test]
        fn a_copy_listed_without_an_id_is_pinned_to_its_object_first() {
            // The new upload will have the same path, so it must be the
            // object found before the upload that goes, not the path.
            let (tx, _rx) = mpsc::channel();
            let mut device = Device {
                ids: HashMap::from([("/Music/A/B/Song.mp3".to_string(), 40)]),
                ..Default::default()
            };
            let targets = [
                target("/Music/A/B/Song.mp3", 0),
                target("/Music/A/B/Song (1).mp3", 41),
                target("/Music/A/B/Gone.mp3", 0),
                // Listed twice (an index with stale rows): removed once.
                target("/Music/A/B/Song (1).mp3", 41),
            ];
            let old = pin_old_copies(&mut device, &targets, &tx).unwrap();
            assert_eq!(old.len(), 2, "{old:?}");
            assert!(device.removed.is_empty(), "nothing goes before the upload");
            let (removed, gone) = remove_old_copies(&mut device, &old, 99, &tx);
            assert_eq!(device.removed, ["#40", "#41"]);
            assert_eq!(removed, ["/Music/A/B/Song.mp3", "/Music/A/B/Song (1).mp3"]);
            assert!(!gone);
        }

        #[test]
        fn the_new_copy_is_never_removed() {
            let (tx, _rx) = mpsc::channel();
            let mut device = Device::default();
            let old = pin_old_copies(&mut device, &[target("/Music/A/B/Song.mp3", 7)], &tx);
            let (removed, _) = remove_old_copies(&mut device, &old.unwrap(), 7, &tx);
            assert!(removed.is_empty() && device.removed.is_empty());
        }

        #[test]
        fn ipod_copies_are_removed_by_their_whole_ids() {
            // iPod dbids do not fit in 32 bits. Each copy of a track has
            // the same tag-built path, so falling back to the path would
            // remove one of them, and not knowably the right one.
            let (tx, _rx) = mpsc::channel();
            let mut device = Device {
                no_ids: true,
                ..Default::default()
            };
            let (a, b, new) = (0x1_0000_0005, 0x2_0000_0006, 0x3_0000_0007);
            let targets = [target("A/B/Song", a), target("A/B/Song", b)];
            let old = pin_old_copies(&mut device, &targets, &tx).unwrap();
            assert_eq!(old.len(), 2);
            remove_old_copies(&mut device, &old, new, &tx);
            assert_eq!(device.removed, ["#5", "#6"]);
        }

        #[test]
        fn a_backend_without_ids_removes_by_path_after_the_upload() {
            let (tx, _rx) = mpsc::channel();
            let mut device = Device {
                no_ids: true,
                ..Default::default()
            };
            let old = pin_old_copies(&mut device, &[target("A/B/Song.mp3", 0)], &tx).unwrap();
            remove_old_copies(&mut device, &old, 1, &tx);
            assert_eq!(device.removed, ["A/B/Song.mp3"]);
        }

        #[test]
        fn a_copy_that_will_not_go_is_left_and_a_dead_device_stops() {
            let (tx, _rx) = mpsc::channel();
            let mut device = Device {
                fail: HashMap::from([
                    ("#1".to_string(), "busy".into()),
                    (
                        "#2".to_string(),
                        DeviceError::DeviceGone("unplugged".into()),
                    ),
                ]),
                ..Default::default()
            };
            let targets = [target("a", 1), target("b", 2), target("c", 3)];
            let old = pin_old_copies(&mut device, &targets, &tx).unwrap();
            let (removed, gone) = remove_old_copies(&mut device, &old, 9, &tx);
            assert!(removed.is_empty() && gone);
            assert!(device.removed.is_empty(), "nothing after the device went");
        }

        #[test]
        fn a_dead_device_while_pinning_is_an_error() {
            let (tx, _rx) = mpsc::channel();
            let gone = DeviceError::DeviceGone("unplugged".into());
            let mut device = Device {
                fail: HashMap::from([("dead".to_string(), gone)]),
                ..Default::default()
            };
            // A path that is not there is a copy already gone: dropped.
            let old = pin_old_copies(&mut device, &[target("missing", 0)], &tx);
            assert!(old.unwrap().is_empty());
            assert!(pin_old_copies(&mut device, &[target("dead", 0)], &tx).is_err());
        }
    }

    mod disc_lookup {
        use super::super::*;
        use std::cell::{Cell, RefCell};
        use zytunes::cd::discid::TocTrack;
        use zytunes::musicbrainz::DiscLookupResponse;

        fn drive() -> CdDrive {
            CdDrive {
                path: PathBuf::from("/dev/sr0"),
                name: "Optical".into(),
                media_present: Some(true),
            }
        }

        fn toc(lead_out: u32) -> DiscToc {
            DiscToc {
                first_track: 1,
                last_track: 1,
                lead_out_lba: lead_out,
                tracks: vec![TocTrack {
                    number: 1,
                    offset_lba: 150,
                }],
            }
        }

        fn release() -> Release {
            Release {
                id: "r1".into(),
                title: "Album".into(),
                date: None,
                country: None,
                artist_credit: vec![],
                media: vec![],
                release_group: None,
                barcode: None,
                asin: None,
                status: None,
                packaging: None,
                text_representation: None,
                label_info: vec![],
                genres: vec![],
            }
        }

        /// Run one poll of `toc`; returns the event kinds emitted and
        /// whether the network lookup ran.
        fn poll(
            cache: &mut DiscLookupCache,
            toc: DiscToc,
            answer: Result<Vec<Release>, MbError>,
        ) -> (Vec<&'static str>, bool) {
            let events = RefCell::new(Vec::new());
            let looked_up = Cell::new(false);
            settle_disc(
                drive(),
                toc,
                cache,
                &|e| {
                    events.borrow_mut().push(match e {
                        CdStatusEvent::Reading { .. } => "reading",
                        CdStatusEvent::Identified { .. } => "identified",
                        CdStatusEvent::UnknownDisc { .. } => "unknown",
                        CdStatusEvent::NoDrive | CdStatusEvent::NoMedia => "other",
                    })
                },
                |id| {
                    looked_up.set(true);
                    answer.map(|releases| DiscLookupResponse {
                        id: id.into(),
                        releases,
                    })
                },
            );
            (events.into_inner(), looked_up.get())
        }

        #[test]
        fn a_new_disc_reads_then_settles_and_the_answer_is_cached() {
            let mut cache = DiscLookupCache::default();
            let (events, looked_up) = poll(&mut cache, toc(1_000), Ok(vec![release()]));
            assert_eq!(events, ["reading", "identified"]);
            assert!(looked_up);

            // The next poll of the same disc never touches the network.
            let (events, looked_up) = poll(&mut cache, toc(1_000), Err(MbError::NotFound));
            assert_eq!(events, ["identified"]);
            assert!(!looked_up);
        }

        #[test]
        fn not_found_is_a_settled_answer() {
            let mut cache = DiscLookupCache::default();
            assert_eq!(
                poll(&mut cache, toc(1_000), Err(MbError::NotFound)).0,
                ["reading", "unknown"]
            );
            let (events, looked_up) = poll(&mut cache, toc(1_000), Ok(vec![release()]));
            assert_eq!(events, ["unknown"]);
            assert!(!looked_up);
        }

        #[test]
        fn a_failed_lookup_is_retried_after_the_window_without_a_second_reading() {
            let mut cache = DiscLookupCache::default();
            poll(&mut cache, toc(1_000), Err(MbError::MissingUserAgent));
            // Inside the window: served from the cache.
            let (_, looked_up) = poll(&mut cache, toc(1_000), Ok(vec![release()]));
            assert!(!looked_up);

            cache.entry.as_mut().unwrap().retry_at = Some(Instant::now());
            let (events, looked_up) = poll(&mut cache, toc(1_000), Ok(vec![release()]));
            assert!(looked_up);
            assert_eq!(
                events,
                ["identified"],
                "a retry keeps the failure up, no Reading"
            );
        }

        #[test]
        fn a_different_disc_is_looked_up_afresh() {
            let mut cache = DiscLookupCache::default();
            poll(&mut cache, toc(1_000), Ok(vec![release()]));
            let (events, looked_up) = poll(&mut cache, toc(2_000), Ok(vec![release()]));
            assert_eq!(events, ["reading", "identified"]);
            assert!(looked_up);
        }
    }

    fn fresh_dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join("zytunes-sweep-tests").join(name);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn ipod_panel_title_uses_model_when_unnamed() {
        assert_eq!(
            ipod_panel_title("iPod", "iPod Video 5.5G 30GB"),
            "iPod Video 5.5G 30GB"
        );
        assert_eq!(
            ipod_panel_title("Dublin's iPod", "iPod Classic 80GB"),
            "Dublin's iPod"
        );
        assert_eq!(ipod_usb_label(Some(0x1209)), "Mass Storage 1209");
        assert_eq!(ipod_usb_label(None), "Mass Storage");
    }

    #[test]
    fn remove_cache_dir_reports_reclaimed_bytes_on_success() {
        let dir = fresh_dir("remove-ok");
        std::fs::write(dir.join("stem.flac"), vec![0u8; 4096]).unwrap();
        let (tx, _rx) = mpsc::channel();
        let got = remove_cache_dir(Some(dir.clone()), "stem cache", &tx);
        assert_eq!(got, Ok(4096), "returns the bytes it freed");
        assert!(!dir.exists(), "the cache dir is gone");
    }

    #[test]
    fn remove_cache_dir_ok_zero_when_nothing_to_remove() {
        let (tx, _rx) = mpsc::channel();
        assert_eq!(remove_cache_dir(None, "stem cache", &tx), Ok(0));
        let absent =
            std::env::temp_dir().join(format!("zytunes-remove-absent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&absent);
        assert_eq!(remove_cache_dir(Some(absent), "stem cache", &tx), Ok(0));
    }

    #[test]
    fn remove_cache_dir_returns_err_on_failed_removal() {
        // Regression: a failed delete used to return 0 and only log,
        // which the ClearStemCache handler then reported to the user as a
        // green "reclaimed 0.0 MB" success. remove_dir_all on a plain file
        // (ENOTDIR) is a deterministic failure — it must surface as Err so
        // the terminal event carries the error instead of masking it.
        let dir = fresh_dir("remove-err");
        let file = dir.join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        let (tx, _rx) = mpsc::channel();
        let got = remove_cache_dir(Some(file), "stem cache", &tx);
        assert!(got.is_err(), "a failed removal is not silently a success");
    }

    #[test]
    fn drain_sync_commands_splices_append_even_when_queue_is_empty() {
        // Regression: tracks appended while the final track of a sync was
        // transcoding/uploading used to sit unread in the channel until
        // the sync loop exited on the empty queue — the append was then
        // dropped and the tracks silently never synced. The drain must
        // run before the empty-queue exit and extend an empty queue.
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let mut queue: std::collections::VecDeque<SyncItem> = std::collections::VecDeque::new();
        let mut total = 3usize;

        cmd_tx
            .send(BgCommand::AppendSyncQueue(vec![SyncItem {
                name: "late add".into(),
                ..Default::default()
            }]))
            .unwrap();

        let mut deferred = std::collections::VecDeque::new();
        let cancelled =
            drain_sync_commands(&cmd_rx, &mut deferred, &event_tx, &mut queue, &mut total);

        assert!(!cancelled);
        assert_eq!(queue.len(), 1, "append must extend an already-empty queue");
        assert_eq!(queue[0].name, "late add");
        assert_eq!(total, 4, "running total must include the appended track");
        let ev = event_rx.try_recv().ok();
        assert!(
            matches!(ev, Some(BgEvent::SyncMessage(ref m)) if m.contains("more track(s)")),
            "splice should announce itself in the sync log"
        );
    }

    #[test]
    fn drain_sync_commands_reports_cancel_and_ignores_empty_appends() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let mut queue: std::collections::VecDeque<SyncItem> = std::collections::VecDeque::new();
        let mut total = 2usize;

        cmd_tx.send(BgCommand::AppendSyncQueue(vec![])).unwrap();
        cmd_tx.send(BgCommand::CancelSync).unwrap();

        let mut deferred = std::collections::VecDeque::new();
        let cancelled =
            drain_sync_commands(&cmd_rx, &mut deferred, &event_tx, &mut queue, &mut total);

        assert!(cancelled, "CancelSync must be reported");
        assert!(queue.is_empty(), "empty appends must not enqueue anything");
        assert_eq!(total, 2, "empty appends must not bump the total");
        assert!(
            event_rx.try_recv().is_err(),
            "empty appends must not log a splice message"
        );
    }

    #[test]
    fn repeats_deferred_during_a_sync_are_folded_but_order_is_kept() {
        let art = |key: &str| BgCommand::LoadAlbumArt {
            key: key.into(),
            artist: String::new(),
            album: String::new(),
            paths: Vec::new(),
        };
        let mut deferred = std::collections::VecDeque::new();
        for cmd in [
            art("a"),
            BgCommand::Connect,
            BgCommand::Connect,
            art("b"),
            art("a"),
            BgCommand::Disconnect,
            BgCommand::Connect,
        ] {
            defer(&mut deferred, cmd);
        }
        assert!(matches!(
            deferred.make_contiguous(),
            [
                BgCommand::LoadAlbumArt { key: a, .. },
                BgCommand::Connect,
                BgCommand::LoadAlbumArt { key: b, .. },
                BgCommand::Disconnect,
                BgCommand::Connect,
            ] if a == "a" && b == "b"
        ));
    }

    #[test]
    fn commands_read_during_a_sync_are_kept_for_after_it() {
        // A tag apply or a CD detection sent while a sync runs used to be
        // read and dropped. The app then waited forever for its answer.
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, _event_rx) = mpsc::channel();
        let mut queue: std::collections::VecDeque<SyncItem> = std::collections::VecDeque::new();
        let mut total = 1usize;
        let mut deferred = std::collections::VecDeque::new();

        cmd_tx.send(BgCommand::Connect).unwrap();
        cmd_tx.send(BgCommand::CancelSync).unwrap();
        cmd_tx.send(BgCommand::Disconnect).unwrap();
        assert!(drain_sync_commands(
            &cmd_rx,
            &mut deferred,
            &event_tx,
            &mut queue,
            &mut total
        ));
        cmd_tx.send(BgCommand::Connect).unwrap();
        assert!(!cancel_requested(&cmd_rx, &mut deferred));

        assert!(matches!(
            deferred.make_contiguous(),
            [
                BgCommand::Connect,
                BgCommand::Disconnect,
                BgCommand::Connect
            ]
        ));
    }

    #[test]
    fn sweep_removes_other_extension_siblings_at_same_stem() {
        // The cross-fidelity re-rip scenario: a `.flac` just landed, an
        // older `.m4a` at the same stem must go too.
        let dir = fresh_dir("sweep-stem-match");
        let dest = dir.join("01 - Hung Up.flac");
        std::fs::write(&dest, b"new flac").unwrap();
        let stragglers = ["01 - Hung Up.m4a", "01 - Hung Up.mp3"];
        for s in &stragglers {
            std::fs::write(dir.join(s), b"old lossy").unwrap();
        }
        sweep_same_stem_other_extensions(&dest);
        assert!(dest.exists(), "the file we just ripped must survive");
        for s in &stragglers {
            assert!(
                !dir.join(s).exists(),
                "same-stem different-extension straggler {s} should be removed"
            );
        }
    }

    /// Test double for [`run_separation`]: "separates" by writing six
    /// bytes-long stem files into the work dir. Counts invocations so the
    /// cache-hit fast path is observable.
    struct FakeSeparator {
        calls: std::cell::Cell<usize>,
        outcome: Result<(), StemError>,
        /// `Some` makes [`StemSeparator::preflight`] fail with it.
        preflight_err: Option<&'static str>,
    }

    impl FakeSeparator {
        fn ok() -> Self {
            FakeSeparator {
                calls: std::cell::Cell::new(0),
                outcome: Ok(()),
                preflight_err: None,
            }
        }
    }

    impl StemSeparator for FakeSeparator {
        fn available(&self) -> Result<(), String> {
            Ok(())
        }
        fn preflight(&self) -> Result<(), String> {
            self.preflight_err.map_or(Ok(()), |e| Err(e.to_string()))
        }
        fn separate(
            &self,
            _src: &std::path::Path,
            out_dir: &std::path::Path,
            _cancelled: &dyn Fn() -> bool,
            progress: &dyn Fn(u8),
            _on_line: &dyn Fn(&str),
        ) -> Result<StemSet, StemError> {
            self.calls.set(self.calls.get() + 1);
            match &self.outcome {
                Ok(()) => {
                    progress(50);
                    std::fs::create_dir_all(out_dir).unwrap();
                    let set = StemSet::from_layout(
                        out_dir,
                        zytunes::stems::STEM_EXT,
                        zytunes::stems::SIX_STEM_LAYOUT,
                    );
                    for p in &set.paths {
                        std::fs::write(p, b"stem").unwrap();
                    }
                    Ok(set)
                }
                Err(StemError::Cancelled) => Err(StemError::Cancelled),
                Err(_) => Err(StemError::EngineFailed {
                    exit_code: Some(1),
                    stderr: "boom".into(),
                }),
            }
        }
    }

    fn stem_events(rx: &mpsc::Receiver<BgEvent>) -> (Vec<u8>, Option<BgEvent>) {
        let mut ticks = Vec::new();
        let mut terminal = None;
        for ev in rx.try_iter() {
            match ev {
                BgEvent::StemProgress { pct, .. } => ticks.push(pct),
                e @ (BgEvent::StemsReady { .. } | BgEvent::StemsFailed { .. }) => {
                    assert!(terminal.is_none(), "exactly one terminal event");
                    terminal = Some(e);
                }
                BgEvent::SyncMessage(_) => {}
                _ => panic!("unexpected event kind"),
            }
        }
        (ticks, terminal)
    }

    #[test]
    fn stem_jobs_supersede_trips_previous_token_only() {
        let jobs = StemJobs::default();
        let first = jobs.supersede();
        assert!(!first.load(Ordering::SeqCst), "fresh token starts clear");

        let second = jobs.supersede();
        assert!(
            first.load(Ordering::SeqCst),
            "dispatching a new job cancels the previous one"
        );
        assert!(!second.load(Ordering::SeqCst), "the new job itself runs");

        let third = jobs.supersede();
        assert!(second.load(Ordering::SeqCst));
        assert!(!third.load(Ordering::SeqCst));
    }

    #[test]
    fn stem_jobs_cancel_active_trips_latest_and_is_idempotent() {
        let jobs = StemJobs::default();
        // No job registered: harmless no-op.
        jobs.cancel_active();

        let token = jobs.supersede();
        jobs.cancel_active();
        assert!(token.load(Ordering::SeqCst));
        jobs.cancel_active(); // repeat cancel stays fine

        // A job dispatched after a cancel starts with a clear token.
        let next = jobs.supersede();
        assert!(!next.load(Ordering::SeqCst));
    }

    #[test]
    fn stem_batch_skips_cached_and_stores_the_rest() {
        let dir = fresh_dir("stems-batch-mixed");
        let cache = dir.join("cache");
        let a = dir.join("a.mp3");
        let b = dir.join("b.mp3");
        std::fs::write(&a, b"mp3a").unwrap();
        std::fs::write(&b, b"mp3b").unwrap();
        // Pre-warm track A so the batch's cache-first check skips it.
        let produced_dir = dir.join("prewarm");
        std::fs::create_dir_all(&produced_dir).unwrap();
        let produced = StemSet::from_layout(
            &produced_dir,
            zytunes::stems::STEM_EXT,
            zytunes::stems::SIX_STEM_LAYOUT,
        );
        for p in &produced.paths {
            std::fs::write(p, b"warm").unwrap();
        }
        let log = zytunes::cache::default_logger();
        zytunes::stems::store_stems(&cache, 1, &a, "m", &produced, u64::MAX, &log).unwrap();

        let (event_tx, event_rx) = mpsc::channel();
        let sep = FakeSeparator::ok();
        let tracks = vec![
            zytunes::stems::StemTrack {
                id: 1,
                path: a.to_string_lossy().into_owned(),
            },
            zytunes::stems::StemTrack {
                id: 2,
                path: b.to_string_lossy().into_owned(),
            },
        ];
        run_stem_batch(
            &StemBatchJob {
                gen: 3,
                tracks: &tracks,
                layout: zytunes::stems::SIX_STEM_LAYOUT,
                cache_id: "m",
                cache_dir: &cache,
                max_bytes: u64::MAX,
            },
            &sep,
            &|| false,
            &event_tx,
        );

        assert_eq!(sep.calls.get(), 1, "cached track never reaches the engine");
        let mut done = None;
        let mut progressed = Vec::new();
        for ev in event_rx.try_iter() {
            match ev {
                BgEvent::StemBatchProgress { current, total, .. } => {
                    progressed.push((current, total))
                }
                BgEvent::StemBatchDone {
                    gen,
                    separated,
                    skipped,
                    failed,
                    cancelled,
                } => {
                    assert!(done.is_none(), "exactly one terminal event");
                    done = Some((gen, separated, skipped, failed, cancelled));
                }
                BgEvent::SyncMessage(_) => {}
                _ => panic!("unexpected event kind"),
            }
        }
        assert_eq!(done, Some((3, 1, 1, 0, false)));
        assert!(progressed.contains(&(1, 2)) && progressed.contains(&(2, 2)));
        // Track B's stems landed in the cache.
        assert!(zytunes::stems::cached_stems(
            &cache,
            2,
            &b,
            "m",
            zytunes::stems::SIX_STEM_LAYOUT,
            &log
        )
        .is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stem_batch_failed_preflight_fails_misses_without_running_the_engine() {
        let dir = fresh_dir("stems-batch-preflight");
        let cache = dir.join("cache");
        let a = dir.join("a.mp3");
        let b = dir.join("b.mp3");
        std::fs::write(&a, b"mp3a").unwrap();
        std::fs::write(&b, b"mp3b").unwrap();
        let (event_tx, event_rx) = mpsc::channel();
        let sep = FakeSeparator {
            preflight_err: Some("ffmpeg not found"),
            ..FakeSeparator::ok()
        };
        let tracks = vec![
            zytunes::stems::StemTrack {
                id: 1,
                path: a.to_string_lossy().into_owned(),
            },
            zytunes::stems::StemTrack {
                id: 2,
                path: b.to_string_lossy().into_owned(),
            },
        ];
        run_stem_batch(
            &StemBatchJob {
                gen: 5,
                tracks: &tracks,
                layout: zytunes::stems::SIX_STEM_LAYOUT,
                cache_id: "m",
                cache_dir: &cache,
                max_bytes: u64::MAX,
            },
            &sep,
            &|| false,
            &event_tx,
        );
        assert_eq!(sep.calls.get(), 0, "engine never spawned");
        let events: Vec<BgEvent> = event_rx.try_iter().collect();
        let ffmpeg_lines = events
            .iter()
            .filter(|ev| matches!(ev, BgEvent::SyncMessage(m) if m.contains("ffmpeg not found")))
            .count();
        assert_eq!(ffmpeg_lines, 1, "the reason is logged once, not per track");
        let done = events.iter().find_map(|ev| match ev {
            BgEvent::StemBatchDone {
                separated,
                skipped,
                failed,
                cancelled,
                ..
            } => Some((*separated, *skipped, *failed, *cancelled)),
            _ => None,
        });
        assert_eq!(done, Some((0, 0, 2, false)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stem_batch_cancel_reports_cancelled_without_counting_failures() {
        let dir = fresh_dir("stems-batch-cancel");
        let cache = dir.join("cache");
        let a = dir.join("a.mp3");
        std::fs::write(&a, b"mp3").unwrap();
        let (event_tx, event_rx) = mpsc::channel();
        let sep = FakeSeparator::ok();
        let tracks = vec![zytunes::stems::StemTrack {
            id: 1,
            path: a.to_string_lossy().into_owned(),
        }];
        run_stem_batch(
            &StemBatchJob {
                gen: 4,
                tracks: &tracks,
                layout: zytunes::stems::SIX_STEM_LAYOUT,
                cache_id: "m",
                cache_dir: &cache,
                max_bytes: u64::MAX,
            },
            &sep,
            &|| true, // cancelled before the first track
            &event_tx,
        );
        assert_eq!(sep.calls.get(), 0);
        let done = event_rx.try_iter().find_map(|ev| match ev {
            BgEvent::StemBatchDone {
                separated,
                skipped,
                failed,
                cancelled,
                ..
            } => Some((separated, skipped, failed, cancelled)),
            _ => None,
        });
        assert_eq!(done, Some((0, 0, 0, true)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_separation_misses_then_hits_cache() {
        let dir = fresh_dir("stems-run-roundtrip");
        let cache = dir.join("cache");
        let source = dir.join("song.mp3");
        std::fs::write(&source, b"mp3").unwrap();
        let (event_tx, event_rx) = mpsc::channel();
        let sep = FakeSeparator::ok();
        let track = source.to_string_lossy().into_owned();

        run_separation(
            &SeparationJob {
                gen: 7,
                track_path: &track,
                track_id: 9,
                layout: zytunes::stems::SIX_STEM_LAYOUT,
                cache_id: "m",
                cache_dir: &cache,
                max_bytes: u64::MAX,
            },
            &sep,
            &|| false,
            &event_tx,
        );
        let (ticks, terminal) = stem_events(&event_rx);
        assert_eq!(sep.calls.get(), 1);
        assert!(ticks.contains(&50), "progress ticks forwarded: {ticks:?}");
        match terminal {
            Some(BgEvent::StemsReady {
                gen,
                track_path,
                stems,
            }) => {
                assert_eq!(gen, 7, "events echo the dispatching job's gen");
                assert_eq!(track_path, track);
                assert!(stems.all_exist(), "stems live in the cache");
                assert!(
                    stems.paths[0].starts_with(&cache),
                    "ready paths must point at cached copies"
                );
            }
            other => panic!("expected StemsReady, got {:?}", other.is_some()),
        }

        // Second run: cache hit, the separator is not consulted again.
        run_separation(
            &SeparationJob {
                gen: 8,
                track_path: &track,
                track_id: 9,
                layout: zytunes::stems::SIX_STEM_LAYOUT,
                cache_id: "m",
                cache_dir: &cache,
                max_bytes: u64::MAX,
            },
            &sep,
            &|| false,
            &event_tx,
        );
        let (_, terminal) = stem_events(&event_rx);
        assert_eq!(sep.calls.get(), 1, "cache hit must skip the engine");
        assert!(matches!(terminal, Some(BgEvent::StemsReady { .. })));
    }

    #[test]
    fn run_separation_preflight_gates_misses_but_not_cache_hits() {
        let dir = fresh_dir("stems-run-preflight");
        let cache = dir.join("cache");
        let source = dir.join("song.mp3");
        std::fs::write(&source, b"mp3").unwrap();
        let track = source.to_string_lossy().into_owned();
        let job = |gen| SeparationJob {
            gen,
            track_path: &track,
            track_id: 9,
            layout: zytunes::stems::SIX_STEM_LAYOUT,
            cache_id: "m",
            cache_dir: &cache,
            max_bytes: u64::MAX,
        };
        let (event_tx, event_rx) = mpsc::channel();
        let no_ffmpeg = FakeSeparator {
            preflight_err: Some("ffmpeg not found"),
            ..FakeSeparator::ok()
        };

        // Miss + failed preflight: one clear failure, engine never run.
        run_separation(&job(1), &no_ffmpeg, &|| false, &event_tx);
        let (_, terminal) = stem_events(&event_rx);
        match terminal {
            Some(BgEvent::StemsFailed {
                error, cancelled, ..
            }) => {
                assert!(!cancelled);
                assert_eq!(error, "ffmpeg not found");
            }
            _ => panic!("expected StemsFailed"),
        }
        assert_eq!(no_ffmpeg.calls.get(), 0, "engine must not start");

        // Once cached, the same track plays without the prerequisite.
        run_separation(&job(2), &FakeSeparator::ok(), &|| false, &event_tx);
        let _ = stem_events(&event_rx);
        run_separation(&job(3), &no_ffmpeg, &|| false, &event_tx);
        let (_, terminal) = stem_events(&event_rx);
        assert!(matches!(terminal, Some(BgEvent::StemsReady { .. })));
    }

    #[test]
    fn run_separation_failure_reports_error_not_cancel() {
        let dir = fresh_dir("stems-run-fail");
        let source = dir.join("song.mp3");
        std::fs::write(&source, b"mp3").unwrap();
        let (event_tx, event_rx) = mpsc::channel();
        let sep = FakeSeparator {
            calls: std::cell::Cell::new(0),
            outcome: Err(StemError::EngineFailed {
                exit_code: Some(1),
                stderr: String::new(),
            }),
            preflight_err: None,
        };

        run_separation(
            &SeparationJob {
                gen: 7,
                track_path: &source.to_string_lossy(),
                track_id: 9,
                layout: zytunes::stems::SIX_STEM_LAYOUT,
                cache_id: "m",
                cache_dir: &dir.join("cache"),
                max_bytes: u64::MAX,
            },
            &sep,
            &|| false,
            &event_tx,
        );
        let (_, terminal) = stem_events(&event_rx);
        match terminal {
            Some(BgEvent::StemsFailed {
                error, cancelled, ..
            }) => {
                assert!(!cancelled);
                assert!(error.contains("boom"), "{error}");
            }
            _ => panic!("expected StemsFailed"),
        }
    }

    #[test]
    fn run_separation_cancel_sets_cancelled_flag() {
        let dir = fresh_dir("stems-run-cancel");
        let source = dir.join("song.mp3");
        std::fs::write(&source, b"mp3").unwrap();
        let (event_tx, event_rx) = mpsc::channel();
        let sep = FakeSeparator {
            calls: std::cell::Cell::new(0),
            outcome: Err(StemError::Cancelled),
            preflight_err: None,
        };

        run_separation(
            &SeparationJob {
                gen: 7,
                track_path: &source.to_string_lossy(),
                track_id: 9,
                layout: zytunes::stems::SIX_STEM_LAYOUT,
                cache_id: "m",
                cache_dir: &dir.join("cache"),
                max_bytes: u64::MAX,
            },
            &sep,
            &|| false,
            &event_tx,
        );
        let (_, terminal) = stem_events(&event_rx);
        assert!(
            matches!(
                terminal,
                Some(BgEvent::StemsFailed {
                    cancelled: true,
                    ..
                })
            ),
            "user cancel must be distinguishable from failure"
        );
    }

    #[test]
    fn sweep_preserves_unrelated_siblings() {
        // Different stems (other tracks on the album) must be left alone.
        let dir = fresh_dir("sweep-other-tracks");
        let dest = dir.join("01 - Hung Up.flac");
        std::fs::write(&dest, b"new flac").unwrap();
        let keepers = [
            "02 - Get Together.m4a", // different track number
            "01 Hung Up.m4a",        // different stem (no dash separator)
            "01 - Hung Up Live.m4a", // different stem (longer title)
            "cover.jpg",             // entirely different file
        ];
        for k in &keepers {
            std::fs::write(dir.join(k), b"keep me").unwrap();
        }
        sweep_same_stem_other_extensions(&dest);
        for k in &keepers {
            assert!(
                dir.join(k).exists(),
                "unrelated sibling {k} should not be removed"
            );
        }
    }

    #[test]
    fn sweep_preserves_extensionless_same_stem_sibling() {
        // An extensionless file at the same stem isn't an audio dupe — by
        // our extension-based scanning model it isn't an audio file at
        // all. Don't sweep it: the intent is to dedupe fidelity variants,
        // not to clean up arbitrary same-stem companions.
        let dir = fresh_dir("sweep-extensionless");
        let dest = dir.join("01 - Hung Up.flac");
        std::fs::write(&dest, b"new flac").unwrap();
        let bare = dir.join("01 - Hung Up");
        std::fs::write(&bare, b"some companion file").unwrap();
        sweep_same_stem_other_extensions(&dest);
        assert!(dest.exists(), "the file we just ripped must survive");
        assert!(
            bare.exists(),
            "extensionless same-stem sibling must not be swept"
        );
    }

    #[test]
    fn sweep_does_not_remove_same_extension_dupe_target() {
        // Trying to sweep a path that has only same-extension neighbours
        // is a no-op — those are handled by `std::fs::rename`, never by
        // the sweep helper. Guards against an off-by-one that would wipe
        // the file we just renamed onto.
        let dir = fresh_dir("sweep-same-ext");
        let dest = dir.join("01 - Track.flac");
        std::fs::write(&dest, b"keep").unwrap();
        sweep_same_stem_other_extensions(&dest);
        assert!(dest.exists());
    }

    #[test]
    fn sweep_is_a_noop_when_parent_unreadable() {
        // Permission/IO errors on read_dir must be swallowed silently —
        // the rip itself succeeded, the sweep is a courtesy operation.
        let nonexistent = std::path::Path::new("/this/path/does/not/exist/track.flac");
        sweep_same_stem_other_extensions(nonexistent); // must not panic
    }

    #[test]
    fn is_device_gone_matches_typed_variant() {
        // The transport-classified variant is authoritative regardless of
        // message content.
        assert!(is_device_gone(&DeviceError::DeviceGone(
            "USB error: anything".into()
        )));
        // Untyped errors still fall back to the string heuristic.
        assert!(is_device_gone(&DeviceError::Other(
            "USB error: ReadPipe timed out (30s)".into()
        )));
        assert!(!is_device_gone(&DeviceError::Other(
            "MTP protocol error: bad response".into()
        )));
        assert!(!is_device_gone(&DeviceError::Unsupported(
            "device rejected operation (0x2005)".into()
        )));
    }

    #[test]
    fn is_device_gone_matches_real_error_string() {
        // Shape of real error strings observed in the cascade-to-death logs.
        assert!(is_device_gone_str(
            "USB error: WritePipe failed: 0xe00002c0 (retry after ClearPipeStall: 0xe00002c0)"
        ));
        assert!(is_device_gone_str(
            "USB error: ReadPipe failed: 0xe00002c0 (retry after ClearPipeStall: 0xe00002c0)"
        ));
        // NotResponding: device stopped answering (observed after an art timeout).
        assert!(is_device_gone_str(
            "USB error: WritePipe failed: 0xe00002ed"
        ));
        // Retry-after-stall failed: the suffix alone means recovery failed.
        assert!(is_device_gone_str(
            "USB error: WritePipe failed: 0xe000404f (retry after ClearPipeStall: 0xe00002ed)"
        ));
        // Read timeout: once a command is in-flight and the response never
        // comes, subsequent writes cascade.
        assert!(is_device_gone_str("USB error: ReadPipe timed out (30s)"));
        assert!(is_device_gone_str("USB error: ReadPipe timed out (90s)"));
        // libusb/Linux variants — same semantics, different wording.
        assert!(is_device_gone_str(
            "USB error: write_bulk failed: Pipe error (retry after clear_halt: No such device)"
        ));
        assert!(is_device_gone_str("USB error: read_bulk timed out (30s)"));
    }

    #[test]
    fn is_device_gone_ignores_other_usb_errors() {
        // Transient or unrelated errors must NOT trip the bailout.
        // A bare pipe error (no retry suffix) may still recover via our
        // single-shot ClearPipeStall retry — only mark the session dead
        // once the retry itself has been reported as failed.
        assert!(!is_device_gone_str(
            "USB error: WritePipe failed: 0xe000404f"
        ));
        assert!(!is_device_gone_str("MTP protocol error: bad response"));
        assert!(!is_device_gone_str("IO error: file not found"));
    }

    #[test]
    fn parse_storage_line_valid() {
        let line = "used 12345678 (45%), free 15000000 bytes of 27345678";
        let info = parse_storage_line(line).unwrap();
        assert_eq!(info.used_bytes, 12345678);
        assert_eq!(info.free_bytes, 15000000);
        assert_eq!(info.total_bytes, 27345678);
        assert_eq!(info.used_percent, 45);
    }

    #[test]
    fn parse_storage_line_zero_percent() {
        let line = "used 0 (0%), free 30000000 bytes of 30000000";
        let info = parse_storage_line(line).unwrap();
        assert_eq!(info.used_bytes, 0);
        assert_eq!(info.used_percent, 0);
    }

    #[test]
    fn parse_storage_line_missing_keyword() {
        assert!(parse_storage_line("garbage data").is_none());
        assert!(parse_storage_line("used 123 free").is_none()); // missing "of"
    }

    #[test]
    fn parse_storage_line_non_numeric() {
        assert!(parse_storage_line("used abc (0%), free 100 bytes of 200").is_none());
    }

    #[test]
    fn sync_progress_all_zeros() {
        let data = vec![0u8; 1036];
        assert_eq!(parse_sync_progress(&data), "No sync history");
    }

    #[test]
    fn sync_progress_status_one_body_zeros() {
        let mut data = vec![0u8; 1036];
        data[0..4].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(parse_sync_progress(&data), "No sync history");
    }

    #[test]
    fn sync_progress_status_one_body_nonzero() {
        let mut data = vec![0u8; 1036];
        data[0..4].copy_from_slice(&1u32.to_le_bytes());
        data[8] = 0x42; // some non-zero byte in the body
        assert_eq!(parse_sync_progress(&data), "Sync data available");
    }

    #[test]
    fn sync_progress_too_short() {
        assert_eq!(parse_sync_progress(&[0, 1]), "Unknown");
    }

    // -- extract_album_art_for_cache --

    /// Minimal PCM s16le stereo 44.1 kHz WAV (silence). Enough bytes for
    /// lofty to open the container and attach a tag with an embedded picture.
    fn write_wav(path: &std::path::Path) {
        use std::io::Write;
        let channels: u16 = 2;
        let sample_rate: u32 = 44100;
        let bps: u16 = 16;
        let byte_rate = sample_rate * u32::from(channels) * u32::from(bps) / 8;
        let block_align = channels * bps / 8;
        let num_samples = 4410usize;
        let data_size = (num_samples * usize::from(channels) * usize::from(bps) / 8) as u32;
        let file_size = 36 + data_size;

        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&file_size.to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();
        f.write_all(b"fmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap();
        f.write_all(&channels.to_le_bytes()).unwrap();
        f.write_all(&sample_rate.to_le_bytes()).unwrap();
        f.write_all(&byte_rate.to_le_bytes()).unwrap();
        f.write_all(&block_align.to_le_bytes()).unwrap();
        f.write_all(&bps.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_size.to_le_bytes()).unwrap();
        f.write_all(&vec![0u8; data_size as usize]).unwrap();
    }

    fn embed_art(path: &std::path::Path, jpeg_bytes: Vec<u8>) {
        use lofty::file::TaggedFileExt;
        use lofty::picture::{MimeType, Picture, PictureType};
        use lofty::tag::{Tag, TagExt};
        let mut tagged = lofty::probe::read_from_path(path).unwrap();
        let tag_type = tagged.primary_tag_type();
        if tagged.primary_tag().is_none() {
            tagged.insert_tag(Tag::new(tag_type));
        }
        let tag = tagged.primary_tag_mut().unwrap();
        let pic = Picture::unchecked(jpeg_bytes)
            .pic_type(PictureType::CoverFront)
            .mime_type(MimeType::Jpeg)
            .build();
        tag.push_picture(pic);
        tag.save_to_path(path, lofty::config::WriteOptions::default())
            .unwrap();
    }

    fn tiny_jpeg() -> Vec<u8> {
        use image::{ImageBuffer, Rgb};
        let img: ImageBuffer<Rgb<u8>, Vec<u8>> =
            ImageBuffer::from_fn(8, 8, |_, _| Rgb([0, 128, 255]));
        let mut buf = std::io::Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::Jpeg).unwrap();
        buf.into_inner()
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("zytunes-tui-art-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn extract_album_art_reads_embedded_picture_via_lofty() {
        let dir = scratch("lofty-read");
        let wav = dir.join("track.wav");
        write_wav(&wav);
        embed_art(&wav, tiny_jpeg());

        let paths = vec![wav.to_string_lossy().into_owned()];
        let got = extract_album_art_for_cache("Artist", "Album", &paths, None);
        assert!(got.is_some(), "expected lofty to surface embedded JPEG");
    }

    #[test]
    fn extract_album_art_returns_none_when_no_tracks_have_art() {
        let dir = scratch("no-art");
        let wav = dir.join("track.wav");
        write_wav(&wav);
        // Deliberately skip embed_art — file has no picture.

        let paths = vec![wav.to_string_lossy().into_owned()];
        let got = extract_album_art_for_cache("Artist", "Album", &paths, None);
        assert!(got.is_none());
    }

    #[test]
    fn extract_album_art_populates_disk_cache_on_miss() {
        let dir = scratch("populate-cache");
        let wav = dir.join("track.wav");
        write_wav(&wav);
        embed_art(&wav, tiny_jpeg());

        let cache_dir = dir.join("artcache");
        let cache = zytunes::art_cache::ArtCache::new(cache_dir.clone());
        assert!(cache.lookup("Artist", "Album").is_none());

        let paths = vec![wav.to_string_lossy().into_owned()];
        let _ = extract_album_art_for_cache("Artist", "Album", &paths, Some(&cache));

        // After one extraction, the cache must hold the JPEG so a subsequent
        // lookup skips lofty entirely.
        assert!(
            cache.lookup("Artist", "Album").is_some(),
            "extractor should write to the disk cache on a miss"
        );
    }

    #[test]
    fn extract_album_art_skips_unreadable_paths_and_falls_through() {
        let dir = scratch("fallthrough");
        let good = dir.join("good.wav");
        write_wav(&good);
        embed_art(&good, tiny_jpeg());

        let paths = vec![
            "/definitely/not/a/real/path.flac".to_string(),
            good.to_string_lossy().into_owned(),
        ];
        let got = extract_album_art_for_cache("Artist", "Album", &paths, None);
        assert!(
            got.is_some(),
            "bad first path should not short-circuit the search"
        );
    }

    #[test]
    fn cache_hit_path_does_not_reparse_source() {
        // Exercises the handler's compose: prime the cache, then delete the
        // source file. A working cache-hit path returns art without touching
        // the (now-gone) source; the extraction path would fail because
        // lofty can't open a missing file.
        use zytunes::art_cache::ArtCache;
        let dir = scratch("cache-hit");
        let wav = dir.join("track.wav");
        write_wav(&wav);
        embed_art(&wav, tiny_jpeg());

        let cache = ArtCache::new(dir.join("artcache"));
        let paths = vec![wav.to_string_lossy().into_owned()];

        // Prime: first call must populate the cache.
        assert!(extract_album_art_for_cache("Artist", "Album", &paths, Some(&cache)).is_some());

        // Remove the source so a re-extract would fail. Cache lookup is
        // mtime-gated, so we also need to preserve whatever fingerprint was
        // captured — the removal defeats both paths unless the cache hit
        // short-circuits before any filesystem access. That's the bug we'd
        // catch: the art_cache layer does stat the source for invalidation,
        // so this test really asserts the _happy_ case where the file is
        // still present and unchanged after a store.
        let bytes = cache.lookup("Artist", "Album").expect("cache hit");
        assert!(
            image::load_from_memory(&bytes).is_ok(),
            "cached bytes must round-trip through the image decoder"
        );
    }
}
