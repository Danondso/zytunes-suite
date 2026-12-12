//! Copy every track off a connected device into a local folder.
//!
//! Files come off byte for byte (tags and art as the device holds them) and
//! land at `{root}/{Artist}/{Album}/{file}`, laid out the way the device
//! lists them. Nothing at the destination is replaced: a taken name gets a
//! numbered sibling, the way filing does. A file already there with the
//! same size counts as dumped, so a second run picks up where the first
//! stopped.

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use crate::library_layout::sanitise_filename_component;
use crate::mtp::parse::DeviceEntry;
use crate::mtp::{DeviceError, DeviceSession};

/// What one track did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DumpStatus {
    Copied,
    /// A file of the same size is already at the destination (or a
    /// numbered sibling of it).
    AlreadyThere,
    Failed,
}

/// One track's outcome, reported as it happens.
#[derive(Debug)]
pub struct DumpEvent<'a> {
    /// 1-based position in the run.
    pub index: usize,
    pub total: usize,
    pub entry: &'a DeviceEntry,
    pub status: DumpStatus,
    /// Where the file landed (or already was). `None` on failure.
    pub dest: Option<&'a Path>,
    pub error: Option<&'a str>,
}

#[derive(Debug, Default)]
pub struct DumpSummary {
    pub copied: usize,
    pub already_there: usize,
    /// `(device name, error)` for each track that failed.
    pub failed: Vec<(String, String)>,
    /// Set when the device went away; the tracks after it were not tried.
    pub aborted: Option<String>,
    /// The caller stopped the run between tracks.
    pub cancelled: bool,
    /// Tracks after an abort or cancel.
    pub not_tried: usize,
}

/// Copy `tracks` from `session` into `root`, calling `on_event` once per
/// track; it returns `Break` to stop the run there (a cancel). A track that
/// fails is reported and skipped; a device that goes away ends the run.
pub fn dump_tracks(
    session: &mut dyn DeviceSession,
    tracks: &[DeviceEntry],
    root: &Path,
    on_event: &mut dyn FnMut(DumpEvent) -> ControlFlow<()>,
) -> DumpSummary {
    let mut summary = DumpSummary::default();
    let total = tracks.len();
    for (i, entry) in tracks.iter().enumerate() {
        let dest = dump_destination(root, entry);
        let event = |status, dest, error| DumpEvent {
            index: i + 1,
            total,
            entry,
            status,
            dest,
            error,
        };
        let flow = if let Some(existing) = already_dumped(&dest, entry.size) {
            summary.already_there += 1;
            on_event(event(DumpStatus::AlreadyThere, Some(&existing), None))
        } else {
            match copy_one(session, entry, &dest) {
                Ok(landed) => {
                    summary.copied += 1;
                    on_event(event(DumpStatus::Copied, Some(&landed), None))
                }
                Err(DeviceError::DeviceGone(msg)) => {
                    let _ = on_event(event(DumpStatus::Failed, None, Some(&msg)));
                    summary.failed.push((entry.name.clone(), msg.clone()));
                    summary.aborted = Some(msg);
                    summary.not_tried = total - (i + 1);
                    break;
                }
                Err(e) => {
                    let msg = e.to_string();
                    let flow = on_event(event(DumpStatus::Failed, None, Some(&msg)));
                    summary.failed.push((entry.name.clone(), msg));
                    flow
                }
            }
        };
        if flow.is_break() {
            summary.cancelled = true;
            summary.not_tried = total - (i + 1);
            break;
        }
    }
    summary
}

/// Export into a hidden part file beside `dest`, flush it, then move it to
/// `dest` or the first free numbered name. Returns where it landed. The
/// part file never outlives a failure.
fn copy_one(
    session: &mut dyn DeviceSession,
    entry: &DeviceEntry,
    dest: &Path,
) -> Result<PathBuf, DeviceError> {
    let dir = dest.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("Cannot create {}: {e}", dir.display()))?;
    let file_name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let part = dir.join(format!(".{file_name}.zytunes-part"));
    let result = session.export_track(entry, &part).and_then(|()| {
        std::fs::File::open(&part)
            .and_then(|f| f.sync_all())
            .map_err(|e| format!("Cannot flush {}: {e}", part.display()))?;
        Ok(crate::tag_ops::move_to_free_name(&part, dest)?)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// `{root}/{Artist}/{Album}/{file}` for a device entry named
/// `Artist/Album/file.ext` (deeper device paths keep their folders). Every
/// component is sanitised, so a device-supplied `..` or `/` can't leave
/// `root`. When the device knows the track number and the file name
/// doesn't already start with one (iPod names are bare titles), the name
/// gets `NN - ` in front, or `D-NN - ` past the first disc.
pub fn dump_destination(root: &Path, entry: &DeviceEntry) -> PathBuf {
    let parts: Vec<&str> = entry
        .name
        .split(['/', '\\'])
        .filter(|p| !p.is_empty())
        .collect();
    let (file, folders) = parts.split_last().unwrap_or((&"Unknown", &[]));
    let mut path = root.to_path_buf();
    for folder in folders {
        path.push(sanitise_filename_component(folder));
    }
    let file = sanitise_filename_component(file);
    let numbered = match entry.track_number.filter(|&n| n > 0) {
        Some(n) if !file.starts_with(|c: char| c.is_ascii_digit()) => {
            let disc = entry
                .disc_number
                .filter(|&d| d > 1)
                .map(|d| format!("{d}-"))
                .unwrap_or_default();
            format!("{disc}{n:02} - {file}")
        }
        _ => file,
    };
    path.push(numbered);
    path
}

/// The file at `dest` or one of its numbered siblings (`name (2).ext`, …)
/// whose size is `size`, if any. Checks up to the first free name, since
/// a dump never skips a number. A `size` of 0 (unknown) never matches.
fn already_dumped(dest: &Path, size: u64) -> Option<PathBuf> {
    if size == 0 {
        return None;
    }
    let stem = dest.file_stem()?.to_string_lossy().into_owned();
    let ext = dest.extension().map(|e| e.to_string_lossy().into_owned());
    let sibling = |n: u32| match &ext {
        Some(ext) => dest.with_file_name(format!("{stem} ({n}).{ext}")),
        None => dest.with_file_name(format!("{stem} ({n})")),
    };
    std::iter::once(dest.to_path_buf())
        .chain((2..).map(sibling))
        .map_while(|p| std::fs::metadata(&p).ok().map(|m| (p, m)))
        .find(|(_, m)| m.is_file() && m.len() == size)
        .map(|(p, _)| p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A device whose tracks are byte strings keyed by object id.
    #[derive(Default)]
    struct FakeDevice {
        files: HashMap<u64, Vec<u8>>,
        /// Object ids whose export fails with this error.
        fail: HashMap<u64, DeviceError>,
        exported: Vec<u64>,
    }

    impl DeviceSession for FakeDevice {
        fn ls(&mut self, _: &str) -> Result<Vec<DeviceEntry>, DeviceError> {
            Ok(Vec::new())
        }
        fn import_track(
            &mut self,
            _: &str,
            _: Option<&crate::mtp::TrackMeta>,
        ) -> Result<u64, DeviceError> {
            unreachable!()
        }
        fn rm(&mut self, _: &str) -> Result<(), DeviceError> {
            unreachable!()
        }
        fn rm_by_id(&mut self, _: u32) -> Result<(), DeviceError> {
            unreachable!()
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
        fn export_track(&mut self, entry: &DeviceEntry, dest: &Path) -> Result<(), DeviceError> {
            self.exported.push(entry.object_id);
            if let Some(e) = self.fail.get(&entry.object_id) {
                // Leave a partial write behind, as a transfer cut off
                // midway would.
                std::fs::write(dest, b"par").unwrap();
                return Err(e.clone());
            }
            std::fs::write(dest, &self.files[&entry.object_id]).unwrap();
            Ok(())
        }
    }

    fn fresh_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("zytunes-dump").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn track(id: u64, name: &str, bytes: &[u8]) -> DeviceEntry {
        DeviceEntry {
            object_id: id,
            name: name.to_string(),
            size: bytes.len() as u64,
            ..Default::default()
        }
    }

    fn device(tracks: &[(&DeviceEntry, &[u8])]) -> FakeDevice {
        FakeDevice {
            files: tracks
                .iter()
                .map(|(t, b)| (t.object_id, b.to_vec()))
                .collect(),
            ..Default::default()
        }
    }

    fn run(dev: &mut FakeDevice, tracks: &[DeviceEntry], root: &Path) -> DumpSummary {
        dump_tracks(dev, tracks, root, &mut |_| ControlFlow::Continue(()))
    }

    fn files_under(root: &Path) -> Vec<String> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, root, out);
                } else {
                    out.push(p.strip_prefix(root).unwrap().to_string_lossy().into_owned());
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort();
        out
    }

    #[test]
    fn destination_mirrors_the_device_layout() {
        let e = track(1, "Artist/Album/01 Song.mp3", b"x");
        assert_eq!(
            dump_destination(Path::new("/d"), &e),
            Path::new("/d/Artist/Album/01 Song.mp3")
        );
    }

    #[test]
    fn destination_cannot_leave_the_root() {
        for name in [
            "../../etc/passwd",
            "a/../../b.mp3",
            "./x/.mp3",
            "/abs/x.mp3",
        ] {
            let dest = dump_destination(Path::new("/d"), &track(1, name, b"x"));
            assert!(
                dest.starts_with("/d")
                    && !dest.components().any(|c| matches!(
                        c,
                        std::path::Component::ParentDir | std::path::Component::CurDir
                    )),
                "{name} -> {}",
                dest.display()
            );
        }
    }

    #[test]
    fn destination_sanitises_components() {
        let e = track(1, "AC:DC/Who? Me/Song*.mp3", b"x");
        assert_eq!(
            dump_destination(Path::new("/d"), &e),
            Path::new("/d/AC_DC/Who_ Me/Song_.mp3")
        );
    }

    #[test]
    fn destination_numbers_bare_titles_and_leaves_numbered_names() {
        let mut e = track(1, "A/B/Song.mp3", b"x");
        e.track_number = Some(3);
        assert_eq!(
            dump_destination(Path::new("/d"), &e),
            Path::new("/d/A/B/03 - Song.mp3")
        );
        e.disc_number = Some(2);
        assert_eq!(
            dump_destination(Path::new("/d"), &e),
            Path::new("/d/A/B/2-03 - Song.mp3")
        );
        e.disc_number = Some(1);
        e.name = "A/B/07 Song.mp3".into();
        assert_eq!(
            dump_destination(Path::new("/d"), &e),
            Path::new("/d/A/B/07 Song.mp3")
        );
    }

    #[test]
    fn copies_every_track_and_a_rerun_copies_nothing() {
        let root = fresh_dir("copies_rerun");
        let a = track(1, "A/X/1.mp3", b"one");
        let b = track(2, "A/Y/2.wma", b"two!");
        let mut dev = device(&[(&a, b"one"), (&b, b"two!")]);
        let tracks = [a, b];

        let first = run(&mut dev, &tracks, root.as_path());
        assert_eq!((first.copied, first.already_there), (2, 0));
        assert_eq!(files_under(root.as_path()), ["A/X/1.mp3", "A/Y/2.wma"]);
        assert_eq!(
            std::fs::read(root.as_path().join("A/Y/2.wma")).unwrap(),
            b"two!"
        );

        dev.exported.clear();
        let second = run(&mut dev, &tracks, root.as_path());
        assert_eq!((second.copied, second.already_there), (0, 2));
        assert!(dev.exported.is_empty(), "a rerun must not read the device");
    }

    #[test]
    fn a_different_file_at_the_name_is_kept_and_the_track_numbered() {
        let root = fresh_dir("different_file");
        std::fs::create_dir_all(root.as_path().join("A/X")).unwrap();
        std::fs::write(root.as_path().join("A/X/1.mp3"), b"mine, keep me").unwrap();
        let a = track(1, "A/X/1.mp3", b"device");
        let mut dev = device(&[(&a, b"device")]);
        let tracks = [a];

        assert_eq!(run(&mut dev, &tracks, root.as_path()).copied, 1);
        assert_eq!(
            std::fs::read(root.as_path().join("A/X/1.mp3")).unwrap(),
            b"mine, keep me"
        );
        assert_eq!(
            std::fs::read(root.as_path().join("A/X/1 (2).mp3")).unwrap(),
            b"device"
        );

        // The numbered copy counts as dumped on the next run.
        let again = run(&mut dev, &tracks, root.as_path());
        assert_eq!((again.copied, again.already_there), (0, 1));
    }

    #[test]
    fn two_tracks_with_one_name_both_land() {
        let root = fresh_dir("two_tracks");
        let a = track(1, "A/X/Song.mp3", b"first");
        let b = track(2, "A/X/Song.mp3", b"second!");
        let mut dev = device(&[(&a, b"first"), (&b, b"second!")]);
        let s = run(&mut dev, &[a, b], root.as_path());
        assert_eq!(s.copied, 2);
        assert_eq!(
            files_under(root.as_path()),
            ["A/X/Song (2).mp3", "A/X/Song.mp3"]
        );
    }

    #[test]
    fn a_failed_track_leaves_no_part_file_and_the_run_goes_on() {
        let root = fresh_dir("failed_track");
        let a = track(1, "A/X/1.mp3", b"one");
        let b = track(2, "A/X/2.mp3", b"two");
        let mut dev = device(&[(&a, b"one"), (&b, b"two")]);
        dev.fail.insert(1, DeviceError::Other("short read".into()));

        let s = run(&mut dev, &[a, b], root.as_path());
        assert_eq!(s.copied, 1);
        assert_eq!(
            s.failed,
            [("A/X/1.mp3".to_string(), "short read".to_string())]
        );
        assert!(s.aborted.is_none());
        assert_eq!(files_under(root.as_path()), ["A/X/2.mp3"]);
    }

    #[test]
    fn a_device_that_goes_away_ends_the_run() {
        let root = fresh_dir("device_gone");
        let tracks: Vec<_> = (1..=4)
            .map(|i| track(i, &format!("A/X/{i}.mp3"), b"data"))
            .collect();
        let mut dev = device(&tracks.iter().map(|t| (t, &b"data"[..])).collect::<Vec<_>>());
        dev.fail
            .insert(2, DeviceError::DeviceGone("pipe timed out".into()));

        let s = run(&mut dev, &tracks, root.as_path());
        assert_eq!(s.copied, 1);
        assert_eq!(s.aborted.as_deref(), Some("pipe timed out"));
        assert_eq!(s.not_tried, 2);
        assert_eq!(dev.exported, [1, 2]);
        assert_eq!(files_under(root.as_path()), ["A/X/1.mp3"]);
    }

    #[test]
    fn breaking_from_an_event_stops_the_run_there() {
        let root = fresh_dir("cancel");
        let tracks: Vec<_> = (1..=3)
            .map(|i| track(i, &format!("A/X/{i}.mp3"), b"data"))
            .collect();
        let mut dev = device(&tracks.iter().map(|t| (t, &b"data"[..])).collect::<Vec<_>>());
        let s = dump_tracks(&mut dev, &tracks, &root, &mut |e| {
            if e.index == 1 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        assert!(s.cancelled);
        assert_eq!((s.copied, s.not_tried), (1, 2));
        assert_eq!(dev.exported, [1]);
    }

    #[test]
    fn events_report_every_track_in_order() {
        let root = fresh_dir("events");
        let a = track(1, "A/X/1.mp3", b"one");
        let b = track(2, "A/X/2.mp3", b"two");
        let mut dev = device(&[(&a, b"one"), (&b, b"two")]);
        dev.fail.insert(2, DeviceError::Other("nope".into()));
        let mut seen = Vec::new();
        dump_tracks(&mut dev, &[a, b], root.as_path(), &mut |e| {
            seen.push((e.index, e.total, e.status, e.error.map(str::to_owned)));
            ControlFlow::Continue(())
        });
        assert_eq!(
            seen,
            [
                (1, 2, DumpStatus::Copied, None),
                (2, 2, DumpStatus::Failed, Some("nope".to_string())),
            ]
        );
    }
}
