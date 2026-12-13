//! The Duplicates screen (`U` in Library mode).
//!
//! Two tabs: **Found** lists the songs the chosen artist, album or whole
//! library holds more than once, with the copy to keep and the copies to
//! set aside; **Set aside** lists what is in the duplicates folder and
//! puts it back. The comparing runs on its own thread, the moving on the
//! worker; nothing moves until the user confirms.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use crossterm::event::{KeyCode, KeyEvent};
use zytunes::dedupe::{Report, SetAside, Song};
use zytunes::library::Track;

use super::{
    App, BrowseMode, NowPlaying, PlayOrigin, PlaybackState, StemStatus, SyncStatus, TrackInfo,
};
use crate::audio::AudioCommand;
use crate::background::{BgCommand, DedupeDone, DedupeRun};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DedupeTab {
    Found,
    SetAside,
}

/// What the Found tab shows.
#[derive(Debug)]
pub enum Found {
    Comparing { done: usize, total: usize },
    Ready(Vec<FoundSong>),
    Failed(String),
}

/// A song with copies, and which of them the user ticked.
#[derive(Debug)]
pub struct FoundSong {
    pub song: Song,
    /// One per extra.
    pub ticked: Vec<bool>,
}

impl FoundSong {
    #[cfg(test)]
    pub fn for_test(song: Song) -> Self {
        Self::new(song)
    }

    fn new(song: Song) -> Self {
        let ticked = song.extras.iter().map(|e| e.is_certain()).collect();
        FoundSong { song, ticked }
    }
}

/// A row the cursor can be on in the Found tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoundRow {
    Keep(usize),
    Extra(usize, usize),
}

#[derive(Debug)]
pub enum Aside {
    Loading,
    Ready(Vec<SetAside>),
    Failed(String),
}

/// A question the screen is waiting on.
#[derive(Debug, Clone, PartialEq)]
pub enum DedupeConfirm {
    SetAside { count: usize, bytes: u64 },
    Restore { ids: Vec<u64> },
    Delete { ids: Vec<u64>, bytes: u64 },
}

/// A move running on the worker.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Moving {
    pub kind: DedupeRun,
    pub done: usize,
    pub total: usize,
}

#[derive(Debug)]
pub struct DedupeScreen {
    pub tab: DedupeTab,
    /// What was compared: `Artist`, `Artist / Album`, or the library.
    pub label: String,
    /// The artist shown, when it is one artist (or one of its albums):
    /// where `[` and `]` step from.
    pub artist: Option<String>,
    /// Stepping to the next artist (`true`) or the previous one: one whose
    /// audio turns out to hold no copies is passed over too.
    pub stepping: Option<bool>,
    /// The stepping began on its own after a set-aside: reaching the last
    /// artist then says nothing.
    pub quiet_end: bool,
    /// The copy `p` is playing, to compare by ear. Such a play counts for
    /// nothing in the play stats.
    pub previewing: Option<PathBuf>,
    pub found: Found,
    pub found_cursor: usize,
    pub aside: Aside,
    pub aside_cursor: usize,
    pub aside_ticked: HashSet<u64>,
    pub confirm: Option<DedupeConfirm>,
    pub moving: Option<Moving>,
    /// What the last move did, shown until the next.
    pub note: Option<(String, bool)>,
    pub dir: PathBuf,
    pub music_root: PathBuf,
    /// Tells the comparing (or a set-aside run) to stop.
    pub cancel: Arc<AtomicBool>,
    /// Which comparing run the Found tab is waiting for.
    pub gen: u64,
}

impl DedupeScreen {
    pub fn found_rows(&self) -> Vec<FoundRow> {
        let Found::Ready(songs) = &self.found else {
            return Vec::new();
        };
        songs
            .iter()
            .enumerate()
            .flat_map(|(s, song)| {
                std::iter::once(FoundRow::Keep(s))
                    .chain((0..song.song.extras.len()).map(move |e| FoundRow::Extra(s, e)))
            })
            .collect()
    }

    /// Set-aside entries, newest run first, in the order they are listed.
    pub fn aside_rows(&self) -> Vec<&SetAside> {
        let Aside::Ready(entries) = &self.aside else {
            return Vec::new();
        };
        let mut rows: Vec<&SetAside> = entries.iter().collect();
        rows.sort_by(|a, b| b.run.cmp(&a.run).then(a.id.cmp(&b.id)));
        rows
    }

    /// Whether `a` and `b` are copies of one song: on the Found tab, the
    /// kept copy and its extras; set aside, the entries of one kept copy
    /// and that copy.
    pub fn same_song(&self, a: &Path, b: &Path) -> bool {
        let found = match &self.found {
            Found::Ready(songs) => songs
                .iter()
                .map(|s| {
                    let extras = s.song.extras.iter().map(|e| e.copy.path.as_path());
                    std::iter::once(s.song.keep.path.as_path())
                        .chain(extras)
                        .collect::<Vec<_>>()
                })
                .collect(),
            _ => Vec::new(),
        };
        let aside = self.aside_rows();
        let kept_of = |p: &Path| {
            aside
                .iter()
                .find(|e| e.at == p || e.kept == p)
                .map(|e| e.kept.as_path())
        };
        found
            .iter()
            .any(|group| group.contains(&a) && group.contains(&b))
            || kept_of(a).is_some_and(|k| Some(k) == kept_of(b))
    }

    /// `(copies, bytes)` ticked.
    pub fn ticked_totals(&self) -> (usize, u64) {
        let Found::Ready(songs) = &self.found else {
            return (0, 0);
        };
        songs
            .iter()
            .flat_map(|s| s.song.extras.iter().zip(&s.ticked))
            .filter(|(_, ticked)| **ticked)
            .fold((0, 0), |(n, bytes), (e, _)| {
                (n + 1, bytes + e.copy.size_bytes())
            })
    }

    fn songs_mut(&mut self) -> Option<&mut Vec<FoundSong>> {
        match &mut self.found {
            Found::Ready(songs) => Some(songs),
            _ => None,
        }
    }
}

/// Make up to `n` threads busy comparing, leaving the rest for playback.
fn comparing_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1))
}

impl App {
    /// `U` in Library mode: compare the selected artist or album.
    pub fn open_dedupe(&mut self, cmd_tx: &mpsc::Sender<BgCommand>) {
        if self.dedupe.is_some() {
            return;
        }
        let tracks = match self.selection_tracks() {
            Ok(tracks) => tracks,
            Err(why) => {
                if let Some(why) = why {
                    self.set_toast(why.into(), true);
                }
                return;
            }
        };
        let Some(music_root) = self.music_root() else {
            self.set_toast("Set music_dir in config.toml".into(), true);
            return;
        };
        let dir = match zytunes::dedupe::resolve_dir(&music_root, self.dedupe_dir.as_deref()) {
            Ok(dir) => dir,
            Err(why) => {
                self.set_toast(format!("Duplicates: {why}"), true);
                return;
            }
        };
        let label = scope_label(&tracks);
        let artist = tracks[0].grouping_artist();
        let artist = tracks
            .iter()
            .all(|t| t.grouping_artist().eq_ignore_ascii_case(artist))
            .then(|| artist.to_string());
        self.dedupe = Some(DedupeScreen {
            tab: DedupeTab::Found,
            label,
            artist,
            stepping: None,
            quiet_end: false,
            previewing: None,
            found: Found::Comparing { done: 0, total: 0 },
            found_cursor: 0,
            aside: Aside::Loading,
            aside_cursor: 0,
            aside_ticked: HashSet::new(),
            confirm: None,
            moving: None,
            note: None,
            dir: dir.clone(),
            music_root: music_root.clone(),
            cancel: Arc::new(AtomicBool::new(false)),
            gen: 0,
        });
        self.start_comparing(tracks, Some(cmd_tx));
        let _ = cmd_tx.send(BgCommand::DedupeList {
            music_dir: music_root.to_string_lossy().into_owned(),
            dir,
        });
    }

    /// `cmd_tx` is `None` from an event handler: the command then waits in
    /// `pending_bg_commands`.
    fn start_comparing(&mut self, tracks: Vec<Track>, cmd_tx: Option<&mpsc::Sender<BgCommand>>) {
        let Some(screen) = self.dedupe.as_mut() else {
            return;
        };
        screen.cancel.store(true, Ordering::Relaxed);
        screen.cancel = Arc::new(AtomicBool::new(false));
        // From the app, not the screen: a run a closed screen started can
        // still report, and a reopened screen must not take it for its own.
        self.dedupe_gen += 1;
        screen.gen = self.dedupe_gen;
        screen.found = Found::Comparing { done: 0, total: 0 };
        screen.found_cursor = 0;
        let cmd = BgCommand::FindDuplicates {
            gen: screen.gen,
            tracks,
            threads: comparing_threads(),
            cancel: screen.cancel.clone(),
        };
        self.dispatch_bg(cmd, cmd_tx);
    }

    /// `]` / `s` and `[`: show the next (or previous) artist whose tags
    /// suggest a second copy. One whose audio then shows none is passed
    /// over as well ([`Self::on_duplicates_found`]).
    fn step_artist(
        &mut self,
        forward: bool,
        quiet: bool,
        cmd_tx: Option<&mpsc::Sender<BgCommand>>,
    ) {
        let (Some(lib), Some(screen)) = (self.library.as_ref(), self.dedupe.as_ref()) else {
            return;
        };
        let Some(current) = screen.artist.clone() else {
            let note = "Open the screen on an artist or album to step through artists";
            self.dedupe.as_mut().expect("checked").note = Some((note.into(), true));
            return;
        };
        // One pass over the library: `artist_tracks` per artist walks all
        // of it each time.
        let mut by_artist: HashMap<String, Vec<&Track>> = HashMap::new();
        for track in lib.all_tracks() {
            let key = track.grouping_artist().to_ascii_lowercase();
            by_artist.entry(key).or_default().push(track);
        }
        let artists = lib.artists();
        let here = artists
            .iter()
            .position(|a| a.eq_ignore_ascii_case(&current))
            .map_or(if forward { -1 } else { artists.len() as isize }, |i| {
                i as isize
            });
        let order: Box<dyn Iterator<Item = isize>> = if forward {
            Box::new(here + 1..artists.len() as isize)
        } else {
            Box::new((0..here).rev())
        };
        let next = order.map(|i| artists[i as usize]).find_map(|name| {
            let tracks = by_artist.get(&name.to_ascii_lowercase())?;
            zytunes::dedupe::may_hold_copies(tracks.iter().copied()).then(|| {
                (
                    name.to_string(),
                    tracks.iter().map(|t| (*t).clone()).collect(),
                )
            })
        });
        let screen = self.dedupe.as_mut().expect("checked");
        screen.quiet_end = quiet;
        let Some((name, tracks)) = next else {
            screen.stepping = None;
            if quiet {
                return;
            }
            let side = if forward { "after" } else { "before" };
            screen.note = Some((
                format!("No artist {side} {current} has a second copy"),
                false,
            ));
            return;
        };
        let tracks: Vec<Track> = tracks;
        screen.label = name.clone();
        screen.artist = Some(name.clone());
        screen.stepping = Some(forward);
        screen.tab = DedupeTab::Found;
        screen.note = None;
        self.start_comparing(tracks, cmd_tx);
        self.select_sidebar_artist(&name);
    }

    /// Move the sidebar to `artist`, so closing the screen leaves the user
    /// there. Left alone when a search hides it.
    fn select_sidebar_artist(&mut self, artist: &str) {
        let found = self.sidebar_items.iter().position(
            |e| matches!(e, super::SidebarEntry::Artist(a) if a.eq_ignore_ascii_case(artist)),
        );
        if let Some(i) = found {
            self.sidebar_selected = i;
            self.select_sidebar_item();
        }
    }

    pub(super) fn on_dedupe_progress(&mut self, gen: u64, done: usize, total: usize) {
        if let Some(screen) = self.dedupe.as_mut().filter(|s| s.gen == gen) {
            if let Found::Comparing { .. } = screen.found {
                screen.found = Found::Comparing { done, total };
            }
        }
    }

    pub(super) fn on_dedupe_move_progress(&mut self, done: usize) {
        if let Some(moving) = self.dedupe.as_mut().and_then(|s| s.moving.as_mut()) {
            moving.done = done;
        }
    }

    pub(super) fn on_duplicates_found(&mut self, gen: u64, report: Result<Option<Report>, String>) {
        let Some(screen) = self.dedupe.as_mut().filter(|s| s.gen == gen) else {
            return;
        };
        // `None`: cancelled, and a newer run or a close follows.
        let report = match report {
            Ok(report) => report,
            Err(why) => {
                screen.found = Found::Failed(why);
                return;
            }
        };
        let Some(report) = report else {
            return;
        };
        for pair in &report.unlike {
            self.sync.log.push(format!(
                "duplicates: same tags, different audio: {} / {}",
                pair.a.display(),
                pair.b.display()
            ));
        }
        let Some(screen) = self.dedupe.as_mut() else {
            return;
        };
        let nothing = report.songs.is_empty();
        // Stored before stepping on: with no artist left, this is what the
        // screen shows.
        screen.found = Found::Ready(report.songs.into_iter().map(FoundSong::new).collect());
        match screen.stepping {
            Some(forward) if nothing => {
                let quiet = screen.quiet_end;
                self.step_artist(forward, quiet, None);
            }
            _ => screen.stepping = None,
        }
    }

    pub(super) fn on_dedupe_listed(&mut self, result: Result<(Vec<SetAside>, bool), String>) {
        let recovered = matches!(result, Ok((_, true)));
        if let Some(screen) = self.dedupe.as_mut() {
            screen.aside = match result {
                Ok((entries, _)) => Aside::Ready(entries),
                Err(why) => Aside::Failed(why),
            };
            if recovered {
                screen.note = Some((
                    "The last run was cut off; its files were checked and the library is being rescanned".into(),
                    false,
                ));
            }
        }
        if recovered {
            self.queue_library_reload();
        }
    }

    /// `false` for a key the screen leaves to the rest of the app.
    pub(super) fn handle_dedupe_key(
        &mut self,
        key: KeyEvent,
        cmd_tx: &mpsc::Sender<BgCommand>,
    ) -> bool {
        use crossterm::event::KeyModifiers;
        // The quit hatch works here too.
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        if key.code == KeyCode::Char('L') {
            self.dump_log_to_file();
            return true;
        }
        self.handle_dedupe_screen_key(key, cmd_tx);
        true
    }

    fn handle_dedupe_screen_key(&mut self, key: KeyEvent, cmd_tx: &mpsc::Sender<BgCommand>) {
        let Some(screen) = self.dedupe.as_mut() else {
            return;
        };
        if let Some(confirm) = screen.confirm.clone() {
            match key.code {
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    screen.confirm = None;
                    match confirm {
                        DedupeConfirm::SetAside { .. } => self.dispatch_set_aside(cmd_tx),
                        DedupeConfirm::Restore { ids } => self.dispatch_restore(ids, cmd_tx),
                        DedupeConfirm::Delete { ids, .. } => self.dispatch_delete(ids, cmd_tx),
                    }
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => screen.confirm = None,
                _ => {}
            }
            return;
        }
        if let Some(moving) = screen.moving {
            // Only a set-aside can stop between songs; restore and delete
            // are short and run to the end.
            if key.code == KeyCode::Esc && moving.kind == DedupeRun::SetAside {
                screen.cancel.store(true, Ordering::Relaxed);
                screen.note = Some(("Stopping after the song being moved…".into(), false));
            }
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.close_dedupe(),
            KeyCode::Tab | KeyCode::BackTab => {
                screen.tab = match screen.tab {
                    DedupeTab::Found => DedupeTab::SetAside,
                    DedupeTab::SetAside => DedupeTab::Found,
                };
            }
            KeyCode::Char('A') => {
                if let Some(lib) = self.library.as_ref() {
                    let tracks = lib.all_tracks().cloned().collect();
                    screen.label = "the whole library".into();
                    screen.artist = None;
                    screen.stepping = None;
                    screen.tab = DedupeTab::Found;
                    self.start_comparing(tracks, Some(cmd_tx));
                }
            }
            KeyCode::Char(']') | KeyCode::Char('s') => self.step_artist(true, false, Some(cmd_tx)),
            KeyCode::Char('[') => self.step_artist(false, false, Some(cmd_tx)),
            KeyCode::Char('p') => self.preview_highlighted(),
            KeyCode::Char('<') | KeyCode::Char(',') if self.now_playing.is_some() => {
                self.pending_audio_commands
                    .push(AudioCommand::Scrub { delta_ms: -5000 });
            }
            KeyCode::Char('>') | KeyCode::Char('.') if self.now_playing.is_some() => {
                self.pending_audio_commands
                    .push(AudioCommand::Scrub { delta_ms: 5000 });
            }
            _ => match screen.tab {
                DedupeTab::Found => self.handle_dedupe_found_key(key),
                DedupeTab::SetAside => self.handle_dedupe_aside_key(key),
            },
        }
    }

    fn handle_dedupe_found_key(&mut self, key: KeyEvent) {
        let blocked = self.move_blocked();
        let Some(screen) = self.dedupe.as_mut() else {
            return;
        };
        let rows = screen.found_rows();
        let row = rows.get(screen.found_cursor).copied();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                screen.found_cursor = screen.found_cursor.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                screen.found_cursor = (screen.found_cursor + 1).min(rows.len().saturating_sub(1));
            }
            KeyCode::PageUp => screen.found_cursor = screen.found_cursor.saturating_sub(10),
            KeyCode::PageDown => {
                screen.found_cursor = (screen.found_cursor + 10).min(rows.len().saturating_sub(1));
            }
            KeyCode::Char(' ') => {
                let Some(songs) = screen.songs_mut() else {
                    return;
                };
                match row {
                    Some(FoundRow::Extra(s, e)) => songs[s].ticked[e] ^= true,
                    Some(FoundRow::Keep(s)) => {
                        let all = songs[s].ticked.iter().all(|t| *t);
                        songs[s].ticked.iter_mut().for_each(|t| *t = !all);
                    }
                    None => {}
                }
            }
            KeyCode::Left | KeyCode::Right => {
                let forward = key.code == KeyCode::Right;
                let Some(songs) = screen.songs_mut() else {
                    return;
                };
                let (s, chosen) = match row {
                    // On a copy: keep that one.
                    Some(FoundRow::Extra(s, e)) => (s, e),
                    // On the kept row: cycle through the copies.
                    Some(FoundRow::Keep(s)) if forward => (s, 0),
                    Some(FoundRow::Keep(s)) => (s, songs[s].song.extras.len() - 1),
                    None => return,
                };
                let song = &mut songs[s];
                song.song.keep_instead(chosen);
                // The copy kept until now is the user's to set aside; the
                // rest were not compared with the new keeper.
                song.ticked = (0..song.song.extras.len()).map(|i| i == chosen).collect();
                if matches!(row, Some(FoundRow::Keep(_))) && forward {
                    // The old keeper goes last, so the next → reaches the
                    // next copy.
                    song.song.extras.rotate_left(1);
                    song.ticked.rotate_left(1);
                } else if matches!(row, Some(FoundRow::Keep(_))) {
                    song.song.extras.rotate_right(1);
                    song.ticked.rotate_right(1);
                }
                screen.found_cursor = rows
                    .iter()
                    .position(|r| *r == FoundRow::Keep(s))
                    .unwrap_or(0);
            }
            KeyCode::Enter => {
                let (count, bytes) = screen.ticked_totals();
                if count == 0 {
                    screen.note = Some(("Nothing is ticked: Space ticks a copy".into(), true));
                } else if let Some(why) = blocked {
                    screen.note = Some((why, true));
                } else {
                    screen.confirm = Some(DedupeConfirm::SetAside { count, bytes });
                }
            }
            _ => {}
        }
    }

    fn handle_dedupe_aside_key(&mut self, key: KeyEvent) {
        let blocked = self.move_blocked();
        let Some(screen) = self.dedupe.as_mut() else {
            return;
        };
        let rows: Vec<(u64, u64)> = screen.aside_rows().iter().map(|e| (e.id, e.run)).collect();
        let cursor = rows.get(screen.aside_cursor).copied();
        let last = rows.len().saturating_sub(1);
        // The ticked entries, or the one under the cursor when none is.
        let picked = |screen: &DedupeScreen| -> Vec<u64> {
            if screen.aside_ticked.is_empty() {
                cursor.map(|(id, _)| id).into_iter().collect()
            } else {
                rows.iter()
                    .map(|(id, _)| *id)
                    .filter(|id| screen.aside_ticked.contains(id))
                    .collect()
            }
        };
        let ask = |screen: &mut DedupeScreen, ids: Vec<u64>| {
            if ids.is_empty() {
                return;
            }
            match &blocked {
                Some(why) => screen.note = Some((why.clone(), true)),
                None => screen.confirm = Some(DedupeConfirm::Restore { ids }),
            }
        };
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                screen.aside_cursor = screen.aside_cursor.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                screen.aside_cursor = (screen.aside_cursor + 1).min(last);
            }
            KeyCode::PageUp => screen.aside_cursor = screen.aside_cursor.saturating_sub(10),
            KeyCode::PageDown => screen.aside_cursor = (screen.aside_cursor + 10).min(last),
            KeyCode::Char(' ') => {
                if let Some((id, _)) = cursor {
                    if !screen.aside_ticked.remove(&id) {
                        screen.aside_ticked.insert(id);
                    }
                }
            }
            KeyCode::Char('r') => {
                let ids = picked(screen);
                ask(screen, ids);
            }
            KeyCode::Char('x') => {
                let ids = picked(screen);
                let bytes = screen
                    .aside_rows()
                    .iter()
                    .filter(|e| ids.contains(&e.id))
                    .map(|e| e.stamp.size)
                    .sum();
                if ids.is_empty() {
                    return;
                }
                match &blocked {
                    Some(why) => screen.note = Some((why.clone(), true)),
                    None => screen.confirm = Some(DedupeConfirm::Delete { ids, bytes }),
                }
            }
            KeyCode::Char('u') => {
                let newest = rows.first().map(|(_, run)| *run);
                let ids = rows
                    .iter()
                    .filter(|(_, run)| Some(*run) == newest)
                    .map(|(id, _)| *id)
                    .collect();
                ask(screen, ids);
            }
            _ => {}
        }
    }

    /// The file under the cursor, with its track: a copy on the Found tab,
    /// the file in the duplicates folder on the Set aside tab.
    fn highlighted_file(&self) -> Option<(PathBuf, Track, String)> {
        let screen = self.dedupe.as_ref()?;
        match screen.tab {
            DedupeTab::Found => {
                let Found::Ready(songs) = &screen.found else {
                    return None;
                };
                let file = match screen.found_rows().get(screen.found_cursor)? {
                    FoundRow::Keep(s) => &songs[*s].song.keep,
                    FoundRow::Extra(s, e) => &songs[*s].song.extras[*e].copy,
                };
                Some((file.path.clone(), file.track.clone(), file.quality()))
            }
            DedupeTab::SetAside => {
                let entry = screen.aside_rows().into_iter().nth(screen.aside_cursor)?;
                let track = Track {
                    name: entry.title.clone(),
                    artist: entry.artist.clone(),
                    album: entry.album.clone(),
                    ..Default::default()
                };
                Some((entry.at.clone(), track, "set aside".into()))
            }
        }
    }

    /// `p`: play the highlighted copy, or pause and resume it. Moving to
    /// another copy of the same song keeps the position, so close matches
    /// can be heard at the same spot; another song starts at the top.
    fn preview_highlighted(&mut self) {
        let Some((path, track, quality)) = self.highlighted_file() else {
            return;
        };
        let location = path.to_string_lossy().into_owned();
        let playing = self.playing_track_path();
        if playing.as_deref() == Some(location.as_str()) {
            if let Some(np) = self.now_playing.as_mut() {
                let (cmd, state) = match np.state {
                    PlaybackState::Playing => (AudioCommand::Pause, PlaybackState::Paused),
                    PlaybackState::Paused => (AudioCommand::Resume, PlaybackState::Playing),
                };
                np.state = state;
                np.paused_frame = None;
                self.pending_audio_commands.push(cmd);
            }
            return;
        }
        let previewing = self.dedupe.as_ref().and_then(|s| s.previewing.clone());
        // From one copy to another: cut over at the same spot without a
        // gap, paused or not, so the two can be told apart by ear.
        let same_song = previewing.as_deref().is_some_and(|was| {
            let screen = self.dedupe.as_ref();
            screen.is_some_and(|s| s.same_song(was, &path))
        });
        let switching = match &self.now_playing {
            Some(np) if same_song && playing.map(PathBuf::from) == previewing => {
                Some((np.elapsed_ms, np.state))
            }
            _ => None,
        };
        let (from_ms, state) = switching.unwrap_or((0, PlaybackState::Playing));
        if switching.is_some() {
            self.pending_audio_commands.push(AudioCommand::SwapSource {
                target: crate::audio::SwapTarget::File {
                    path: location.clone(),
                },
            });
        } else {
            self.record_now_playing_skip();
            self.reset_stems_for_track_change();
            self.pending_audio_commands.push(AudioCommand::Play {
                path: location.clone(),
            });
        }
        let file_name = path.file_name().unwrap_or_default().to_string_lossy();
        let info = TrackInfo::new(
            track.name.clone(),
            track.artist.clone(),
            track.album.clone(),
            track.total_time_ms,
            track.kind.clone(),
            Some(location),
            track.track_number,
            track.disc_number,
            None,
            false,
        );
        self.now_playing = Some(NowPlaying {
            track_name: track.name,
            artist: track.artist,
            album: track.album,
            duration_ms: track.total_time_ms.unwrap_or(0),
            elapsed_ms: from_ms,
            state,
            track_index: 0,
            playlist: Arc::from(vec![info]),
            paused_frame: None,
            // Comparing copies is not listening to the song.
            track_id: None,
            counted: true,
            year: track.year,
            metadata_marquee: format!("Comparing: {quality} | {file_name}"),
            origin: PlayOrigin::Files,
        });
        if let Some(screen) = self.dedupe.as_mut() {
            screen.previewing = Some(path);
        }
    }

    /// Stop a `p` play before files move: the copy being heard may be one
    /// of them, and it would otherwise be left where it is.
    fn stop_preview(&mut self) {
        let Some(previewing) = self.dedupe.as_mut().and_then(|s| s.previewing.take()) else {
            return;
        };
        if self.playing_track_path().map(PathBuf::from) == Some(previewing) {
            self.pending_audio_commands.push(AudioCommand::Stop);
            self.now_playing = None;
        }
    }

    /// Why no file may move right now, or `None`. A transfer to the device
    /// is reading the library.
    fn move_blocked(&self) -> Option<String> {
        matches!(self.sync.status, SyncStatus::Running { .. })
            .then(|| "Wait for the device transfer to finish".to_string())
    }

    /// Files that must not move: the one playing, and one being split.
    fn files_in_use(&self) -> HashSet<PathBuf> {
        let splitting = matches!(self.stems.status, StemStatus::Separating { .. })
            .then(|| self.stems.for_path.clone())
            .flatten();
        [
            self.playing_track_path(),
            splitting,
            self.stems.pending_path.clone(),
        ]
        .into_iter()
        .flatten()
        .map(PathBuf::from)
        .collect()
    }

    fn dispatch_set_aside(&mut self, cmd_tx: &mpsc::Sender<BgCommand>) {
        self.stop_preview();
        let in_use = self.files_in_use();
        let fingerprint = self.scan_fingerprint;
        let playlists = self.playlists.clone();
        let Some(screen) = self.dedupe.as_mut() else {
            return;
        };
        let Found::Ready(songs) = &screen.found else {
            return;
        };
        let mut held = 0;
        let chosen: Vec<Song> = songs
            .iter()
            .filter_map(|s| {
                let kept_in_use = in_use.contains(&s.song.keep.path);
                let extras: Vec<_> = s
                    .song
                    .extras
                    .iter()
                    .zip(&s.ticked)
                    .filter(|(_, ticked)| **ticked)
                    .filter(|(e, _)| {
                        let free = !kept_in_use && !in_use.contains(&e.copy.path);
                        held += usize::from(!free);
                        free
                    })
                    .map(|(e, _)| e.clone())
                    .collect();
                (!extras.is_empty()).then(|| Song {
                    keep: s.song.keep.clone(),
                    extras,
                })
            })
            .collect();
        if held > 0 {
            screen.note = Some((
                format!(
                    "{held} copy(ies) left alone: it or its kept copy is playing or being split"
                ),
                chosen.is_empty(),
            ));
        }
        if chosen.is_empty() {
            return;
        }
        screen.cancel = Arc::new(AtomicBool::new(false));
        let total = chosen.iter().map(|s| s.extras.len()).sum();
        screen.moving = Some(Moving {
            kind: DedupeRun::SetAside,
            done: 0,
            total,
        });
        let _ = cmd_tx.send(BgCommand::DedupeSetAside {
            songs: chosen,
            playlists,
            music_dir: screen.music_root.to_string_lossy().into_owned(),
            dir: screen.dir.clone(),
            fingerprint,
            cancel: screen.cancel.clone(),
        });
    }

    fn dispatch_restore(&mut self, ids: Vec<u64>, cmd_tx: &mpsc::Sender<BgCommand>) {
        self.stop_preview();
        let fingerprint = self.scan_fingerprint;
        let playlists = self.playlists.clone();
        let Some(screen) = self.dedupe.as_mut() else {
            return;
        };
        screen.moving = Some(Moving {
            kind: DedupeRun::Restore,
            done: 0,
            total: ids.len(),
        });
        let _ = cmd_tx.send(BgCommand::DedupeRestore {
            ids,
            playlists,
            music_dir: screen.music_root.to_string_lossy().into_owned(),
            dir: screen.dir.clone(),
            fingerprint,
        });
    }

    fn dispatch_delete(&mut self, ids: Vec<u64>, cmd_tx: &mpsc::Sender<BgCommand>) {
        self.stop_preview();
        let Some(screen) = self.dedupe.as_mut() else {
            return;
        };
        screen.moving = Some(Moving {
            kind: DedupeRun::Delete,
            done: 0,
            total: ids.len(),
        });
        let _ = cmd_tx.send(BgCommand::DedupeDelete {
            ids,
            music_dir: screen.music_root.to_string_lossy().into_owned(),
            dir: screen.dir.clone(),
        });
    }

    /// A set-aside, restore or delete run finished on the worker.
    pub(super) fn on_dedupe_done(
        &mut self,
        kind: DedupeRun,
        result: Result<Box<DedupeDone>, String>,
    ) {
        let done = match result {
            Ok(done) => done,
            Err(why) => {
                if let Some(screen) = self.dedupe.as_mut() {
                    screen.moving = None;
                    screen.note = Some((format!("Nothing was moved: {why}"), true));
                }
                self.set_toast(format!("Duplicates: nothing was moved: {why}"), true);
                return;
            }
        };
        let DedupeDone {
            outcome,
            playlists,
            listed,
            library,
        } = *done;

        if kind == DedupeRun::Delete {
            // Plays of a copy that is gone count for the one kept.
            for entry in &outcome.entries {
                self.local_plays.fold_into(entry.track_id, entry.kept_id);
            }
            if !outcome.entries.is_empty() {
                self.persist_local_plays();
            }
        } else {
            self.playlists = playlists;
            self.persist_playlists();
        }
        // A delete moves nothing the app holds a path to.
        if kind != DedupeRun::Delete {
            self.follow_moved_files(&paths_to_follow(&outcome, kind == DedupeRun::Restore));
        }
        match library {
            None => {}
            Some(Ok(lib)) => self.install_reread_library(lib),
            Some(Err(why)) => {
                self.queue_library_reload();
                self.sync
                    .log
                    .push(format!("duplicates: library reread failed: {why}"));
            }
        }
        for (path, why) in &outcome.skipped {
            self.sync
                .log
                .push(format!("duplicates: left {}: {why}", path.display()));
        }
        for why in &outcome.sidecar_errors {
            self.sync.log.push(format!("duplicates: {why}"));
        }
        let moved = outcome.entries.len();
        let bytes: u64 = outcome.entries.iter().map(|e| e.stamp.size).sum();
        let mut note = if kind == DedupeRun::Restore {
            format!("Restored {moved} copy(ies)")
        } else if kind == DedupeRun::Delete {
            format!(
                "Moved {moved} copy(ies), {}, to the trash",
                super::format_bytes_compact(bytes)
            )
        } else {
            format!(
                "Set aside {moved} copy(ies), {}",
                super::format_bytes_compact(bytes)
            )
        };
        let mut is_error = false;
        if !outcome.skipped.is_empty() {
            note += &format!(
                ", {} left where they were (see log, L)",
                outcome.skipped.len()
            );
            is_error = true;
        }
        if let Some(why) = &outcome.stopped {
            note += &format!("; stopped: {why}");
        }
        if let Some(why) = &outcome.ids_unsaved {
            note += &format!("; track IDs not saved ({why}), repaired next time");
            is_error = true;
        }
        if !outcome.sidecar_errors.is_empty() {
            note += ", some cover art stayed behind (see log, L)";
            is_error = true;
        }
        if is_error || self.dedupe.is_none() {
            self.set_toast(note.clone(), is_error);
        }
        let Some(screen) = self.dedupe.as_mut() else {
            return;
        };
        screen.moving = None;
        screen.note = Some((note, is_error));
        screen.aside = match listed {
            Ok(entries) => Aside::Ready(entries),
            Err(why) => Aside::Failed(why),
        };
        screen.aside_ticked.clear();
        screen.aside_cursor = 0;
        if kind != DedupeRun::SetAside {
            return;
        }
        drop_moved(screen, &outcome);
        // A clean run moves on to the next artist with copies. One that
        // went wrong, or that the user stopped, stays to be looked at.
        if !is_error && outcome.stopped.is_none() && screen.artist.is_some() {
            screen.note = None;
            self.step_artist(true, true, None);
        }
    }

    pub(super) fn close_dedupe(&mut self) {
        if let Some(screen) = self.dedupe.take() {
            screen.cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// Where each path the app holds should point after a run: a copy set
/// aside is played and synced as the copy that was kept.
fn paths_to_follow(
    outcome: &zytunes::dedupe::Outcome,
    restoring: bool,
) -> HashMap<PathBuf, PathBuf> {
    let mut map: HashMap<PathBuf, PathBuf> = outcome.moves.iter().cloned().collect();
    if !restoring {
        for entry in &outcome.entries {
            let kept = zytunes::tag_ops::moved_path(&entry.kept, &map);
            map.insert(entry.from.clone(), kept);
        }
    }
    map
}

/// Take the copies that moved off the Found tab, and follow a kept copy
/// that took a plain name.
fn drop_moved(screen: &mut DedupeScreen, outcome: &zytunes::dedupe::Outcome) {
    let gone: HashSet<&Path> = outcome.entries.iter().map(|e| e.from.as_path()).collect();
    let renamed: HashMap<&Path, &Path> = outcome
        .entries
        .iter()
        .filter_map(|e| e.kept_renamed.as_ref())
        .map(|(from, to)| (from.as_path(), to.as_path()))
        .collect();
    let Some(songs) = screen.songs_mut() else {
        return;
    };
    for song in songs.iter_mut() {
        let mut ticked = song.ticked.iter();
        let mut extras = std::mem::take(&mut song.song.extras);
        let mut keep_ticks = Vec::new();
        extras.retain(|e| {
            let tick = *ticked.next().unwrap_or(&false);
            let stays = !gone.contains(e.copy.path.as_path());
            if stays {
                keep_ticks.push(tick);
            }
            stays
        });
        song.song.extras = extras;
        song.ticked = keep_ticks;
        if let Some(to) = renamed.get(song.song.keep.path.as_path()) {
            song.song.keep.path = to.to_path_buf();
        }
    }
    songs.retain(|s| !s.song.extras.is_empty());
    let rows = screen.found_rows().len();
    screen.found_cursor = screen.found_cursor.min(rows.saturating_sub(1));
}

/// `Artist / Album` when the tracks are one album, else the artist.
fn scope_label(tracks: &[Track]) -> String {
    let first = &tracks[0];
    let one_album = tracks
        .iter()
        .all(|t| t.album.eq_ignore_ascii_case(&first.album));
    if one_album {
        format!("{} / {}", first.grouping_artist(), first.album)
    } else {
        first.grouping_artist().to_string()
    }
}

impl App {
    /// Whether `U` may open the screen from where the user is.
    pub(super) fn may_open_dedupe(&self) -> bool {
        self.browse_mode == BrowseMode::Library && self.library.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::QueuedItem;
    use crate::background::SyncItem;
    use zytunes::cache::FileFingerprint;
    use zytunes::dedupe::{Doubt, Extra, Outcome, SongFile};

    fn file(path: &str, id: u64) -> SongFile {
        SongFile {
            track: Track {
                id,
                name: "Song".into(),
                artist: "Artist".into(),
                album: "Album".into(),
                location: Some(path.into()),
                ..Default::default()
            },
            path: PathBuf::from(path),
            stamp: FileFingerprint {
                mtime_secs: 1,
                size: 1_000_000,
            },
            audio: None,
            has_art: false,
        }
    }

    fn extra(copy: SongFile, doubts: Vec<Doubt>) -> Extra {
        Extra {
            copy,
            similarity: None,
            doubts,
            kept_lacks: vec![],
        }
    }

    /// The screen open on two songs: `/m/A/B/1.flac` kept over a certain
    /// copy and a doubtful one, and `/m/A/B/2.flac` over one copy.
    fn app_with_found() -> App {
        let mut app = App::new();
        // Not whatever the machine's config says: a failed reread asks for
        // a full scan of this folder, and CI has no config.
        app.music_dir_cache = Some(PathBuf::from("/m"));
        let songs = vec![
            Song {
                keep: file("/m/A/B/1.flac", 1),
                extras: vec![
                    extra(file("/m/A/B/1.mp3", 2), vec![]),
                    extra(file("/m/A/B/1 (2).mp3", 3), vec![Doubt::HardToRank]),
                ],
            },
            Song {
                keep: file("/m/A/B/2.flac", 4),
                extras: vec![extra(file("/m/A/B/2.mp3", 5), vec![])],
            },
        ];
        app.dedupe = Some(DedupeScreen {
            tab: DedupeTab::Found,
            label: "A / B".into(),
            artist: Some("A".into()),
            stepping: None,
            quiet_end: false,
            previewing: None,
            found: Found::Ready(songs.into_iter().map(FoundSong::new).collect()),
            found_cursor: 0,
            aside: Aside::Ready(vec![]),
            aside_cursor: 0,
            aside_ticked: HashSet::new(),
            confirm: None,
            moving: None,
            note: None,
            dir: PathBuf::from("/Duplicates"),
            music_root: PathBuf::from("/m"),
            cancel: Arc::new(AtomicBool::new(false)),
            gen: 1,
        });
        app
    }

    fn press(app: &mut App, tx: &mpsc::Sender<BgCommand>, keys: &[KeyCode]) {
        for code in keys {
            app.handle_dedupe_key(KeyEvent::from(*code), tx);
        }
    }

    fn sent_songs(rx: &mpsc::Receiver<BgCommand>) -> Vec<(PathBuf, Vec<PathBuf>)> {
        let Ok(BgCommand::DedupeSetAside { songs, .. }) = rx.try_recv() else {
            panic!("no set-aside was sent");
        };
        songs
            .into_iter()
            .map(|s| {
                (
                    s.keep.path,
                    s.extras.into_iter().map(|e| e.copy.path).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn only_certain_copies_start_ticked_and_nothing_moves_unconfirmed() {
        let (tx, rx) = mpsc::channel();
        let mut app = app_with_found();
        assert_eq!(app.dedupe.as_ref().unwrap().ticked_totals(), (2, 2_000_000));
        press(&mut app, &tx, &[KeyCode::Enter]);
        assert!(rx.try_recv().is_err(), "Enter only asks");
        press(
            &mut app,
            &tx,
            &[KeyCode::Char('n'), KeyCode::Enter, KeyCode::Char('y')],
        );
        assert_eq!(
            sent_songs(&rx),
            [
                ("/m/A/B/1.flac".into(), vec!["/m/A/B/1.mp3".into()]),
                ("/m/A/B/2.flac".into(), vec!["/m/A/B/2.mp3".into()]),
            ]
        );
        let screen = app.dedupe.as_ref().unwrap();
        assert!(screen.moving.is_some());
        press(&mut app, &tx, &[KeyCode::Esc]);
        assert!(
            app.dedupe.is_some(),
            "Esc while moving stops it, not the screen"
        );
    }

    #[test]
    fn space_ticks_a_copy_or_a_whole_song() {
        let (tx, rx) = mpsc::channel();
        let mut app = app_with_found();
        // Keep row of song 1: ticks both, then unticks both.
        press(&mut app, &tx, &[KeyCode::Char(' ')]);
        assert_eq!(app.dedupe.as_ref().unwrap().ticked_totals().0, 3);
        press(&mut app, &tx, &[KeyCode::Char(' ')]);
        assert_eq!(app.dedupe.as_ref().unwrap().ticked_totals().0, 1);
        // Down to song 2's copy and untick it: nothing left.
        press(
            &mut app,
            &tx,
            &[KeyCode::Down, KeyCode::Down, KeyCode::Down, KeyCode::Down],
        );
        press(&mut app, &tx, &[KeyCode::Char(' '), KeyCode::Enter]);
        assert!(app.dedupe.as_ref().unwrap().confirm.is_none());
        assert!(rx.try_recv().is_err());
    }

    /// `(kept, [(copy, ticked)])` of song `s`.
    fn song_state(app: &App, s: usize) -> (String, Vec<(String, bool)>) {
        let Found::Ready(songs) = &app.dedupe.as_ref().unwrap().found else {
            panic!("nothing found")
        };
        let song = &songs[s];
        let name = |f: &zytunes::dedupe::SongFile| f.path.display().to_string();
        let extras = song.song.extras.iter().zip(&song.ticked);
        (
            name(&song.song.keep),
            extras.map(|(e, t)| (name(&e.copy), *t)).collect(),
        )
    }

    #[test]
    fn choosing_another_copy_to_keep_ticks_the_one_kept_until_now() {
        let (tx, rx) = mpsc::channel();
        let mut app = app_with_found();
        press(&mut app, &tx, &[KeyCode::Down, KeyCode::Right]);
        assert_eq!(
            song_state(&app, 0),
            (
                "/m/A/B/1.mp3".into(),
                vec![
                    ("/m/A/B/1.flac".into(), true),
                    ("/m/A/B/1 (2).mp3".into(), false)
                ]
            )
        );
        let Found::Ready(songs) = &app.dedupe.as_ref().unwrap().found else {
            panic!()
        };
        assert!(
            songs[0].song.extras[0].is_certain(),
            "that pair was compared"
        );
        assert_eq!(songs[0].song.extras[1].doubts, [Doubt::KeptByHand]);
        let screen = app.dedupe.as_ref().unwrap();
        assert_eq!(
            screen.found_cursor, 0,
            "the cursor follows to the kept copy"
        );
        press(&mut app, &tx, &[KeyCode::Enter, KeyCode::Enter]);
        assert_eq!(
            sent_songs(&rx)[0],
            ("/m/A/B/1.mp3".into(), vec!["/m/A/B/1.flac".into()])
        );
    }

    #[test]
    fn arrows_on_the_kept_row_go_through_every_copy() {
        let (tx, _rx) = mpsc::channel();
        let mut app = app_with_found();
        let kept = |app: &App| song_state(app, 0).0;
        press(&mut app, &tx, &[KeyCode::Right]);
        assert_eq!(kept(&app), "/m/A/B/1.mp3");
        press(&mut app, &tx, &[KeyCode::Right]);
        assert_eq!(kept(&app), "/m/A/B/1 (2).mp3");
        press(&mut app, &tx, &[KeyCode::Right]);
        assert_eq!(kept(&app), "/m/A/B/1.flac", "round to the first again");
        press(&mut app, &tx, &[KeyCode::Left]);
        assert_eq!(kept(&app), "/m/A/B/1 (2).mp3");
        press(&mut app, &tx, &[KeyCode::Left]);
        assert_eq!(kept(&app), "/m/A/B/1.mp3");
        // Only the copy just given up is ticked.
        let ticked: Vec<String> = song_state(&app, 0)
            .1
            .into_iter()
            .filter(|(_, t)| *t)
            .map(|(p, _)| p)
            .collect();
        assert_eq!(ticked, ["/m/A/B/1 (2).mp3"]);
    }

    #[test]
    fn a_file_playing_or_being_split_is_left_alone() {
        let (tx, rx) = mpsc::channel();
        let mut app = app_with_found();
        app.stems.pending_path = Some("/m/A/B/1.mp3".into());
        press(&mut app, &tx, &[KeyCode::Enter, KeyCode::Enter]);
        assert_eq!(
            sent_songs(&rx),
            [("/m/A/B/2.flac".into(), vec!["/m/A/B/2.mp3".into()])]
        );
        // The same file as the copy to keep: its song is left alone, and
        // says so.
        let mut app = app_with_found();
        app.stems.pending_path = Some("/m/A/B/2.flac".into());
        press(&mut app, &tx, &[KeyCode::Enter, KeyCode::Enter]);
        assert_eq!(sent_songs(&rx).len(), 1);
        let note = &app.dedupe.as_ref().unwrap().note.as_ref().unwrap().0;
        assert!(note.starts_with("1 copy(ies) left alone"), "{note}");
    }

    #[test]
    fn nothing_moves_during_a_device_transfer() {
        let (tx, rx) = mpsc::channel();
        let mut app = app_with_found();
        app.sync.status = SyncStatus::Running {
            current: 0,
            total: 1,
        };
        press(&mut app, &tx, &[KeyCode::Enter]);
        assert!(app.dedupe.as_ref().unwrap().confirm.is_none());
        assert!(rx.try_recv().is_err());
    }

    fn entry(id: u64, run: u64, from: &str, kept: &str) -> SetAside {
        SetAside {
            id,
            run,
            from: from.into(),
            at: Path::new("/Duplicates").join(from.trim_start_matches("/m/")),
            stamp: FileFingerprint {
                mtime_secs: 1,
                size: 1_000_000,
            },
            track_id: 2,
            artist: "A".into(),
            album: "B".into(),
            title: "Song".into(),
            kept_id: 1,
            kept: kept.into(),
            kept_renamed: None,
            playlists: vec![],
        }
    }

    #[test]
    fn a_finished_run_points_the_app_at_the_kept_copies() {
        let mut app = app_with_found();
        // Opened on the whole library: there is no next artist to go to.
        app.dedupe.as_mut().unwrap().artist = None;
        app.sync.queue.push(QueuedItem {
            label: "B".into(),
            tracks: vec![SyncItem {
                artist: "A".into(),
                album: "B".into(),
                name: "Song".into(),
                location: "/m/A/B/1.mp3".into(),
                track_number: None,
                genre: None,
                overwrite_targets: vec![],
            }],
        });
        let mut playlists = zytunes::playlist_store::PlaylistStore::new();
        let mut list = zytunes::playlist::Playlist::new_manual("x");
        list.track_ids = vec![1];
        playlists.add(list);
        let set = entry(0, 5, "/m/A/B/1.mp3", "/m/A/B/1.flac");
        let outcome = Outcome {
            moves: vec![(set.from.clone(), set.at.clone())],
            entries: vec![set.clone()],
            ..Default::default()
        };
        app.on_dedupe_done(
            DedupeRun::SetAside,
            Ok(Box::new(DedupeDone {
                outcome,
                playlists,
                listed: Ok(vec![set]),
                library: Some(Err("reread failed".into())),
            })),
        );
        assert_eq!(app.sync.queue[0].tracks[0].location, "/m/A/B/1.flac");
        assert_eq!(app.playlists.playlists()[0].track_ids, [1]);
        let screen = app.dedupe.as_ref().unwrap();
        assert!(screen.moving.is_none());
        assert_eq!(
            screen.note.as_ref().unwrap().0,
            "Set aside 1 copy(ies), 976.6 KB"
        );
        let Found::Ready(songs) = &screen.found else {
            panic!()
        };
        assert_eq!(
            songs[0].song.extras.len(),
            1,
            "the moved copy is off the list"
        );
        assert_eq!(songs[0].ticked, [false]);
        assert!(matches!(&screen.aside, Aside::Ready(e) if e.len() == 1));
        // The failed reread asks for a full scan.
        assert!(app
            .pending_bg_commands
            .iter()
            .any(|c| matches!(c, BgCommand::LoadLibrary { .. })));
    }

    #[test]
    fn restore_takes_the_ticked_entries_or_the_last_run() {
        let (tx, rx) = mpsc::channel();
        let mut app = app_with_found();
        let screen = app.dedupe.as_mut().unwrap();
        screen.tab = DedupeTab::SetAside;
        screen.aside = Aside::Ready(vec![
            entry(0, 5, "/m/A/B/1.mp3", "/m/A/B/1.flac"),
            entry(1, 9, "/m/A/B/2.mp3", "/m/A/B/2.flac"),
            entry(2, 9, "/m/A/B/3.mp3", "/m/A/B/3.flac"),
        ]);
        let restored = |rx: &mpsc::Receiver<BgCommand>| match rx.try_recv() {
            Ok(BgCommand::DedupeRestore { ids, .. }) => ids,
            _ => panic!("no restore was sent"),
        };
        press(&mut app, &tx, &[KeyCode::Char('u'), KeyCode::Char('y')]);
        assert_eq!(restored(&rx), [1, 2]);
        app.dedupe.as_mut().unwrap().moving = None;
        // Rows are newest run first: 1, 2, then 0.
        press(
            &mut app,
            &tx,
            &[KeyCode::Down, KeyCode::Down, KeyCode::Char(' ')],
        );
        press(
            &mut app,
            &tx,
            &[KeyCode::Up, KeyCode::Up, KeyCode::Char(' ')],
        );
        press(&mut app, &tx, &[KeyCode::Char('r'), KeyCode::Enter]);
        assert_eq!(restored(&rx), [1, 0]);
    }

    struct Library(Vec<Track>);

    impl zytunes::library::MusicLibrary for Library {
        fn artists(&self) -> Vec<&str> {
            zytunes::library::collapse_ascii_case(self.0.iter().map(|t| t.grouping_artist()))
        }
        fn albums(&self) -> Vec<(&str, &str)> {
            vec![]
        }
        fn artist_tracks<'a>(&'a self, artist: &str) -> Box<dyn Iterator<Item = &'a Track> + 'a> {
            let artist = artist.to_string();
            Box::new(
                self.0
                    .iter()
                    .filter(move |t| t.artist.eq_ignore_ascii_case(&artist)),
            )
        }
        fn album_tracks<'a>(&'a self, _: &str) -> Box<dyn Iterator<Item = &'a Track> + 'a> {
            Box::new(std::iter::empty())
        }
        fn album_tracks_by_artist<'a>(
            &'a self,
            _: &str,
            _: &str,
        ) -> Box<dyn Iterator<Item = &'a Track> + 'a> {
            Box::new(std::iter::empty())
        }
        fn tracks_by_name<'a>(&'a self, _: &str) -> Box<dyn Iterator<Item = &'a Track> + 'a> {
            Box::new(std::iter::empty())
        }
        fn track_count(&self) -> usize {
            self.0.len()
        }
        fn all_tracks(&self) -> Box<dyn Iterator<Item = &Track> + '_> {
            Box::new(self.0.iter())
        }
        fn music_folder(&self) -> Option<&str> {
            Some("/m")
        }
    }

    /// Artists A to E; B, D and E hold one song twice by their tags.
    fn app_with_artists() -> App {
        let mut app = app_with_found();
        let mut tracks = Vec::new();
        for (n, artist) in ["A", "B", "C", "D", "E"].into_iter().enumerate() {
            let twice = matches!(artist, "B" | "D" | "E");
            for (title, i) in [("One", 1), (if twice { "One" } else { "Two" }, 2)] {
                let mut t = file(&format!("/m/{artist}/{n}{title}{i}"), 0).track;
                t.artist = artist.into();
                t.name = title.into();
                tracks.push(t);
            }
        }
        app.library = Some(Box::new(Library(tracks)));
        app.refresh_sidebar();
        app
    }

    /// The artist the last comparison was asked for.
    fn compared(app: &mut App, rx: &mpsc::Receiver<BgCommand>) -> String {
        let cmd = rx.try_recv().ok().or_else(|| app.pending_bg_commands.pop());
        match cmd {
            Some(BgCommand::FindDuplicates { tracks, .. }) => tracks[0].artist.clone(),
            _ => panic!("nothing was compared"),
        }
    }

    fn found_nothing(app: &mut App) {
        let gen = app.dedupe.as_ref().unwrap().gen;
        app.on_duplicates_found(gen, Ok(Some(Report::default())));
    }

    #[test]
    fn stepping_passes_over_artists_without_copies() {
        let (tx, rx) = mpsc::channel();
        let mut app = app_with_artists();
        press(&mut app, &tx, &[KeyCode::Char(']')]);
        assert_eq!(compared(&mut app, &rx), "B", "A had nothing by its tags");
        assert_eq!(app.dedupe.as_ref().unwrap().label, "B");
        let sidebar = &app.sidebar_items[app.sidebar_selected];
        assert!(matches!(sidebar, crate::app::SidebarEntry::Artist(a) if a == "B"));
        // B's audio shows no copy: on to D, past C, without a key.
        found_nothing(&mut app);
        assert_eq!(compared(&mut app, &rx), "D");
        // D has some: stepping stops there, and `s` skips on to E.
        let gen = app.dedupe.as_ref().unwrap().gen;
        let mut report = Report::default();
        report.songs.push(Song {
            keep: file("/m/D/1.flac", 1),
            extras: vec![extra(file("/m/D/1.mp3", 2), vec![])],
        });
        app.on_duplicates_found(gen, Ok(Some(report)));
        assert_eq!(app.dedupe.as_ref().unwrap().stepping, None);
        press(&mut app, &tx, &[KeyCode::Char('s')]);
        assert_eq!(compared(&mut app, &rx), "E");
        found_nothing(&mut app);
        assert!(app.pending_bg_commands.is_empty() && rx.try_recv().is_err());
        let screen = app.dedupe.as_ref().unwrap();
        assert_eq!(
            screen.note.as_ref().unwrap().0,
            "No artist after E has a second copy"
        );
        assert!(
            matches!(&screen.found, Found::Ready(songs) if songs.is_empty()),
            "E's empty result shows, not \"Comparing…\""
        );
        // Back from E: D is the previous artist with copies by its tags.
        press(&mut app, &tx, &[KeyCode::Char('[')]);
        assert_eq!(compared(&mut app, &rx), "D");
    }

    fn moved(app: &mut App, outcome: Outcome) {
        let listed = Ok(outcome.entries.clone());
        app.on_dedupe_done(
            DedupeRun::SetAside,
            Ok(Box::new(DedupeDone {
                outcome,
                playlists: Default::default(),
                listed,
                library: Some(Err("not reread here".into())),
            })),
        );
    }

    #[test]
    fn a_clean_set_aside_moves_on_quietly_and_a_bad_one_stays() {
        let rx = mpsc::channel::<BgCommand>().1;
        let mut app = app_with_artists();
        let set = entry(0, 5, "/m/A/B/1.mp3", "/m/A/B/1.flac");
        let clean = || Outcome {
            entries: vec![set.clone()],
            ..Default::default()
        };
        moved(&mut app, clean());
        app.pending_bg_commands
            .retain(|c| !matches!(c, BgCommand::LoadLibrary { .. }));
        assert_eq!(compared(&mut app, &rx), "B");
        assert!(app.toast_message.is_none());
        // At the end, nothing is said.
        app.dedupe.as_mut().unwrap().artist = Some("E".into());
        moved(&mut app, clean());
        app.pending_bg_commands
            .retain(|c| !matches!(c, BgCommand::LoadLibrary { .. }));
        assert!(app.pending_bg_commands.is_empty());
        assert!(app.dedupe.as_ref().unwrap().note.is_none());

        for bad in [
            Outcome {
                skipped: vec![("/m/A/B/1.mp3".into(), "changed".into())],
                ..clean()
            },
            Outcome {
                stopped: Some("cancelled".into()),
                ..clean()
            },
        ] {
            let mut app = app_with_artists();
            let stopped = bad.stopped.is_some();
            moved(&mut app, bad);
            app.pending_bg_commands
                .retain(|c| !matches!(c, BgCommand::LoadLibrary { .. }));
            assert!(app.pending_bg_commands.is_empty(), "it moved on");
            assert_eq!(app.dedupe.as_ref().unwrap().label, "A / B");
            // A cancel is the user's own doing: no alert.
            assert_eq!(app.toast_message.is_some(), !stopped);
        }
    }

    /// Pretend the audio thread reported `ms` played.
    fn played_to(app: &mut App, ms: u64) {
        app.now_playing.as_mut().unwrap().elapsed_ms = ms;
    }

    fn audio(app: &mut App) -> Vec<String> {
        app.pending_audio_commands
            .drain(..)
            .map(|c| match c {
                AudioCommand::Play { path } => format!("play {path}"),
                AudioCommand::Scrub { delta_ms } => format!("scrub {delta_ms}"),
                AudioCommand::Pause => "pause".into(),
                AudioCommand::Resume => "resume".into(),
                AudioCommand::Stop => "stop".into(),
                AudioCommand::SwapSource {
                    target: crate::audio::SwapTarget::File { path },
                } => format!("swap {path}"),
                _ => "other".into(),
            })
            .collect()
    }

    #[test]
    fn p_plays_each_copy_from_where_the_last_one_was() {
        let (tx, rx) = mpsc::channel();
        let mut app = app_with_found();
        press(&mut app, &tx, &[KeyCode::Down, KeyCode::Char('p')]);
        assert_eq!(audio(&mut app), ["play /m/A/B/1.mp3"]);
        let np = app.now_playing.as_ref().unwrap();
        assert_eq!(np.track_id, None, "comparing does not count as a play");
        played_to(&mut app, 61_000);
        press(&mut app, &tx, &[KeyCode::Up, KeyCode::Char('p')]);
        assert_eq!(audio(&mut app), ["swap /m/A/B/1.flac"]);
        assert_eq!(app.now_playing.as_ref().unwrap().elapsed_ms, 61_000);
        press(&mut app, &tx, &[KeyCode::Char('p'), KeyCode::Char('>')]);
        assert_eq!(audio(&mut app), ["pause", "scrub 5000"]);
        // Paused stays paused across a switch.
        press(&mut app, &tx, &[KeyCode::Down, KeyCode::Char('p')]);
        assert_eq!(audio(&mut app), ["swap /m/A/B/1.mp3"]);
        assert_eq!(
            app.now_playing.as_ref().unwrap().state,
            PlaybackState::Paused
        );
        press(&mut app, &tx, &[KeyCode::Char('p')]);
        assert_eq!(audio(&mut app), ["resume"]);

        // Setting aside stops it, so the copy being heard can move too.
        press(&mut app, &tx, &[KeyCode::Enter, KeyCode::Enter]);
        assert_eq!(audio(&mut app), ["stop"]);
        assert!(app.now_playing.is_none());
        assert_eq!(sent_songs(&rx)[0].1, [PathBuf::from("/m/A/B/1.mp3")]);
    }

    #[test]
    fn a_copy_that_will_not_play_stops_the_comparing() {
        let (tx, _rx) = mpsc::channel();
        let (audio_tx, audio_rx) = mpsc::channel();
        let mut app = app_with_found();
        press(
            &mut app,
            &tx,
            &[KeyCode::Char('p'), KeyCode::Down, KeyCode::Char('p')],
        );
        let error = "no decoder".to_string();
        app.handle_audio_event(
            crate::audio::AudioEvent::SwapFailed {
                error,
                to_stems: false,
            },
            &audio_tx,
        );
        assert!(matches!(audio_rx.try_recv(), Ok(AudioCommand::Stop)));
        assert!(app.now_playing.is_none());
        let toast = &app.toast_message.as_ref().unwrap().0;
        assert_eq!(toast, "Cannot play /m/A/B/1.mp3: no decoder");
    }

    #[test]
    fn p_on_another_song_starts_it_from_the_top() {
        let (tx, _rx) = mpsc::channel();
        let mut app = app_with_found();
        press(&mut app, &tx, &[KeyCode::Char('p')]);
        audio(&mut app);
        played_to(&mut app, 61_000);
        // Down to song 2's kept copy.
        press(
            &mut app,
            &tx,
            &[KeyCode::Down, KeyCode::Down, KeyCode::Down],
        );
        press(&mut app, &tx, &[KeyCode::Char('p')]);
        assert_eq!(audio(&mut app), ["play /m/A/B/2.flac"]);
        assert_eq!(app.now_playing.as_ref().unwrap().elapsed_ms, 0);
        // Its own copy carries on from where it is.
        played_to(&mut app, 9_000);
        press(&mut app, &tx, &[KeyCode::Down, KeyCode::Char('p')]);
        assert_eq!(audio(&mut app), ["swap /m/A/B/2.mp3"]);
    }

    #[test]
    fn copies_set_aside_for_one_kept_copy_are_one_song() {
        let mut app = app_with_found();
        let screen = app.dedupe.as_mut().unwrap();
        screen.aside = Aside::Ready(vec![
            entry(0, 5, "/m/X/Y/1.mp3", "/m/X/Y/1.flac"),
            entry(1, 5, "/m/X/Y/1 (2).mp3", "/m/X/Y/1.flac"),
            entry(2, 5, "/m/X/Y/2.mp3", "/m/X/Y/2.flac"),
        ]);
        let screen = app.dedupe.as_ref().unwrap();
        let at = |n: &str| Path::new("/Duplicates").join(n);
        assert!(screen.same_song(&at("X/Y/1.mp3"), &at("X/Y/1 (2).mp3")));
        assert!(screen.same_song(&at("X/Y/1.mp3"), Path::new("/m/X/Y/1.flac")));
        assert!(!screen.same_song(&at("X/Y/1.mp3"), &at("X/Y/2.mp3")));
        assert!(!screen.same_song(Path::new("/m/A/B/1.flac"), Path::new("/m/A/B/2.mp3")));
    }

    #[test]
    fn p_starts_a_copy_from_the_top_over_other_music() {
        let (tx, _rx) = mpsc::channel();
        let mut app = app_with_found();
        press(&mut app, &tx, &[KeyCode::Char('p')]);
        played_to(&mut app, 30_000);
        app.dedupe.as_mut().unwrap().previewing = None;
        press(&mut app, &tx, &[KeyCode::Down, KeyCode::Char('p')]);
        assert_eq!(audio(&mut app).last().unwrap(), "play /m/A/B/1.mp3");
    }

    #[test]
    fn a_reopened_screen_ignores_a_comparison_the_last_one_started() {
        let (tx, rx) = mpsc::channel();
        let mut app = app_with_artists();
        app.dedupe = None;
        let started = |rx: &mpsc::Receiver<BgCommand>| {
            rx.try_iter()
                .find_map(|c| match c {
                    BgCommand::FindDuplicates { gen, .. } => Some(gen),
                    _ => None,
                })
                .expect("a comparison was started")
        };
        app.sidebar_selected = 0;
        app.open_dedupe(&tx);
        let old = started(&rx);
        app.close_dedupe();
        app.open_dedupe(&tx);
        let new = started(&rx);
        assert_ne!(old, new);
        let mut stale = Report::default();
        stale.songs.push(Song {
            keep: file("/m/Z/1.flac", 1),
            extras: vec![extra(file("/m/Z/1.mp3", 2), vec![])],
        });
        app.on_duplicates_found(old, Ok(Some(stale)));
        assert!(matches!(
            app.dedupe.as_ref().unwrap().found,
            Found::Comparing { .. }
        ));
    }

    #[test]
    fn ctrl_c_still_quits_from_the_screen() {
        let (tx, _rx) = mpsc::channel();
        let mut app = app_with_found();
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), crossterm::event::KeyModifiers::CONTROL);
        assert!(!app.handle_dedupe_key(ctrl_c, &tx), "left to the quit key");
        assert!(app.handle_dedupe_key(KeyEvent::from(KeyCode::Down), &tx));
    }

    #[test]
    fn stepping_needs_an_artist_to_start_from() {
        let (tx, rx) = mpsc::channel();
        let mut app = app_with_artists();
        app.dedupe.as_mut().unwrap().artist = None;
        press(&mut app, &tx, &[KeyCode::Char(']')]);
        assert!(rx.try_recv().is_err());
        assert!(app.dedupe.as_ref().unwrap().note.as_ref().unwrap().1);
    }

    #[test]
    fn x_sends_set_aside_copies_to_the_trash_after_a_confirm() {
        let (tx, rx) = mpsc::channel();
        let mut app = app_with_found();
        let screen = app.dedupe.as_mut().unwrap();
        screen.tab = DedupeTab::SetAside;
        screen.aside = Aside::Ready(vec![
            entry(0, 5, "/m/A/B/1.mp3", "/m/A/B/1.flac"),
            entry(1, 9, "/m/A/B/2.mp3", "/m/A/B/2.flac"),
        ]);
        press(&mut app, &tx, &[KeyCode::Char('x')]);
        assert_eq!(
            app.dedupe.as_ref().unwrap().confirm,
            Some(DedupeConfirm::Delete {
                ids: vec![1],
                bytes: 1_000_000
            })
        );
        assert!(rx.try_recv().is_err(), "x only asks");
        press(&mut app, &tx, &[KeyCode::Char('y')]);
        assert!(matches!(rx.try_recv(), Ok(BgCommand::DedupeDelete { ids, .. }) if ids == [1]));
    }

    #[test]
    fn x_waits_for_a_device_transfer() {
        let (tx, rx) = mpsc::channel();
        let mut app = app_with_found();
        app.sync.status = SyncStatus::Running {
            current: 0,
            total: 1,
        };
        let screen = app.dedupe.as_mut().unwrap();
        screen.tab = DedupeTab::SetAside;
        screen.aside = Aside::Ready(vec![entry(0, 5, "/m/A/B/1.mp3", "/m/A/B/1.flac")]);
        press(&mut app, &tx, &[KeyCode::Char('x'), KeyCode::Char('y')]);
        assert!(app.dedupe.as_ref().unwrap().confirm.is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_delete_points_nothing_at_the_kept_copys_old_name() {
        // The kept copy took the plain name the deleted one gave up; the
        // queue holds that name and must keep it.
        let mut app = app_with_found();
        app.sync.queue.push(QueuedItem {
            label: "B".into(),
            tracks: vec![SyncItem {
                artist: "A".into(),
                album: "B".into(),
                name: "Song".into(),
                location: "/m/A/B/1.mp3".into(),
                track_number: None,
                genre: None,
                overwrite_targets: vec![],
            }],
        });
        let mut deleted = entry(0, 5, "/m/A/B/1.mp3", "/m/A/B/1 (2).mp3");
        deleted.kept_renamed = Some(("/m/A/B/1 (2).mp3".into(), "/m/A/B/1.mp3".into()));
        app.on_dedupe_done(
            DedupeRun::Delete,
            Ok(Box::new(DedupeDone {
                outcome: Outcome {
                    entries: vec![deleted],
                    ..Default::default()
                },
                playlists: Default::default(),
                listed: Ok(vec![]),
                library: None,
            })),
        );
        assert_eq!(app.sync.queue[0].tracks[0].location, "/m/A/B/1.mp3");
    }

    #[test]
    fn a_deleted_copy_hands_its_plays_to_the_kept_one() {
        let mut app = app_with_found();
        app.local_plays.record_play(2, 100);
        app.local_plays.record_play(1, 50);
        let deleted = entry(0, 5, "/m/A/B/1.mp3", "/m/A/B/1.flac");
        app.on_dedupe_done(
            DedupeRun::Delete,
            Ok(Box::new(DedupeDone {
                outcome: Outcome {
                    entries: vec![deleted],
                    ..Default::default()
                },
                playlists: Default::default(),
                listed: Ok(vec![]),
                library: None,
            })),
        );
        assert!(app.local_plays.get(2).is_none());
        assert_eq!(app.local_plays.get(1).unwrap().play_count, 2);
        let screen = app.dedupe.as_ref().unwrap();
        assert_eq!(
            screen.note.as_ref().unwrap().0,
            "Moved 1 copy(ies), 976.6 KB, to the trash"
        );
        assert!(!app
            .pending_bg_commands
            .iter()
            .any(|c| matches!(c, BgCommand::LoadLibrary { .. })));
        assert!(matches!(&screen.found, Found::Ready(songs) if songs[0].song.extras.len() == 2));
    }

    #[test]
    fn a_stale_or_failed_comparison_does_not_land() {
        let mut app = app_with_found();
        app.on_duplicates_found(7, Err("boom".into()));
        assert!(matches!(
            app.dedupe.as_ref().unwrap().found,
            Found::Ready(_)
        ));
        app.on_duplicates_found(1, Err("boom".into()));
        assert!(matches!(&app.dedupe.as_ref().unwrap().found, Found::Failed(w) if w == "boom"));
    }
}
