//! The record of what was set aside, kept beside the files it is about.
//!
//! One JSON event per line, only ever appended, and flushed to disk before
//! the move it announces. A run ends with [`Event::Done`], written once the
//! track IDs are saved too; a journal that does not end so was cut off, and
//! the store works out from the files which moves happened.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cache::FileFingerprint;
use crate::playlist::PlaylistEdit;

const SCHEMA_VERSION: u32 = 1;

/// The journal of the library at `root` in the duplicates folder `dir`.
/// Each library has its own: two in one folder share `Duplicates`, and
/// repairing one must not close the books on the other.
pub(super) fn path_in(dir: &Path, root: &Path) -> PathBuf {
    let hash = crate::dirlib::hash_path(root);
    dir.join(format!(".zytunes-dedupe-{hash:016x}.jsonl"))
}

/// One copy set aside.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetAside {
    /// Names this entry within the journal.
    pub id: u64,
    /// Entries set aside together share this (unix milliseconds).
    pub run: u64,
    /// Where it was.
    pub from: PathBuf,
    /// Where it is now (until it has landed, where it was headed).
    pub at: PathBuf,
    pub stamp: FileFingerprint,
    pub track_id: u64,
    pub artist: String,
    pub album: String,
    pub title: String,
    /// The copy that stayed. The ID still finds it after a later move.
    pub kept_id: u64,
    pub kept: PathBuf,
    /// The kept file took over a plain name this one gave up: old path and
    /// new path.
    pub kept_renamed: Option<(PathBuf, PathBuf)>,
    /// Playlists in which the kept copy took its place.
    pub playlists: Vec<PlaylistEdit>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(super) enum Event {
    Opened {
        schema: u32,
    },
    /// About to move `entry.from`.
    Planned {
        entry: Box<SetAside>,
    },
    Landed {
        id: u64,
        at: PathBuf,
    },
    NotMoved {
        id: u64,
    },
    /// About to give the kept file the name `id` gave up.
    KeptRenamed {
        id: u64,
        from: PathBuf,
        to: PathBuf,
    },
    /// The kept file gave the name back, or never took it. `moved` is the
    /// move it made, if any: back to its own name, or on to a free one.
    KeptBack {
        id: u64,
        #[serde(default)]
        moved: Option<(PathBuf, PathBuf)>,
    },
    /// About to move `id` back.
    Restoring {
        id: u64,
    },
    Restored {
        id: u64,
        to: PathBuf,
    },
    /// The copy went to the system trash.
    Deleted {
        id: u64,
    },
    /// A cover or cue sheet that followed the last audio out of a folder.
    Sidecar {
        from: PathBuf,
        to: PathBuf,
    },
    SidecarBack {
        to: PathBuf,
    },
    /// The audio it sat beside was deleted, and it went to the trash too.
    SidecarGone {
        to: PathBuf,
    },
    /// Everything above is finished, track IDs included.
    Done,
}

impl Event {
    /// The entry this event is about, if any.
    fn entry(&self) -> Option<u64> {
        match self {
            Event::Planned { entry } => Some(entry.id),
            Event::Landed { id, .. }
            | Event::NotMoved { id }
            | Event::KeptRenamed { id, .. }
            | Event::KeptBack { id, .. }
            | Event::Restoring { id }
            | Event::Restored { id, .. } => Some(*id),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    Planned,
    Landed,
    Restoring,
}

/// What the events add up to.
#[derive(Debug, Default)]
pub(super) struct State {
    pub entries: BTreeMap<u64, (SetAside, Stage)>,
    /// `(from, to)`, in the order they moved.
    pub sidecars: Vec<(PathBuf, PathBuf)>,
    /// `(from, to, track ID)` of the moves that took an entry, or its kept
    /// file's new name, off the books since the last [`Event::Done`]. Until
    /// then the track IDs may not be saved, and nothing else knows of them.
    pub unsaved: Vec<(PathBuf, PathBuf, u64)>,
    /// The entries the events since the last [`Event::Done`] are about:
    /// the run that was cut off, when one was. Repair looks at nothing
    /// else, since what finished before is settled and its paths may hold
    /// other files by now.
    pub since_done: HashSet<u64>,
    /// The last run was cut off.
    pub interrupted: bool,
    next_id: u64,
}

impl State {
    fn apply(&mut self, event: Event) -> Result<(), String> {
        self.interrupted = !matches!(event, Event::Done | Event::Opened { .. });
        if let Some(id) = event.entry() {
            self.since_done.insert(id);
        }
        let unknown = |id: u64| format!("an event for entry {id}, which it does not have");
        match event {
            Event::Opened { schema } if schema != SCHEMA_VERSION => {
                return Err(format!(
                    "schema {schema}, where this build knows {SCHEMA_VERSION}"
                ));
            }
            Event::Opened { .. } => {}
            Event::Done => {
                self.unsaved.clear();
                self.since_done.clear();
            }
            Event::Planned { entry } => {
                self.next_id = self.next_id.max(entry.id + 1);
                self.entries.insert(entry.id, (*entry, Stage::Planned));
            }
            Event::Landed { id, at } => {
                let (entry, stage) = self.entries.get_mut(&id).ok_or_else(|| unknown(id))?;
                entry.at = at;
                *stage = Stage::Landed;
            }
            Event::KeptRenamed { id, from, to } => {
                let (entry, _) = self.entries.get_mut(&id).ok_or_else(|| unknown(id))?;
                entry.kept_renamed = Some((from, to));
            }
            Event::KeptBack { id, moved } => {
                let (entry, _) = self.entries.get_mut(&id).ok_or_else(|| unknown(id))?;
                entry.kept_renamed = None;
                if let Some((from, to)) = moved {
                    self.unsaved.push((from, to, entry.kept_id));
                }
            }
            Event::Restoring { id } => {
                let (_, stage) = self.entries.get_mut(&id).ok_or_else(|| unknown(id))?;
                *stage = Stage::Restoring;
            }
            Event::NotMoved { id } => {
                self.entries.remove(&id).ok_or_else(|| unknown(id))?;
            }
            Event::Restored { id, to } => {
                let (entry, _) = self.entries.remove(&id).ok_or_else(|| unknown(id))?;
                self.unsaved.push((entry.at, to, entry.track_id));
            }
            Event::Deleted { id } => {
                self.entries.remove(&id).ok_or_else(|| unknown(id))?;
            }
            Event::Sidecar { from, to } => self.sidecars.push((from, to)),
            Event::SidecarBack { to } | Event::SidecarGone { to } => {
                self.sidecars.retain(|(_, at)| *at != to);
            }
        }
        Ok(())
    }
}

/// A journal open for writing. The caller holds the registry lock.
pub(super) struct Journal {
    file: File,
    pub state: State,
}

impl Journal {
    /// The state of the journal at `path`, read without touching it. A
    /// missing one is empty.
    pub fn read(path: &Path) -> Result<State, String> {
        Ok(load(path)?.0)
    }

    /// Open the journal at `path`, making it and its folder when missing.
    /// One that cannot be understood is an error and is left as it is: it
    /// is the only record of where the files came from.
    ///
    /// The journal is locked against every other zytunes until it is
    /// dropped, so a run's end mark is written before another run can read
    /// the journal and take the unfinished run for its own.
    pub fn open(path: &Path) -> Result<Self, String> {
        let dir = path.parent().unwrap_or(Path::new("/"));
        make_folder(dir)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| format!("open {}: {e}", path.display()))?;
        match file.lock() {
            Ok(()) => {}
            // A filesystem with no locks reads and writes fine; refusing
            // it would refuse every run on it for good.
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {}
            Err(e) => return Err(format!("lock {}: {e}", path.display())),
        }
        let (state, good_bytes) = load(path)?;
        let mut journal = Journal { file, state };
        // A last line cut off mid-write announced nothing that was then
        // done. Left in, the next line would be glued to it.
        journal
            .file
            .set_len(good_bytes)
            .map_err(|e| format!("repair {}: {e}", path.display()))?;
        if good_bytes == 0 {
            journal.append(Event::Opened {
                schema: SCHEMA_VERSION,
            })?;
            crate::tag_ops::sync_dir(dir).map_err(|e| format!("flush {}: {e}", dir.display()))?;
        }
        Ok(journal)
    }

    pub fn next_id(&self) -> u64 {
        self.state.next_id
    }

    /// Write `event` through to the disk, then count it.
    pub fn append(&mut self, event: Event) -> Result<(), String> {
        super::store::checkpoint();
        let mut line =
            serde_json::to_vec(&event).map_err(|e| format!("write the dedupe journal: {e}"))?;
        line.push(b'\n');
        self.file
            .write_all(&line)
            .and_then(|()| self.file.sync_data())
            .map_err(|e| format!("write the dedupe journal: {e}"))?;
        super::store::checkpoint();
        self.state.apply(event)
    }
}

/// Make the duplicates folder `dir` if it is missing, but only inside a
/// folder that is there and has something in it: an empty one may be the
/// mount point of a drive that is not mounted, and the copies would be
/// hidden under it once the drive is.
fn make_folder(dir: &Path) -> Result<(), String> {
    if dir.is_dir() {
        return Ok(());
    }
    let parent = dir.parent().unwrap_or(Path::new("/"));
    let in_use = std::fs::read_dir(parent).is_ok_and(|mut entries| entries.next().is_some());
    if !in_use {
        return Err(format!(
            "{} is missing or empty (a drive that is not mounted?), so {} was not made there; make it by hand if it belongs there",
            parent.display(),
            dir.display()
        ));
    }
    std::fs::create_dir(dir).map_err(|e| format!("create {}: {e}", dir.display()))
}

/// The state of the journal at `path`, and how many of its bytes are whole
/// lines.
fn load(path: &Path) -> Result<(State, u64), String> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let whole = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let mut state = State::default();
    for (n, line) in data[..whole].split(|b| *b == b'\n').enumerate() {
        if line.is_empty() {
            continue;
        }
        serde_json::from_slice(line)
            .map_err(|e| e.to_string())
            .and_then(|event| state.apply(event))
            .map_err(|e| {
                format!(
                    "{} cannot be used (line {}: {e}); nothing was moved",
                    path.display(),
                    n + 1
                )
            })?;
    }
    Ok((state, whole as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u64) -> Box<SetAside> {
        Box::new(SetAside {
            id,
            run: 1,
            from: "/m/a".into(),
            at: "/d/a".into(),
            stamp: FileFingerprint {
                mtime_secs: 0,
                size: 0,
            },
            track_id: 7,
            artist: String::new(),
            album: String::new(),
            title: String::new(),
            kept_id: 9,
            kept: "/m/k (2)".into(),
            kept_renamed: None,
            playlists: vec![],
        })
    }

    #[test]
    fn a_kept_file_that_did_not_move_records_no_move() {
        let mut state = State::default();
        for event in [
            Event::Planned { entry: entry(0) },
            Event::KeptRenamed {
                id: 0,
                from: "/m/k (2)".into(),
                to: "/m/k".into(),
            },
            Event::KeptBack { id: 0, moved: None },
        ] {
            state.apply(event).unwrap();
        }
        assert!(state.unsaved.is_empty());
        assert_eq!(state.entries[&0].0.kept_renamed, None);
    }

    #[test]
    fn only_the_run_after_the_last_end_mark_is_unfinished() {
        let mut state = State::default();
        state.apply(Event::Planned { entry: entry(0) }).unwrap();
        state.apply(Event::Done).unwrap();
        state.apply(Event::Planned { entry: entry(1) }).unwrap();
        assert!(state.interrupted);
        assert_eq!(state.since_done, HashSet::from([1]));
    }

    #[test]
    fn the_folder_is_not_made_in_an_empty_folder() {
        let base = std::env::temp_dir().join("zytunes-dedupe-journal-mount");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("mnt")).unwrap();
        let unmounted = base.join("mnt").join("Duplicates");
        assert!(Journal::open(&unmounted.join("j.jsonl")).is_err());
        assert!(!unmounted.exists());
        std::fs::write(base.join("mnt").join("other"), "").unwrap();
        assert!(Journal::open(&unmounted.join("j.jsonl")).is_ok());
        let _ = std::fs::remove_dir_all(&base);
    }
}
