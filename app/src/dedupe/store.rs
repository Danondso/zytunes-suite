//! Move extra copies out of the library, and back.

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use super::find::{Song, SongFile};
use super::journal::{Event, Journal, SetAside, Stage};
use crate::cache::{FileFingerprint, Logger};
use crate::playlist_store::PlaylistStore;
use crate::tag_ops::{
    adopt_folder_spelling, carry_sidecars, move_to_free_name, prune_empty_parents, same_inode,
    sweep_stale_staged,
};
use crate::track_ids::{with_writable_registry, TrackIds};

/// Name of the folder for set-aside copies, beside the library.
const DIR_NAME: &str = "Duplicates";

/// Where copies from `music_dir` go: `configured` (`dedupe_dir`), else
/// `Duplicates` beside the library. `Err` says what to change when that
/// would put them where they are scanned as music, or copy them onto
/// another drive without having been asked to.
pub fn resolve_dir(music_dir: &Path, configured: Option<&str>) -> Result<PathBuf, String> {
    let configured = configured.map(str::trim).filter(|s| !s.is_empty());
    let dir = match configured {
        Some(dir) => PathBuf::from(dir),
        None => music_dir
            .parent()
            .map(|p| p.join(DIR_NAME))
            .ok_or("the music folder has no folder beside it; set dedupe_dir in config.toml")?,
    };
    if !dir.is_absolute() {
        return Err(format!("{} must be an absolute path", dir.display()));
    }
    let (real_dir, real_music) = (resolve_links(&dir), resolve_links(music_dir));
    let inbox = crate::library_layout::default_inbox_dir(&real_music);
    if real_dir.starts_with(&real_music) || inbox.is_some_and(|i| real_dir.starts_with(i)) {
        return Err(format!(
            "{} is inside the music folder or its inbox, so the copies would be picked up as music again; set dedupe_dir to a folder outside",
            dir.display()
        ));
    }
    if real_music.starts_with(&real_dir) {
        return Err(format!(
            "{} holds the music folder itself; set dedupe_dir to a folder of its own",
            dir.display()
        ));
    }
    if configured.is_none() && on_other_drive(&real_dir, &real_music) {
        return Err(format!(
            "{} is on another drive than the music, so setting copies aside would copy them all there; set dedupe_dir to a folder on the same drive (or to this one, if that is meant)",
            dir.display()
        ));
    }
    Ok(dir)
}

/// `path` with the links in the part of it that exists followed.
fn resolve_links(path: &Path) -> PathBuf {
    for dir in path.ancestors() {
        if let Ok(real) = dir.canonicalize() {
            let rest = path.strip_prefix(dir).expect("an ancestor is a prefix");
            return real.components().chain(rest.components()).collect();
        }
    }
    path.to_path_buf()
}

fn on_other_drive(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let device = |p: &Path| {
            p.ancestors()
                .find_map(|dir| std::fs::metadata(dir).ok())
                .map(|m| m.dev())
        };
        device(a) != device(b)
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        false
    }
}

/// What a [`Store::set_aside`] or [`Store::restore`] did.
#[derive(Debug, Default)]
pub struct Outcome {
    /// The entries that moved, in the order they did.
    pub entries: Vec<SetAside>,
    /// Every audio file that moved, kept ones that were renamed included,
    /// in order: a file can move onto a path another has just left.
    pub moves: Vec<(PathBuf, PathBuf)>,
    /// Files left where they were, and why.
    pub skipped: Vec<(PathBuf, String)>,
    /// Cover art and cue sheets that could not follow the audio.
    pub sidecar_errors: Vec<String>,
    /// The run ended early: why. What is in `entries` did move.
    pub stopped: Option<String>,
    /// The files moved and their track IDs could not be saved. The next
    /// run repairs this.
    pub ids_unsaved: Option<String>,
}

impl Outcome {
    /// `(paths to read, paths to drop)` for
    /// [`crate::dirlib::DirectoryLibrary::reread_paths_after`].
    pub fn library_paths(&self, music_dir: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let inside = |p: &&PathBuf| p.starts_with(music_dir);
        (
            self.moves
                .iter()
                .map(|(_, to)| to)
                .filter(inside)
                .cloned()
                .collect(),
            self.moves
                .iter()
                .map(|(from, _)| from)
                .filter(inside)
                .cloned()
                .collect(),
        )
    }

    fn moved(&mut self, ids: &mut TrackIds, from: &Path, to: &Path, id: u64) {
        ids.record_move(from, to, id);
        self.moves.push((from.to_path_buf(), to.to_path_buf()));
    }
}

/// Moves a file to the system trash.
type TrashFn = fn(&Path) -> Result<(), String>;

fn system_trash(path: &Path) -> Result<(), String> {
    trash_stays_on_its_drive(path)?;
    #[allow(unused_mut)]
    let mut trash = trash::TrashContext::default();
    // Finder's default asks for Automation permission, fails over SSH and
    // plays a sound per file.
    #[cfg(target_os = "macos")]
    {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        trash.set_delete_method(DeleteMethod::NsFileManager);
    }
    trash
        .delete(path)
        .map_err(|e| format!("could not move {} to the trash: {e}", path.display()))
}

/// The freedesktop trash falls back to the home trash when a drive's own
/// cannot be used, copying the whole file onto the home drive. Refuse that:
/// the file is on another drive than the home trash, and that drive has no
/// trash folder for this user and none can be made.
#[cfg(target_os = "linux")]
fn trash_stays_on_its_drive(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let device = |p: &Path| {
        p.ancestors()
            .find_map(|a| std::fs::metadata(a).ok())
            .map(|m| m.dev())
    };
    let home_trash = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .map(|d| d.join("Trash"));
    let file_device = device(path);
    if home_trash.as_deref().and_then(device) == file_device {
        return Ok(());
    }
    // The top of the file's drive: the highest folder still on it.
    let topdir = path
        .ancestors()
        .skip(1)
        .find(|a| a.parent().is_none_or(|p| device(p) != file_device))
        .unwrap_or(Path::new("/"));
    // SAFETY: getuid cannot fail and has no preconditions.
    let uid = unsafe { libc::getuid() };
    let shared = topdir.join(".Trash").join(uid.to_string());
    let own = topdir.join(format!(".Trash-{uid}"));
    if shared.is_dir() || own.is_dir() {
        return Ok(());
    }
    std::fs::DirBuilder::new().mode(0o700).create(&own).map_err(|e| {
        format!(
            "{} has no trash folder and none can be made ({e}), so the trash would copy the whole file to the home drive; it stays set aside",
            topdir.display()
        )
    })
}

#[cfg(not(target_os = "linux"))]
fn trash_stays_on_its_drive(_: &Path) -> Result<(), String> {
    Ok(())
}

/// The set-aside copies of one library.
pub struct Store {
    dir: PathBuf,
    trash: TrashFn,
    journal: PathBuf,
    /// As the scan was given it: it names the track-ID registry.
    music_dir: String,
    root: PathBuf,
    log: Logger,
}

impl Store {
    /// `dir` comes from [`resolve_dir`].
    pub fn new(dir: PathBuf, music_dir: &str, log: Logger) -> Self {
        let root: PathBuf = Path::new(music_dir).components().collect();
        Store {
            trash: system_trash,
            journal: super::journal::path_in(&dir, &root),
            dir,
            music_dir: music_dir.to_string(),
            root,
            log,
        }
    }

    /// The same store with another trash, for tests.
    #[cfg(all(test, unix))]
    fn with_trash(self, trash: TrashFn) -> Self {
        Store { trash, ..self }
    }

    /// The copies that can be restored, oldest first.
    pub fn list(&self) -> Result<Vec<SetAside>, String> {
        Ok(Journal::read(&self.journal)?
            .entries
            .into_values()
            .filter(|(entry, stage)| *stage == Stage::Landed && entry.at.is_file())
            .map(|(entry, _)| entry)
            .collect())
    }

    /// Finish the books of a run that was cut off. `true` when there was
    /// one, and the library has to be scanned again. Moves no file.
    pub fn recover(&self) -> Result<bool, String> {
        if !Journal::read(&self.journal)?.interrupted {
            return Ok(false);
        }
        self.session(|_, _, _| Ok(())).map(|_| true)
    }

    /// Set aside every extra of `songs`, which holds only what the user
    /// chose. `playlists` is changed along: the kept copy takes each
    /// extra's place. `on_progress` gets `(done, total)` before each file.
    pub fn set_aside(
        &self,
        songs: &[Song],
        playlists: &mut PlaylistStore,
        on_progress: &mut dyn FnMut(usize, usize) -> ControlFlow<()>,
    ) -> Result<Outcome, String> {
        let keepers: HashSet<&Path> = songs.iter().map(|s| s.keep.path.as_path()).collect();
        let total = songs.iter().map(|s| s.extras.len()).sum();
        let run = crate::playlist::now_unix_ms();
        self.session(|journal, ids, outcome| {
            let mut done = 0;
            let mut cancelled = false;
            for song in songs {
                let mut freed = Vec::new();
                for extra in &song.extras {
                    if on_progress(done, total).is_break() {
                        cancelled = true;
                        break;
                    }
                    done += 1;
                    let copy = &extra.copy;
                    let checked = if keepers.contains(copy.path.as_path()) {
                        Err("it is also the copy to keep of another song".into())
                    } else {
                        self.check(&song.keep, copy)
                    };
                    let relative = match checked {
                        Ok(relative) => relative,
                        Err(why) => {
                            outcome.skipped.push((copy.path.clone(), why));
                            continue;
                        }
                    };
                    // The registry over the library, which may be a scan
                    // older.
                    let id_of = |f: &SongFile| ids.get(&f.path).unwrap_or(f.track.id);
                    let (track_id, kept_id) = (id_of(copy), id_of(&song.keep));
                    let entry = SetAside {
                        id: journal.next_id(),
                        run,
                        from: copy.path.clone(),
                        at: adopt_folder_spelling(&self.dir.join(relative), &self.dir),
                        stamp: copy.stamp,
                        track_id,
                        artist: copy.track.grouping_artist().to_string(),
                        album: copy.track.album.clone(),
                        title: copy.track.name.clone(),
                        kept_id,
                        kept: song.keep.path.clone(),
                        kept_renamed: None,
                        playlists: playlists.plan_fold(track_id, kept_id),
                    };
                    if let Some(entry) = self.move_out(entry, journal, ids, outcome)? {
                        playlists.fold_track(entry.track_id, entry.kept_id);
                        freed.push((entry.from.clone(), entry.id));
                        outcome.entries.push(entry);
                    }
                }
                self.give_plain_name(&song.keep, &freed, journal, ids, outcome)?;
                if cancelled {
                    outcome.stopped = Some("cancelled".into());
                    break;
                }
            }
            self.carry_sidecars(journal, outcome)
        })
    }

    /// Whether `copy` may be set aside for `keep` right now, and its path
    /// below the library.
    fn check(&self, keep: &SongFile, copy: &SongFile) -> Result<PathBuf, String> {
        let unchanged = |f: &SongFile| FileFingerprint::from_path(&f.path) == Some(f.stamp);
        if !unchanged(keep) {
            return Err(format!(
                "the copy to keep is gone or has changed since it was compared: {}",
                keep.path.display()
            ));
        }
        if !unchanged(copy) {
            return Err("it is gone or has changed since it was compared".into());
        }
        // The journal is JSON, which cannot hold such a path, and a move it
        // cannot record is a file the restore cannot find.
        if copy.path.to_str().is_none() || keep.path.to_str().is_none() {
            return Err(
                "its name or the kept copy's is not valid UTF-8, which the journal cannot record"
                    .into(),
            );
        }
        if same_inode(&keep.path, &copy.path) {
            return Err("it is the copy to keep under another name".into());
        }
        // Moving a link would free nothing and may leave it pointing
        // nowhere.
        if copy.path.is_symlink() {
            return Err("it is a symlink".into());
        }
        copy.path
            .strip_prefix(&self.root)
            .map(Path::to_path_buf)
            .map_err(|_| "it is outside the music folder".into())
    }

    /// `Err` only when the journal cannot be written; a file that will not
    /// move is skipped.
    fn move_out(
        &self,
        mut entry: SetAside,
        journal: &mut Journal,
        ids: &mut TrackIds,
        outcome: &mut Outcome,
    ) -> Result<Option<SetAside>, String> {
        let id = entry.id;
        journal.append(Event::Planned {
            entry: Box::new(entry.clone()),
        })?;
        match move_to_free_name(&entry.from, &entry.at) {
            Ok(landed) => {
                outcome.moved(ids, &entry.from, &landed, entry.track_id);
                entry.at = landed.clone();
                journal.append(Event::Landed { id, at: landed })?;
                Ok(Some(entry))
            }
            Err(why) => {
                self.prune(&entry.at);
                outcome.skipped.push((entry.from, why));
                journal.append(Event::NotMoved { id })?;
                Ok(None)
            }
        }
    }

    /// When the kept copy is `Song (2)` and `Song` has just been set aside,
    /// it is `Song` now.
    fn give_plain_name(
        &self,
        keep: &SongFile,
        freed: &[(PathBuf, u64)],
        journal: &mut Journal,
        ids: &mut TrackIds,
        outcome: &mut Outcome,
    ) -> Result<(), String> {
        let Some(plain) = keep.plain_path() else {
            return Ok(());
        };
        let Some((_, id)) = freed.iter().find(|(path, _)| *path == plain) else {
            return Ok(());
        };
        if plain.exists() {
            return Ok(());
        }
        let kept_id = ids.get(&keep.path).unwrap_or(keep.track.id);
        journal.append(Event::KeptRenamed {
            id: *id,
            from: keep.path.clone(),
            to: plain.clone(),
        })?;
        match move_to_free_name(&keep.path, &plain) {
            Ok(landed) if landed == plain => {
                outcome.moved(ids, &keep.path, &plain, kept_id);
                if let Some(entry) = outcome.entries.iter_mut().find(|e| e.id == *id) {
                    entry.kept_renamed = Some((keep.path.clone(), plain));
                }
            }
            // The numbered name is a blemish, not a failure.
            other => {
                let moved = other.ok().map(|landed| {
                    outcome.moved(ids, &keep.path, &landed, kept_id);
                    (keep.path.clone(), landed)
                });
                journal.append(Event::KeptBack { id: *id, moved })?;
            }
        }
        Ok(())
    }

    /// Cover art and cue sheets follow when a folder has no audio left.
    fn carry_sidecars(&self, journal: &mut Journal, outcome: &mut Outcome) -> Result<(), String> {
        let left: HashMap<PathBuf, PathBuf> = outcome
            .entries
            .iter()
            .map(|e| (e.from.clone(), e.at.clone()))
            .collect();
        // Each move is written down as soon as it is made, so a run cut off
        // halfway still knows where every moved cover went.
        let mut failed = None;
        let mut unrecorded = Vec::new();
        let carried = carry_sidecars(&left, &self.root, &mut |from, to| {
            // Not a path JSON can hold: it is safe where it is, it just
            // cannot be put back for the user.
            if from.to_str().is_none() || to.to_str().is_none() {
                unrecorded.push(format!(
                    "{} was moved to {} and has to be put back by hand",
                    from.display(),
                    to.display()
                ));
            } else if failed.is_none() {
                let event = Event::Sidecar {
                    from: from.to_path_buf(),
                    to: to.to_path_buf(),
                };
                failed = journal.append(event).err();
            }
        });
        outcome.sidecar_errors.extend(carried.errors);
        outcome.sidecar_errors.extend(unrecorded);
        failed.map_or(Ok(()), Err)
    }

    /// Send the entries `wanted` to the system trash, and the cover art
    /// that sat beside them once nothing set aside from that folder is
    /// left. Never unlinks: a file the trash will not take stays. An entry
    /// whose kept copy is no longer in the library is left too, since it
    /// may be the last copy of its song.
    pub fn delete(&self, wanted: &[u64]) -> Result<Outcome, String> {
        self.session(|journal, ids, outcome| {
            let entries: Vec<SetAside> = journal
                .state
                .entries
                .values()
                .filter(|(e, stage)| wanted.contains(&e.id) && *stage == Stage::Landed)
                .map(|(e, _)| e.clone())
                .collect();
            for entry in entries {
                let kept = ids.path_of(entry.kept_id).map(PathBuf::from);
                let kept_there = kept
                    .as_deref()
                    .is_some_and(|k| k.starts_with(&self.root) && k.is_file());
                let why = if !entry.at.starts_with(&self.dir) {
                    Some("it is not in the duplicates folder".to_string())
                } else if FileFingerprint::from_path(&entry.at) != Some(entry.stamp) {
                    // Another file now at that name is not the copy that was
                    // checked against its kept one.
                    Some("it is not the file that was set aside there".to_string())
                } else if !kept_there {
                    Some(
                        "the copy kept in its place is no longer in the library, so this may be the last copy; restore it instead"
                            .to_string(),
                    )
                } else {
                    (self.trash)(&entry.at).err()
                };
                if let Some(why) = why {
                    outcome.skipped.push((entry.at, why));
                    continue;
                }
                let at = entry.at.to_string_lossy().into_owned();
                ids.retain(|path| path != at);
                journal.append(Event::Deleted { id: entry.id })?;
                self.prune(&entry.at);
                outcome.entries.push(entry);
            }
            self.trash_orphaned_sidecars(journal, outcome)
        })
    }

    /// Cover art whose folder has nothing set aside from it left, and so
    /// would never go back.
    fn trash_orphaned_sidecars(
        &self,
        journal: &mut Journal,
        outcome: &mut Outcome,
    ) -> Result<(), String> {
        let folder = |e: &SetAside| e.from.parent().map(Path::to_path_buf);
        let deleted: Vec<PathBuf> = outcome.entries.iter().filter_map(folder).collect();
        let remaining: Vec<PathBuf> = journal
            .state
            .entries
            .values()
            .filter_map(|(e, _)| folder(e))
            .collect();
        // Only the covers of the folders this delete emptied, and never one
        // whose album is back in the library (its return failed): that one
        // belongs with the music, not in the trash.
        let orphaned: Vec<(PathBuf, PathBuf)> = journal
            .state
            .sidecars
            .iter()
            .filter(|(from, _)| {
                deleted.iter().any(|dir| sidecar_of(from, dir))
                    && !remaining.iter().any(|dir| sidecar_of(from, dir))
                    && !from.parent().is_some_and(holds_audio)
            })
            .cloned()
            .collect();
        for (_, to) in orphaned {
            if to.exists() {
                if let Err(why) = (self.trash)(&to) {
                    outcome.sidecar_errors.push(why);
                    continue;
                }
                self.prune(&to);
            }
            journal.append(Event::SidecarGone { to })?;
        }
        Ok(())
    }

    /// Put the entries `wanted` back where they were, or beside whatever is
    /// there now. `playlists` is changed along.
    pub fn restore(
        &self,
        wanted: &[u64],
        playlists: &mut PlaylistStore,
    ) -> Result<Outcome, String> {
        self.session(|journal, ids, outcome| {
            // Last out, first back: a later entry's playlist places are
            // relative to what earlier ones left.
            let entries: Vec<SetAside> = journal
                .state
                .entries
                .values()
                .rev()
                .filter(|(e, stage)| wanted.contains(&e.id) && *stage == Stage::Landed)
                .map(|(e, _)| e.clone())
                .collect();
            for mut entry in entries {
                if !entry.at.is_file() {
                    let why = "it is no longer in the duplicates folder".into();
                    outcome.skipped.push((entry.at, why));
                    continue;
                }
                self.take_back_plain_name(&entry, journal, ids, outcome)?;
                journal.append(Event::Restoring { id: entry.id })?;
                // The folder may be gone and back under another case
                // (filing made `Dirt` after `dirt` emptied): go into the
                // one there, under the name the library will list.
                let back = adopt_folder_spelling(&entry.from, &self.root);
                match move_to_free_name(&entry.at, &back) {
                    Ok(landed) => {
                        outcome.moved(ids, &entry.at, &landed, entry.track_id);
                        journal.append(Event::Restored {
                            id: entry.id,
                            to: landed.clone(),
                        })?;
                        playlists.unfold_track(entry.track_id, entry.kept_id, &entry.playlists);
                        self.prune(&entry.at);
                        entry.at = landed;
                        outcome.entries.push(entry);
                    }
                    Err(why) => {
                        let at = entry.at.clone();
                        journal.append(Event::Landed { id: entry.id, at })?;
                        prune_empty_parents(entry.from.parent().unwrap_or(&self.root), &self.root);
                        outcome.skipped.push((entry.at, why));
                    }
                }
            }
            self.return_sidecars(journal, outcome)
        })
    }

    /// The kept file gives up the name it took from `entry`, unless it has
    /// moved on since.
    fn take_back_plain_name(
        &self,
        entry: &SetAside,
        journal: &mut Journal,
        ids: &mut TrackIds,
        outcome: &mut Outcome,
    ) -> Result<(), String> {
        let Some((numbered, plain)) = &entry.kept_renamed else {
            return Ok(());
        };
        let mut moved = None;
        if ids.get(plain) == Some(entry.kept_id) && plain.is_file() && !numbered.exists() {
            if let Ok(landed) = move_to_free_name(plain, numbered) {
                outcome.moved(ids, plain, &landed, entry.kept_id);
                moved = Some((plain.clone(), landed));
            }
        }
        journal.append(Event::KeptBack {
            id: entry.id,
            moved,
        })
    }

    /// Sidecars go back once audio is back in the folder they sat in, or
    /// in one below or above it.
    fn return_sidecars(&self, journal: &mut Journal, outcome: &mut Outcome) -> Result<(), String> {
        let folders: Vec<&Path> = outcome
            .entries
            .iter()
            .filter_map(|e| e.from.parent())
            .collect();
        let (back, _): (Vec<_>, Vec<_>) = journal
            .state
            .sidecars
            .clone()
            .into_iter()
            .partition(|(from, _)| folders.iter().any(|dir| sidecar_of(from, dir)));
        for (from, to) in back {
            if !to.exists() {
                journal.append(Event::SidecarBack { to })?;
                continue;
            }
            match move_to_free_name(&to, &adopt_folder_spelling(&from, &self.root)) {
                Ok(_) => {
                    self.prune(&to);
                    journal.append(Event::SidecarBack { to })?;
                }
                Err(why) => outcome.sidecar_errors.push(why),
            }
        }
        Ok(())
    }

    /// Remove the folders `path` left empty in the duplicates folder.
    fn prune(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            prune_empty_parents(parent, &self.dir);
        }
    }

    /// Run `work` with the journal and the track IDs, both locked against
    /// another zytunes, both repaired first if the last run was cut off.
    ///
    /// The registry is proven writable before anything moves. An `Err` from
    /// `work` (the journal could not be written) ends the run; what it did
    /// until then is in the [`Outcome`], and the journal is left without
    /// its end mark so the next run looks the files over.
    fn session(
        &self,
        work: impl FnOnce(&mut Journal, &mut TrackIds, &mut Outcome) -> Result<(), String>,
    ) -> Result<Outcome, String> {
        // A volume that is not mounted: making folders at its mount point
        // would hide them once it is.
        if !self.root.is_dir() {
            return Err(format!("{} is not there", self.root.display()));
        }
        let ((journal, mut outcome), saved) =
            with_writable_registry(&self.music_dir, &self.log, |ids| {
                let mut journal = Journal::open(&self.journal)?;
                if journal.state.interrupted {
                    self.repair(&mut journal, ids)?;
                }
                let mut outcome = Outcome::default();
                let finished = work(&mut journal, ids, &mut outcome);
                Ok::<_, String>(match finished {
                    Ok(()) => (Some(journal), outcome),
                    Err(why) => {
                        outcome.stopped = Some(why);
                        (None, outcome)
                    }
                })
            })
            .and_then(|(result, saved)| result.map(|r| (r, saved)))?;
        checkpoint();
        match (saved, journal) {
            (Err(why), _) => outcome.ids_unsaved = Some(why),
            (Ok(()), Some(mut journal)) if journal.state.interrupted => {
                if let Err(why) = journal.append(Event::Done) {
                    (self.log)(&format!(
                        "dedupe: {why}; the next run checks this one again"
                    ));
                }
            }
            _ => {}
        }
        Ok(outcome)
    }

    /// Work out from the files how far a run got that was cut off, and
    /// bring the journal and the track IDs up to that. A scan may have run
    /// in between and handed the moved files' paths to others.
    fn repair(&self, journal: &mut Journal, ids: &mut TrackIds) -> Result<(), String> {
        (self.log)("dedupe: the last run was cut off; checking where its files are");
        for (from, to, id) in &journal.state.unsaved {
            if to.is_file() {
                ids.record_move(from, to, *id);
            }
        }
        // Files that finished runs set aside are not the cut-off run's to claim.
        let mut taken: HashSet<PathBuf> = journal
            .state
            .entries
            .values()
            .filter(|(_, stage)| *stage == Stage::Landed)
            .map(|(entry, _)| entry.at.clone())
            .collect();
        let entries: Vec<(SetAside, Stage)> = journal
            .state
            .entries
            .values()
            .filter(|(entry, _)| journal.state.since_done.contains(&entry.id))
            .cloned()
            .collect();
        for (entry, stage) in entries {
            let id = entry.id;
            let is_it = |p: &Path| FileFingerprint::from_path(p) == Some(entry.stamp);
            match stage {
                Stage::Landed => {
                    if entry.at.is_file() {
                        ids.record_move(&entry.from, &entry.at, entry.track_id);
                    }
                }
                Stage::Planned => {
                    if let Some(dir) = entry.at.parent() {
                        sweep_stale_staged(dir);
                    }
                    let landed = numbered_names(&entry.at).find(|p| is_it(p) && !taken.contains(p));
                    match landed {
                        Some(at) if same_inode(&at, &entry.from) => {
                            // Linked at the new name and not yet gone from
                            // the old one: the move did not happen.
                            let _ = std::fs::remove_file(&at);
                            self.prune(&at);
                            journal.append(Event::NotMoved { id })?;
                        }
                        Some(at) if !is_it(&entry.from) => {
                            ids.record_move(&entry.from, &at, entry.track_id);
                            taken.insert(at.clone());
                            journal.append(Event::Landed { id, at })?;
                        }
                        leftover => {
                            if let Some(copy) = leftover {
                                (self.log)(&format!(
                                    "dedupe: {} is a second copy of {}, left by the run that was cut off",
                                    copy.display(),
                                    entry.from.display()
                                ));
                            }
                            journal.append(Event::NotMoved { id })?;
                        }
                    }
                }
                Stage::Restoring => {
                    // The kept copy can have the same size and time.
                    let from = adopt_folder_spelling(&entry.from, &self.root);
                    let back = numbered_names(&from)
                        .find(|p| is_it(p) && ids.get(p) != Some(entry.kept_id));
                    match back {
                        Some(back) if same_inode(&back, &entry.at) => {
                            let _ = std::fs::remove_file(&back);
                            let at = entry.at.clone();
                            journal.append(Event::Landed { id, at })?;
                        }
                        Some(back) if !entry.at.is_file() => {
                            ids.record_move(&entry.at, &back, entry.track_id);
                            journal.append(Event::Restored { id, to: back })?;
                        }
                        _ => {
                            let at = entry.at.clone();
                            journal.append(Event::Landed { id, at })?;
                        }
                    }
                }
            }
            if let Some((numbered, plain)) = &entry.kept_renamed {
                let not_renamed = match (numbered.is_file(), plain.is_file()) {
                    // Linked at the plain name, not yet gone from its own.
                    (true, true) if same_inode(numbered, plain) => {
                        let _ = std::fs::remove_file(plain);
                        true
                    }
                    (true, false) => true,
                    (false, true) => {
                        ids.record_move(numbered, plain, entry.kept_id);
                        false
                    }
                    // Two files, and nothing says which is the kept one:
                    // leave the IDs as the last saved registry has them.
                    (true, true) | (false, false) => false,
                };
                // A restore takes the entry, and this with it.
                if not_renamed && journal.state.entries.contains_key(&id) {
                    ids.record_move(plain, numbered, entry.kept_id);
                    journal.append(Event::KeptBack { id, moved: None })?;
                }
            }
        }
        Ok(())
    }
}

/// Whether there is audio in `dir` itself.
fn holds_audio(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| crate::dirlib::is_audio_file(&e.path()))
    })
}

/// Whether the sidecar that was at `from` sat beside audio in `dir`: in
/// it, below it (`Scans/`), or above it (a cover above `CD1`).
fn sidecar_of(from: &Path, dir: &Path) -> bool {
    from.starts_with(dir) || from.parent().is_some_and(|p| dir.starts_with(p))
}

/// `path`, then its numbered siblings, as far as they exist without a gap.
fn numbered_names(path: &Path) -> impl Iterator<Item = PathBuf> {
    let stem = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let ext = path.extension().map(|e| e.to_string_lossy().into_owned());
    let path = path.to_path_buf();
    (1u32..)
        .map(move |n| match (n, &ext) {
            (1, _) => path.clone(),
            (n, Some(ext)) => path.with_file_name(format!("{stem} ({n}).{ext}")),
            (n, None) => path.with_file_name(format!("{stem} ({n})")),
        })
        .take_while(|p| p.exists())
}

/// A point where a test can have the process die.
#[cfg(not(all(test, unix)))]
pub(super) fn checkpoint() {}

#[cfg(all(test, unix))]
pub(super) use tests::checkpoint;
#[cfg(all(test, unix))]
pub(crate) use tests::{song, song_file};

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::dedupe::find::Extra;
    use crate::dirlib::{DirectoryLibrary, ScanOptions};
    use crate::library::{MusicLibrary, Track};
    use crate::playlist::Playlist;
    use crate::test_audio::write_sine_wav;
    use std::cell::Cell;
    use std::collections::BTreeMap;

    thread_local! {
        static DIE_AT: Cell<Option<usize>> = const { Cell::new(None) };
    }

    pub(crate) fn checkpoint() {
        DIE_AT.with(|left| match left.get() {
            Some(0) => {
                left.set(None);
                panic!("killed at a checkpoint");
            }
            Some(n) => left.set(Some(n - 1)),
            None => {}
        });
    }

    /// Run `f`, killed at its `n`th checkpoint. `true` when it got that far.
    fn killed_at(n: usize, f: impl FnOnce()) -> bool {
        DIE_AT.with(|left| left.set(Some(n)));
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err();
        DIE_AT.with(|left| left.set(None));
        died
    }

    struct Fixture {
        base: PathBuf,
        root: PathBuf,
        store: Store,
    }

    const EXTRA: &str = "Artist/Album/01 - Song.wav";
    const KEPT: &str = "Artist/Album/01 - Song (2).wav";
    const ELSEWHERE: &str = "Artist/Album mp3/01 Song.wav";

    impl Fixture {
        /// Three copies of one song: the one to keep has the numbered name,
        /// and one is alone in a folder with a cover. All have one size and
        /// time, so nothing can tell them apart by those.
        fn new(name: &str) -> Self {
            let base = std::env::temp_dir().join("zytunes-dedupe-store").join(name);
            let _ = std::fs::remove_dir_all(&base);
            let root = base.join("Music");
            let time = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1 << 30);
            for file in [EXTRA, KEPT, ELSEWHERE, "Artist/Album/02 - Other.wav"] {
                let path = root.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                write_sine_wav(&path, 1);
                let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
                file.set_modified(time).unwrap();
            }
            std::fs::write(root.join("Artist/Album mp3/cover.jpg"), "cover").unwrap();
            std::fs::create_dir(root.join("Artist/Album mp3/Scans")).unwrap();
            std::fs::write(root.join("Artist/Album mp3/Scans/back.png"), "back").unwrap();
            crate::track_ids::forget(root.to_str().unwrap());
            crate::cache::forget_dirlib_cache(root.to_str().unwrap());
            let dir = resolve_dir(&root, None).unwrap();
            let store = Store::new(dir, root.to_str().unwrap(), std::sync::Arc::new(|_| {}))
                .with_trash(fake_trash);
            Fixture { base, root, store }
        }

        fn scan(&self) -> DirectoryLibrary {
            let options = ScanOptions {
                fingerprint: false,
                log: std::sync::Arc::new(|_: &str| {}),
            };
            let root = self.root.to_str().unwrap();
            DirectoryLibrary::scan_with_options(root, options, |_| {}).unwrap()
        }

        fn ids(&self) -> BTreeMap<PathBuf, u64> {
            self.scan()
                .all_tracks()
                .map(|t| (PathBuf::from(t.location.as_ref().unwrap()), t.id))
                .collect()
        }

        fn file(&self, name: &str) -> SongFile {
            let path = self.root.join(name);
            let lib = self.scan();
            let track = lib.track_by_location(path.to_str().unwrap()).unwrap();
            song_file(track.clone())
        }

        fn song(&self) -> Song {
            song(
                self.file(KEPT),
                vec![self.file(EXTRA), self.file(ELSEWHERE)],
            )
        }

        fn set_aside(&self, song: Song, playlists: &mut PlaylistStore) -> Outcome {
            self.store
                .set_aside(&[song], playlists, &mut |_, _| ControlFlow::Continue(()))
                .unwrap()
        }

        fn restore_all(&self, playlists: &mut PlaylistStore) -> Outcome {
            let all: Vec<u64> = self.store.list().unwrap().iter().map(|e| e.id).collect();
            self.store.restore(&all, playlists).unwrap()
        }

        /// Every file but the journal: path below the base → inode.
        fn tree(&self) -> BTreeMap<PathBuf, u64> {
            use std::os::unix::fs::MetadataExt;
            fn walk(dir: &Path, base: &Path, out: &mut BTreeMap<PathBuf, u64>) {
                for entry in std::fs::read_dir(dir).unwrap().flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        walk(&path, base, out);
                    } else if path.extension().unwrap() != "jsonl" {
                        let name = path.strip_prefix(base).unwrap().to_path_buf();
                        out.insert(name, entry.metadata().unwrap().ino());
                    }
                }
            }
            let mut out = BTreeMap::new();
            walk(&self.base, &self.base, &mut out);
            out
        }

        fn forget(self) {
            crate::track_ids::forget(self.root.to_str().unwrap());
            crate::cache::forget_dirlib_cache(self.root.to_str().unwrap());
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    /// Stands in for the system trash: moves the file under one folder in
    /// the temp dir, never the user's trash.
    fn fake_trash(path: &Path) -> Result<(), String> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let bin = std::env::temp_dir().join("zytunes-dedupe-trash");
        std::fs::create_dir_all(&bin).unwrap();
        let n = N.fetch_add(1, Ordering::Relaxed);
        let name = format!("{}-{n}", std::process::id());
        std::fs::rename(path, bin.join(name)).map_err(|e| e.to_string())
    }

    fn refusing_trash(_: &Path) -> Result<(), String> {
        Err("the trash is full".into())
    }

    pub(crate) fn song_file(track: Track) -> SongFile {
        let path = PathBuf::from(track.location.clone().unwrap());
        SongFile {
            stamp: FileFingerprint::from_path(&path).unwrap(),
            track,
            path,
            audio: None,
            has_art: false,
        }
    }

    pub(crate) fn song(keep: SongFile, extras: Vec<SongFile>) -> Song {
        Song {
            keep,
            extras: extras
                .into_iter()
                .map(|copy| Extra {
                    copy,
                    similarity: None,
                    doubts: vec![],
                    kept_lacks: vec![],
                })
                .collect(),
        }
    }

    #[test]
    fn setting_aside_and_restoring_leaves_everything_as_it_was() {
        let f = Fixture::new("round-trip");
        let (tree, ids) = (f.tree(), f.ids());
        let song = f.song();
        let id = |name: &str| ids[&f.root.join(name)];
        let mut playlists = PlaylistStore::new();
        let mut both = Playlist::new_manual("both");
        both.track_ids = vec![id(EXTRA), 7, id(KEPT), id(ELSEWHERE)];
        let mut neither_kept = Playlist::new_manual("neither kept");
        neither_kept.track_ids = vec![id(ELSEWHERE), 7, id(EXTRA)];
        playlists.add(both);
        playlists.add(neither_kept);
        let lists = |p: &PlaylistStore| -> Vec<Vec<u64>> {
            p.playlists().iter().map(|p| p.track_ids.clone()).collect()
        };
        let playlists_before = lists(&playlists);

        let out = f.set_aside(song, &mut playlists);
        assert_eq!(out.entries.len(), 2, "{out:#?}");
        assert!(out.skipped.is_empty() && out.sidecar_errors.is_empty() && out.stopped.is_none());
        let aside = f.tree();
        let names: Vec<&str> = aside.keys().map(|p| p.to_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "Duplicates/Artist/Album/01 - Song.wav",
                "Duplicates/Artist/Album mp3/01 Song.wav",
                "Duplicates/Artist/Album mp3/Scans/back.png",
                "Duplicates/Artist/Album mp3/cover.jpg",
                "Music/Artist/Album/01 - Song.wav",
                "Music/Artist/Album/02 - Other.wav",
            ]
        );
        // The kept file took the plain name and its own ID with it.
        assert_eq!(f.ids()[&f.root.join(EXTRA)], id(KEPT));
        assert!(!f.root.join("Artist/Album mp3").exists());
        let kept = id(KEPT);
        assert_eq!(lists(&playlists), [vec![7, kept], vec![7, kept]]);

        // The reread the app does sees what a full scan sees.
        let (reread, vacated) = out.library_paths(&f.root);
        let root = f.root.to_str().unwrap();
        let log: Logger = std::sync::Arc::new(|_| {});
        let lib = DirectoryLibrary::reread_paths_after(root, &reread, &vacated, false, &log);
        assert_eq!(lib.unwrap().track_count(), 2);

        let out = f.restore_all(&mut playlists);
        assert!(
            out.skipped.is_empty() && out.sidecar_errors.is_empty(),
            "{out:#?}"
        );
        assert_eq!(f.tree(), tree);
        assert_eq!(f.ids(), ids);
        assert_eq!(lists(&playlists), playlists_before);
        assert!(f.store.list().unwrap().is_empty());
        f.forget();
    }

    /// Kill the process at every point of a run, with and without a scan
    /// before the repair. Whatever was reached, the files are all there and
    /// restoring gives the library back.
    #[test]
    fn a_run_killed_anywhere_is_repaired_and_undone() {
        for scan_first in [false, true] {
            for during_restore in [false, true] {
                let mut points = 0;
                for n in 0.. {
                    let at = format!("restore {during_restore}, scan {scan_first}, point {n}");
                    let f = Fixture::new("killed");
                    let (tree, ids) = (f.tree(), f.ids());
                    let song = f.song();
                    let mut none = PlaylistStore::new();
                    let died = if during_restore {
                        f.set_aside(song, &mut none);
                        killed_at(n, || drop(f.restore_all(&mut PlaylistStore::new())))
                    } else {
                        killed_at(n, || drop(f.set_aside(song, &mut none)))
                    };
                    let count = |t: &BTreeMap<PathBuf, u64>| {
                        let mut inodes: Vec<u64> = t.values().copied().collect();
                        inodes.sort();
                        inodes
                    };
                    assert_eq!(count(&f.tree()), count(&tree), "{at}: a file is gone");
                    if scan_first {
                        f.scan();
                    }
                    f.store.recover().unwrap_or_else(|e| panic!("{at}: {e}"));
                    assert!(!f.store.recover().unwrap(), "{at}: repaired twice");
                    let out = f.restore_all(&mut none);
                    assert!(out.skipped.is_empty(), "{at}: {out:#?}");

                    // A cover whose move was not yet written down stays
                    // with the duplicates; the audio is all back.
                    let audio = |t: BTreeMap<PathBuf, u64>| -> Vec<_> {
                        t.into_iter()
                            .filter(|(p, _)| p.extension().unwrap() == "wav")
                            .collect()
                    };
                    assert_eq!(count(&f.tree()), count(&tree), "{at}");
                    assert_eq!(audio(f.tree()), audio(tree), "{at}");
                    assert_eq!(f.ids(), ids, "{at}");
                    f.forget();
                    if !died {
                        points = n;
                        break;
                    }
                }
                assert!(points > 10, "only {points} points were reached");
            }
        }
    }

    #[test]
    fn repairing_a_cut_off_run_leaves_finished_runs_alone() {
        // A finished run gave the kept copy the plain name, and a newer
        // file was filed at the numbered name since. A later run that is
        // cut off must not hand the kept copy's ID to that newcomer.
        let f = Fixture::new("repair-scope");
        let kept_id = f.ids()[&f.root.join(KEPT)];
        f.set_aside(
            song(f.file(KEPT), vec![f.file(EXTRA)]),
            &mut PlaylistStore::new(),
        );
        assert_eq!(f.ids()[&f.root.join(EXTRA)], kept_id);
        write_sine_wav(&f.root.join(KEPT), 2);
        let next = song(f.file(EXTRA), vec![f.file(ELSEWHERE)]);
        assert!(killed_at(3, || drop(
            f.set_aside(next, &mut PlaylistStore::new())
        )));
        assert!(f.store.recover().unwrap());
        let ids = f.ids();
        assert_eq!(
            ids[&f.root.join(EXTRA)],
            kept_id,
            "the kept copy keeps its ID"
        );
        assert_ne!(ids[&f.root.join(KEPT)], kept_id, "the newcomer has its own");
        f.forget();
    }

    // macOS (APFS) refuses such a name outright, so it cannot arise there.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_the_journal_cannot_hold_is_skipped_not_fatal() {
        use std::os::unix::ffi::OsStrExt;
        let f = Fixture::new("non-utf8");
        let odd = f
            .root
            .join("Artist/Album")
            .join(std::ffi::OsStr::from_bytes(b"01 - Song \xff.wav"));
        std::fs::copy(f.root.join(ELSEWHERE), &odd).unwrap();
        let copy = SongFile {
            track: Track::default(),
            stamp: FileFingerprint::from_path(&odd).unwrap(),
            path: odd.clone(),
            audio: None,
            has_art: false,
        };
        let out = f.set_aside(
            song(f.file(KEPT), vec![copy, f.file(EXTRA)]),
            &mut PlaylistStore::new(),
        );
        assert_eq!(out.entries.len(), 1, "the rest of the run goes on");
        assert!(out.skipped[0].1.contains("UTF-8"), "{out:#?}");
        assert!(odd.exists());
        f.forget();
    }

    #[test]
    fn a_move_cut_off_between_its_two_names_did_not_happen() {
        let f = Fixture::new("two-names");
        let tree = f.tree();
        let song = f.song();
        // Dies right after the first intent is written.
        assert!(killed_at(3, || drop(
            f.set_aside(song, &mut PlaylistStore::new())
        )));
        assert_eq!(f.tree(), tree, "the kill came after a move");
        let half = f.base.join("Duplicates").join(EXTRA);
        std::fs::create_dir_all(half.parent().unwrap()).unwrap();
        std::fs::hard_link(f.root.join(EXTRA), &half).unwrap();
        assert!(f.store.recover().unwrap());
        assert_eq!(f.tree(), tree);
        assert!(f.store.list().unwrap().is_empty());
        f.forget();
    }

    #[test]
    fn a_restore_goes_into_the_folder_spelling_now_on_disk() {
        // Set aside, its folder emptied and removed, then made again under
        // another case by filing: the restore lands in that folder, under
        // the path a scan lists.
        let f = Fixture::new("restore-spelling");
        let song = song(f.file(KEPT), vec![f.file(ELSEWHERE)]);
        f.set_aside(song, &mut PlaylistStore::new());
        assert!(!f.root.join("Artist/Album mp3").exists());
        let respelled = f.root.join("Artist/ALBUM MP3");
        std::fs::create_dir(&respelled).unwrap();
        std::fs::write(respelled.join("other.txt"), "").unwrap();
        let out = f.restore_all(&mut PlaylistStore::new());
        assert_eq!(out.entries[0].at, respelled.join("01 Song.wav"));
        assert!(f.ids().contains_key(&respelled.join("01 Song.wav")));
        f.forget();
    }

    #[test]
    fn deleting_sends_copies_and_their_orphaned_covers_to_the_trash() {
        let f = Fixture::new("delete");
        let ids = f.ids();
        f.set_aside(f.song(), &mut PlaylistStore::new());
        let library = |f: &Fixture| -> Vec<PathBuf> {
            f.tree()
                .into_keys()
                .filter(|p| p.starts_with("Music"))
                .collect()
        };
        let before = library(&f);
        let entries = f.store.list().unwrap();
        let elsewhere = entries
            .iter()
            .find(|e| e.from.ends_with(ELSEWHERE))
            .unwrap();
        let out = f.store.delete(&[elsewhere.id]).unwrap();
        assert_eq!(out.entries.len(), 1);
        assert!(
            out.skipped.is_empty() && out.sidecar_errors.is_empty(),
            "{out:#?}"
        );
        // The copy, its cover and its scans are gone, folder and all.
        let left: Vec<PathBuf> = f
            .tree()
            .into_keys()
            .filter(|p| p.starts_with("Duplicates"))
            .collect();
        assert_eq!(
            left,
            [PathBuf::from("Duplicates/Artist/Album/01 - Song.wav")]
        );
        assert_eq!(library(&f), before, "the library is untouched");
        // Its track ID is dropped; the other copy can still come back.
        let root = f.root.to_str().unwrap();
        let log: Logger = std::sync::Arc::new(|_| {});
        let held = crate::track_ids::with_registry(root, &log, |ids| {
            ids.path_of(elsewhere.track_id).map(str::to_string)
        });
        assert_eq!(held.unwrap(), None);
        let out = f.restore_all(&mut PlaylistStore::new());
        assert_eq!(out.entries.len(), 1);
        let now = f.ids();
        for name in [KEPT, EXTRA] {
            assert_eq!(now[&f.root.join(name)], ids[&f.root.join(name)], "{name}");
        }
        assert!(f.store.list().unwrap().is_empty());
        f.forget();
    }

    #[test]
    fn only_the_file_that_was_set_aside_is_deleted() {
        let f = Fixture::new("delete-other-file");
        f.set_aside(
            song(f.file(KEPT), vec![f.file(ELSEWHERE)]),
            &mut PlaylistStore::new(),
        );
        let entry = f.store.list().unwrap().remove(0);
        std::fs::write(&entry.at, "another file under that name").unwrap();
        let out = f.store.delete(&[entry.id]).unwrap();
        assert!(out.entries.is_empty());
        assert!(out.skipped[0].1.contains("not the file"), "{out:#?}");
        assert!(entry.at.exists());
        f.forget();
    }

    #[test]
    fn a_cover_whose_album_is_back_is_never_trashed() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if std::fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0) {
            return; // root ignores the read-only folder this needs
        }
        let f = Fixture::new("delete-cover-scope");
        f.set_aside(
            song(f.file(KEPT), vec![f.file(ELSEWHERE)]),
            &mut PlaylistStore::new(),
        );
        // The scan cannot go back: its folder is read-only.
        let scans = f.base.join("Duplicates/Artist/Album mp3/Scans");
        let lock = |mode| std::fs::set_permissions(&scans, std::fs::Permissions::from_mode(mode));
        lock(0o555).unwrap();
        let out = f.restore_all(&mut PlaylistStore::new());
        assert_eq!(out.sidecar_errors.len(), 1, "{out:#?}");
        lock(0o755).unwrap();
        // An unrelated copy is set aside and deleted.
        f.set_aside(
            song(f.file(KEPT), vec![f.file(EXTRA)]),
            &mut PlaylistStore::new(),
        );
        let all: Vec<u64> = f.store.list().unwrap().iter().map(|e| e.id).collect();
        let out = f.store.delete(&all).unwrap();
        assert_eq!(out.entries.len(), 1, "{out:#?}");
        assert!(
            scans.join("back.png").exists(),
            "its album is in the library"
        );
        f.forget();
    }

    #[test]
    fn a_copy_whose_kept_one_is_gone_is_not_deleted() {
        let f = Fixture::new("delete-last-copy");
        f.set_aside(
            song(f.file(KEPT), vec![f.file(ELSEWHERE)]),
            &mut PlaylistStore::new(),
        );
        std::fs::remove_file(f.root.join(KEPT)).unwrap();
        let tree = f.tree();
        let all: Vec<u64> = f.store.list().unwrap().iter().map(|e| e.id).collect();
        let out = f.store.delete(&all).unwrap();
        assert!(out.entries.is_empty());
        assert!(out.skipped[0].1.contains("last copy"), "{out:#?}");
        assert_eq!(f.tree(), tree);
        assert_eq!(f.store.list().unwrap().len(), 1);
        f.forget();
    }

    #[test]
    fn a_file_the_trash_refuses_stays_set_aside() {
        let f = Fixture::new("delete-refused");
        f.set_aside(f.song(), &mut PlaylistStore::new());
        let tree = f.tree();
        let store = Store::new(
            f.store.dir.clone(),
            f.root.to_str().unwrap(),
            std::sync::Arc::new(|_| {}),
        )
        .with_trash(refusing_trash);
        let all: Vec<u64> = store.list().unwrap().iter().map(|e| e.id).collect();
        let out = store.delete(&all).unwrap();
        assert!(out.entries.is_empty());
        assert_eq!(out.skipped.len(), 2);
        assert_eq!(f.tree(), tree, "nothing was unlinked instead");
        assert_eq!(store.list().unwrap().len(), 2);
        f.forget();
    }

    #[test]
    fn a_copy_is_only_set_aside_while_the_kept_one_is_there_unchanged() {
        for (name, break_it) in [
            (
                "kept-gone",
                (|p| std::fs::remove_file(p).unwrap()) as fn(&Path),
            ),
            ("kept-changed", |p| std::fs::write(p, "other").unwrap()),
        ] {
            let f = Fixture::new(name);
            let song = f.song();
            break_it(&f.root.join(KEPT));
            let tree = f.tree();
            let out = f.set_aside(song, &mut PlaylistStore::new());
            assert!(out.entries.is_empty());
            assert_eq!(out.skipped.len(), 2);
            assert_eq!(f.tree(), tree);
            f.forget();
        }
    }

    #[test]
    fn two_songs_cannot_each_set_aside_the_copy_the_other_keeps() {
        let f = Fixture::new("each-other");
        let (a, b) = (f.file(EXTRA), f.file(KEPT));
        let songs = [song(a.clone(), vec![b.clone()]), song(b, vec![a])];
        let tree = f.tree();
        let out = f
            .store
            .set_aside(&songs, &mut PlaylistStore::new(), &mut |_, _| {
                ControlFlow::Continue(())
            })
            .unwrap();
        assert_eq!(out.skipped.len(), 2);
        assert_eq!(f.tree(), tree);
        f.forget();
    }

    #[test]
    fn a_cancelled_run_still_finishes_the_song_it_was_on() {
        let f = Fixture::new("cancelled");
        let (tree, song) = (f.tree(), f.song());
        let out = f
            .store
            .set_aside(&[song], &mut PlaylistStore::new(), &mut |done, _| {
                if done == 1 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .unwrap();
        assert_eq!(out.entries.len(), 1);
        assert_eq!(out.stopped.as_deref(), Some("cancelled"));
        assert!(!f.root.join(KEPT).exists(), "the plain name was not taken");
        f.restore_all(&mut PlaylistStore::new());
        assert_eq!(f.tree(), tree);
        f.forget();
    }

    #[test]
    fn a_restore_never_replaces_what_came_to_its_place() {
        let f = Fixture::new("taken");
        let song = song(f.file(KEPT), vec![f.file(ELSEWHERE)]);
        f.set_aside(song, &mut PlaylistStore::new());
        let newcomer = f.root.join(ELSEWHERE);
        std::fs::create_dir_all(newcomer.parent().unwrap()).unwrap();
        std::fs::write(&newcomer, "another file").unwrap();
        let out = f.restore_all(&mut PlaylistStore::new());
        assert_eq!(std::fs::read(&newcomer).unwrap(), b"another file");
        assert!(out.entries[0]
            .at
            .ends_with("Artist/Album mp3/01 Song (2).wav"));
        f.forget();
    }

    #[test]
    fn a_journal_that_cannot_be_used_stops_everything_and_is_kept() {
        let f = Fixture::new("bad-journal");
        let song = f.song();
        let file = f.store.journal.clone();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        for bad in ["not json\n", "{\"event\":\"opened\",\"schema\":99}\n"] {
            std::fs::write(&file, bad).unwrap();
            let tree = f.tree();
            let result = f.store.set_aside(
                std::slice::from_ref(&song),
                &mut PlaylistStore::new(),
                &mut |_, _| ControlFlow::Continue(()),
            );
            assert!(result.is_err() && f.store.list().is_err());
            assert_eq!(f.tree(), tree);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), bad);
        }
        f.forget();
    }

    #[test]
    fn nothing_moves_when_the_track_ids_cannot_be_saved() {
        let f = Fixture::new("no-registry");
        let (song, tree) = (f.song(), f.tree());
        crate::track_ids::block_saves(f.root.to_str().unwrap());
        let result = f
            .store
            .set_aside(&[song], &mut PlaylistStore::new(), &mut |_, _| {
                ControlFlow::Continue(())
            });
        assert!(result.is_err());
        assert_eq!(f.tree(), tree);
        f.forget();
    }

    #[test]
    fn the_duplicates_folder_is_never_one_that_is_scanned() {
        let base = std::env::temp_dir()
            .join("zytunes-dedupe-store")
            .join("resolve");
        let _ = std::fs::remove_dir_all(&base);
        let music = base.join("Music");
        std::fs::create_dir_all(music.join("Artist")).unwrap();
        std::os::unix::fs::symlink(&music, base.join("link")).unwrap();
        let resolve = |dir: &str| resolve_dir(&music, Some(base.join(dir).to_str().unwrap()));
        assert_eq!(resolve_dir(&music, None).unwrap(), base.join("Duplicates"));
        assert_eq!(
            resolve_dir(&music, Some(" ")).unwrap(),
            base.join("Duplicates")
        );
        assert_eq!(
            resolve("Elsewhere/deep").unwrap(),
            base.join("Elsewhere/deep")
        );
        // A folder that only starts with the same letters is another one.
        assert!(resolve("Music copies").is_ok());
        for bad in [
            "Music",
            "Music/Dupes",
            "link/Dupes",
            "",
            "Automatically Add to Music/x",
        ] {
            assert!(resolve(bad).is_err(), "{bad}");
        }
        assert!(resolve_dir(&music, Some("relative")).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}
