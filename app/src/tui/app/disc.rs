//! The Disc view's App side: following the poll, the `v` jump and the
//! one-time import offer, the view's keys, playing the disc, and eject.
//! The CD state itself (sessions, rows, transitions) is in
//! `disc_state.rs`.

use std::sync::{mpsc, Arc};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::disc_state::DiscMatch;
use super::{App, BrowseMode, CdOrigin, DiscPhase, PlayOrigin, TrackInfo};
use crate::audio::AudioCommand;
use crate::background::{BgCommand, CdStatusEvent};

impl App {
    /// Apply a `DetectCd` status and keep the Disc view in step with it:
    /// leave the view when the disc is gone, start a newly inserted disc's
    /// intro when the user is already looking, and offer the import popup.
    pub(super) fn on_cd_status(&mut self, status: CdStatusEvent) {
        self.cd.apply_status(status);
        let disc_id = self
            .cd
            .disc
            .as_ref()
            .filter(|d| d.ejected_at.is_none())
            .map(|d| d.mb_disc_id.as_str());
        if self
            .playing_cd()
            .is_some_and(|cd| Some(cd.mb_disc_id.as_str()) != disc_id)
        {
            self.stop_cd_playback();
        }
        if self.browse_mode == BrowseMode::Disc {
            if self.cd.disc.is_some() {
                self.on_disc_view_opened();
            } else {
                self.set_browse_mode(BrowseMode::Library);
            }
        }
    }

    /// A finished rip ejected the disc while the Disc view showed it. Mark
    /// the session so the view stays up with the results; off the view,
    /// the next poll simply drops it.
    pub(super) fn on_rip_ejected(&mut self) {
        if self.browse_mode != BrowseMode::Disc {
            return;
        }
        let frame = self.anim_frame;
        if let Some(disc) = self.cd.disc.as_mut() {
            disc.ejected_at = Some(frame);
        }
    }

    /// The Disc view shows a disc a rip has ejected (no disc in the drive).
    pub fn disc_ejected(&self) -> bool {
        self.cd
            .disc
            .as_ref()
            .is_some_and(|d| d.ejected_at.is_some())
    }

    /// A disc is in that the user has not opened yet: the footer alerts
    /// and `v` goes straight to it.
    pub fn disc_alert_active(&self) -> bool {
        self.browse_mode != BrowseMode::Disc && self.cd.disc.as_ref().is_some_and(|d| !d.visited)
    }

    /// The Disc view is showing the current disc (on entry, or a disc
    /// arriving while it is open). Idempotent.
    pub(super) fn on_disc_view_opened(&mut self) {
        let frame = self.anim_frame;
        if let Some(disc) = self.cd.disc.as_mut() {
            disc.visited = true;
            disc.intro_frame.get_or_insert(frame);
        }
        self.maybe_offer_import();
    }

    /// Open the import popup by itself, once per disc: only on the Disc
    /// view, once MusicBrainz has matched the disc, with no rip running
    /// and nothing else holding the keyboard. Polls re-send the settled
    /// status, so an offer held back by a modal is retried on the next one.
    fn maybe_offer_import(&mut self) {
        let ready = self.browse_mode == BrowseMode::Disc
            && self.cd.rip.is_none()
            && !self.disc_ejected()
            && !self.modal_open()
            && self
                .cd
                .disc
                .as_ref()
                .is_some_and(|d| d.phase == DiscPhase::Identified && !d.import_offered);
        if !ready {
            return;
        }
        if let Some(disc) = self.cd.disc.as_mut() {
            disc.import_offered = true;
        }
        self.handle_cd_import_key();
    }

    /// The Disc view's own keys. The view replaces the browser, so the
    /// dispatcher sends anything this does not claim to the app-wide key
    /// map only ([`App::handle_app_key`]), never to the browser's.
    pub(super) fn handle_disc_view_key(
        &mut self,
        key: KeyEvent,
        audio_tx: &mpsc::Sender<AudioCommand>,
    ) -> bool {
        if self.browse_mode != BrowseMode::Disc || key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_disc_cursor(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_disc_cursor(1),
            KeyCode::PageUp => self.move_disc_cursor(-10),
            KeyCode::PageDown => self.move_disc_cursor(10),
            KeyCode::Home => self.move_disc_cursor(isize::MIN),
            KeyCode::End => self.move_disc_cursor(isize::MAX),
            KeyCode::Enter => self.play_disc_track(audio_tx),
            // Space starts the cursor's track when nothing is loaded;
            // otherwise it is the usual pause / resume.
            KeyCode::Char(' ') if self.now_playing.is_none() => self.play_disc_track(audio_tx),
            KeyCode::Char('e') => self.eject_disc(),
            KeyCode::Char('[') => self.cycle_disc_match(false),
            KeyCode::Char(']') => self.cycle_disc_match(true),
            KeyCode::Char('R') => self.relookup_disc(),
            KeyCode::Char('/') => self.open_disc_search(),
            KeyCode::Char(c @ ('d' | 'D')) => self.cycle_disc_medium(c == 'd'),
            _ => return false,
        }
        true
    }

    /// Show the previous / next MusicBrainz match for the disc. Refused
    /// while ripping: the rows carry the rip's release until it ends.
    fn cycle_disc_match(&mut self, forward: bool) {
        if self.cd.rip.is_some() {
            self.set_toast("The rip's release stays until it ends".into(), true);
            return;
        }
        let Some(disc) = self.cd.disc.as_mut() else {
            return;
        };
        if !disc.cycle_match(forward) {
            let why = if disc.matches.is_empty() {
                "No MusicBrainz match to choose from — R looks it up again, / searches"
            } else {
                "MusicBrainz has only this match for the disc"
            };
            self.set_toast(why.into(), false);
            return;
        }
        let n = disc.matches.len();
        let idx = disc.match_idx;
        let label = disc.current_match().map(match_label).unwrap_or_default();
        self.set_toast(format!("Match {}/{n}: {label}", idx + 1), false);
    }

    /// Show the next / previous disc of the match's set as the one in the
    /// drive. Refused while ripping, like the match itself.
    fn cycle_disc_medium(&mut self, forward: bool) {
        if self.cd.rip.is_some() {
            self.set_toast("The rip's release stays until it ends".into(), true);
            return;
        }
        let Some(disc) = self.cd.disc.as_mut() else {
            return;
        };
        if !disc.cycle_medium(forward) {
            let why = if disc.matches.is_empty() {
                "No MusicBrainz match yet — / searches for one"
            } else {
                "This release has only the one disc"
            };
            self.set_toast(why.into(), false);
            return;
        }
        let label = disc.current_match().map(match_label).unwrap_or_default();
        self.set_toast(label, false);
    }

    /// Ask MusicBrainz about the disc again now, instead of waiting out a
    /// failed lookup's retry, or to refresh a match. Refused while a rip
    /// reads the drive; CD playback stops (the TOC read would seek it).
    fn relookup_disc(&mut self) {
        if self.disc_ejected() || self.cd.disc.is_none() {
            return;
        }
        if self.cd.rip.is_some() {
            self.set_toast(
                "Wait for the rip to end before looking the disc up again".into(),
                true,
            );
            return;
        }
        // Playing would race the TOC read for the drive.
        self.stop_cd_playback();
        self.cd.last_request = Some(std::time::Instant::now());
        self.cd.detect_in_flight = true;
        self.pending_bg_commands.push(BgCommand::DetectCd {
            mb_base_url: self.mb_base_url.clone(),
            mb_user_agent: self.mb_user_agent.clone(),
            relookup: true,
        });
        self.set_toast("Asking MusicBrainz about the disc again…".into(), false);
    }

    fn move_disc_cursor(&mut self, delta: isize) {
        let Some(disc) = self.cd.disc.as_mut() else {
            return;
        };
        let last = disc.rows.len().saturating_sub(1);
        disc.cursor = disc.cursor.saturating_add_signed(delta).min(last);
    }

    /// Eject the disc. Refused while a rip is reading it.
    fn eject_disc(&mut self) {
        if self.disc_ejected() {
            return;
        }
        if self.cd.rip.is_some() {
            self.set_toast("Cancel the rip (c) before ejecting".into(), true);
            return;
        }
        let Some(disc) = &self.cd.disc else {
            return;
        };
        let drive_path = disc.drive.path.clone();
        self.stop_cd_playback();
        self.pending_bg_commands
            .push(BgCommand::EjectCd { drive_path });
        self.set_toast("Ejecting disc…".into(), false);
    }

    /// Play the track under the Disc view's cursor, with the disc's tracks
    /// as the session's playlist (next / previous / auto-advance walk the
    /// disc). Refused while a rip is reading the drive. Enter on the
    /// track already loaded resumes or restarts it instead.
    pub(super) fn play_disc_track(&mut self, audio_tx: &mpsc::Sender<AudioCommand>) {
        if self.disc_ejected() {
            self.set_toast("The disc was ejected — put it back in to play".into(), true);
            return;
        }
        if self.cd.rip.is_some() {
            self.set_toast(
                "Playback is paused while ripping — c cancels the rip".into(),
                true,
            );
            return;
        }
        let Some(index) = self
            .cd
            .disc
            .as_ref()
            .filter(|d| !d.rows.is_empty())
            .map(|d| d.cursor.min(d.rows.len() - 1))
        else {
            return;
        };
        if self.playing_disc_row() == Some(index) && self.resume_or_restart_current(audio_tx) {
            return;
        }
        let Some(disc) = &self.cd.disc else {
            return;
        };
        let artist = disc.artist.clone().unwrap_or_default();
        let album = disc.album.clone().unwrap_or_default();
        let playlist: Arc<[TrackInfo]> = disc
            .rows
            .iter()
            .map(|row| {
                TrackInfo::new(
                    row.title.clone(),
                    artist.clone(),
                    album.clone(),
                    row.length_ms,
                    Some("Audio CD".into()),
                    None,
                    Some(u32::from(row.position)),
                    None,
                    None,
                    false,
                )
            })
            .collect();
        let origin = PlayOrigin::Cd(Arc::new(CdOrigin {
            drive: disc.drive.path.clone(),
            toc: disc.toc.clone(),
            mb_disc_id: disc.mb_disc_id.clone(),
            positions: disc.rows.iter().map(|row| row.position).collect(),
        }));
        self.record_now_playing_skip();
        self.play_from_playlist(index, playlist, origin, audio_tx);
    }

    /// The disc the current session plays from, if it is a CD session.
    pub(crate) fn playing_cd(&self) -> Option<&CdOrigin> {
        match &self.now_playing.as_ref()?.origin {
            PlayOrigin::Cd(cd) => Some(cd),
            PlayOrigin::Files => None,
        }
    }

    /// Row of the disc the current session is playing, when it plays this
    /// disc.
    pub fn playing_disc_row(&self) -> Option<usize> {
        let disc = self.cd.disc.as_ref()?;
        let cd = self.playing_cd()?;
        (cd.mb_disc_id == disc.mb_disc_id)
            .then(|| self.now_playing.as_ref().map(|np| np.track_index))?
    }

    /// End a CD session (the disc is leaving, or a rip needs the drive).
    /// A no-op for any other session. Queued, since event handlers have
    /// no audio sender.
    pub(super) fn stop_cd_playback(&mut self) {
        if self.playing_cd().is_none() {
            return;
        }
        self.reset_stems_for_track_change();
        self.pending_audio_commands.push(AudioCommand::Stop);
        self.now_playing = None;
    }

    /// The worker ran an eject. Poll right away so the view closes as
    /// soon as the drive reads empty instead of up to 5 s later.
    pub(super) fn on_cd_ejected(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => self.cd.last_request = None,
            Err(e) => self.set_toast(format!("Eject failed: {e}"), true),
        }
    }
}

/// A match as the view names it:
/// `Artist — Album (disc 2/2) (GB · 1977 · 0123…)`.
fn match_label(m: &DiscMatch) -> String {
    match release_details(&m.release) {
        d if d.is_empty() => m.label(),
        d => format!("{} ({d})", m.label()),
    }
}

/// What tells one pressing from another: country, date, barcode.
pub fn release_details(release: &zytunes::musicbrainz::Release) -> String {
    [
        release.country.clone(),
        release.date.clone(),
        release.barcode.clone().filter(|b| !b.is_empty()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::super::disc_state::fixtures::*;
    use super::*;
    use crate::background::RipEvent;
    use std::path::PathBuf;
    use std::time::Instant;
    use zytunes::cd::discid::DiscToc;

    // -- App-level: the Disc view's mode, popup, keys --

    fn press(app: &mut App, code: KeyCode) {
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let (audio_tx, _audio_rx) = std::sync::mpsc::channel();
        app.handle_key(
            KeyEvent::new(code, KeyModifiers::empty()),
            &cmd_tx,
            &audio_tx,
        );
    }

    /// App with an identified three-track disc the user has not opened.
    fn app_with_disc() -> App {
        let mut app = App::new();
        app.on_cd_status(identified("d1", release("r1", &["A", "B", "C"])));
        app
    }

    #[test]
    fn v_jumps_to_an_unopened_disc_then_cycles_through_it() {
        let mut app = app_with_disc();
        assert!(app.disc_alert_active());
        app.toggle_browse_mode();
        assert_eq!(
            app.browse_mode,
            BrowseMode::Disc,
            "alert's v goes straight there"
        );
        assert!(!app.disc_alert_active());
        app.close_import_overlay();

        let mut seen = Vec::new();
        for _ in 0..3 {
            app.toggle_browse_mode();
            seen.push(app.browse_mode);
        }
        assert_eq!(
            seen,
            [BrowseMode::Library, BrowseMode::Playlists, BrowseMode::Disc]
        );
    }

    #[test]
    fn the_cycle_skips_disc_with_an_empty_drive() {
        let mut app = App::new();
        app.toggle_browse_mode();
        app.toggle_browse_mode();
        assert_eq!(app.browse_mode, BrowseMode::Library);
    }

    #[test]
    fn the_view_closes_when_the_disc_leaves() {
        let mut app = app_with_disc();
        app.toggle_browse_mode();
        app.close_import_overlay();
        app.on_cd_status(CdStatusEvent::NoMedia);
        assert_eq!(app.browse_mode, BrowseMode::Library);
    }

    #[test]
    fn the_import_popup_opens_by_itself_once_per_disc() {
        let mut app = app_with_disc();
        assert!(app.import_overlay.is_none(), "not off the Disc view");
        app.toggle_browse_mode();
        assert!(app.import_overlay.is_some(), "opens on entering the view");

        app.close_import_overlay();
        app.toggle_browse_mode(); // → Library
        app.toggle_browse_mode(); // → Playlists
        app.toggle_browse_mode(); // → Disc
        app.on_cd_status(identified("d1", release("r1", &["A", "B", "C"])));
        assert!(app.import_overlay.is_none(), "dismissed stays dismissed");

        press(&mut app, KeyCode::Char('i'));
        assert!(app.import_overlay.is_some(), "i reopens it");
    }

    #[test]
    fn a_match_arriving_on_the_open_view_offers_the_popup() {
        let mut app = App::new();
        app.on_cd_status(reading("d1"));
        app.toggle_browse_mode();
        assert_eq!(app.browse_mode, BrowseMode::Disc);
        assert!(app.import_overlay.is_none(), "nothing to import yet");
        app.on_cd_status(identified("d1", release("r1", &["A", "B", "C"])));
        assert!(app.import_overlay.is_some());
    }

    #[test]
    fn no_popup_while_a_rip_runs() {
        let mut app = app_with_disc();
        app.cd.apply_rip_event(RipEvent::Started {
            position: 1,
            current: 1,
            total: 1,
        });
        app.toggle_browse_mode();
        assert!(app.import_overlay.is_none());
    }

    #[test]
    fn a_new_disc_on_the_open_view_starts_its_intro_and_clears_the_alert() {
        let mut app = app_with_disc();
        app.toggle_browse_mode();
        app.close_import_overlay();
        app.anim_frame = 500;
        app.on_cd_status(reading("d2"));
        let disc = app.cd.disc.as_ref().unwrap();
        assert_eq!(disc.intro_frame, Some(500));
        assert!(disc.visited);
    }

    #[test]
    fn disc_keys_move_the_cursor_and_swallow_browser_keys() {
        let mut app = app_with_disc();
        app.toggle_browse_mode();
        app.close_import_overlay();
        for _ in 0..5 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(
            app.cd.disc.as_ref().unwrap().cursor,
            2,
            "clamped to the last row"
        );
        press(&mut app, KeyCode::Up);
        assert_eq!(app.cd.disc.as_ref().unwrap().cursor, 1);

        // Browser keys never reach the hidden browser: `a` would queue
        // its selection, `2` switch its sidebar, Tab move its focus.
        let panel = app.active_panel;
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Char('2'));
        press(&mut app, KeyCode::Tab);
        assert!(app.sync.queue.is_empty());
        assert_eq!(app.sidebar_mode, super::super::SidebarMode::Artists);
        assert_eq!(app.active_panel, panel);
        // App-wide keys still work.
        press(&mut app, KeyCode::Char('?'));
        assert!(app.show_help);
    }

    #[test]
    fn eject_is_refused_mid_rip_and_sent_otherwise() {
        let mut app = app_with_disc();
        app.toggle_browse_mode();
        app.close_import_overlay();
        app.cd.apply_rip_event(RipEvent::Started {
            position: 1,
            current: 1,
            total: 1,
        });
        press(&mut app, KeyCode::Char('e'));
        assert!(!app
            .pending_bg_commands
            .iter()
            .any(|c| matches!(c, BgCommand::EjectCd { .. })));

        app.cd.rip = None;
        press(&mut app, KeyCode::Char('e'));
        assert!(app
            .pending_bg_commands
            .iter()
            .any(|c| matches!(c, BgCommand::EjectCd { drive_path } if drive_path == &PathBuf::from("/dev/sr0"))));

        app.cd.last_request = Some(Instant::now());
        app.on_cd_ejected(Ok(()));
        assert!(app.cd.last_request.is_none(), "polls right away");
    }

    // -- Choosing the match, looking the disc up again --

    #[test]
    fn brackets_on_the_view_pick_the_match_the_popup_opens_on() {
        let mut app = App::new();
        app.on_cd_status(two_matches("d1"));
        app.toggle_browse_mode();
        app.close_import_overlay();
        press(&mut app, KeyCode::Char(']'));
        assert_eq!(titles(&app.cd), ["X", "Y", "Z"]);
        press(&mut app, KeyCode::Char('i'));
        let overlay = app.import_overlay.as_ref().expect("popup");
        assert_eq!(overlay.current_release().id, "r2");
    }

    #[test]
    fn a_match_picked_in_the_popup_stays_on_the_view() {
        let mut app = App::new();
        app.on_cd_status(two_matches("d1"));
        app.toggle_browse_mode();
        assert!(app.import_overlay.is_some());
        press(&mut app, KeyCode::Char(']'));
        press(&mut app, KeyCode::Esc);
        assert!(app.import_overlay.is_none());
        assert_eq!(app.cd.disc.as_ref().unwrap().match_idx, 1);
        assert_eq!(titles(&app.cd), ["X", "Y", "Z"]);
    }

    #[test]
    fn d_on_the_view_switches_the_disc_of_the_set_and_the_popup_follows() {
        let mut app = App::new();
        // Nothing tells the discs apart: it opens on disc 1.
        let set = two_disc_release("set", &["A", "B", "C"], &["X", "Y", "Z"], [&[], &[]]);
        app.on_cd_status(identified("d2", set));
        app.toggle_browse_mode();
        app.close_import_overlay();
        assert_eq!(titles(&app.cd), ["A", "B", "C"]);

        press(&mut app, KeyCode::Char('d'));
        assert_eq!(titles(&app.cd), ["X", "Y", "Z"]);
        press(&mut app, KeyCode::Char('i'));
        let overlay = app.import_overlay.as_ref().expect("popup");
        assert_eq!(overlay.current_tracks()[0].title, "X");

        // Switching back in the popup carries back to the view on close.
        press(&mut app, KeyCode::Char('D'));
        press(&mut app, KeyCode::Esc);
        assert_eq!(titles(&app.cd), ["A", "B", "C"]);
    }

    #[test]
    fn the_disc_of_the_set_cannot_change_mid_rip() {
        let mut app = App::new();
        let set = two_disc_release("set", &["A", "B", "C"], &["X", "Y", "Z"], [&[], &[]]);
        app.on_cd_status(identified("d2", set));
        app.toggle_browse_mode();
        app.close_import_overlay();
        app.cd.apply_rip_event(RipEvent::Started {
            position: 1,
            current: 1,
            total: 1,
        });
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(titles(&app.cd), ["A", "B", "C"]);
    }

    #[test]
    fn the_match_cannot_change_mid_rip() {
        let mut app = App::new();
        app.on_cd_status(two_matches("d1"));
        app.toggle_browse_mode();
        app.close_import_overlay();
        app.cd.apply_rip_event(RipEvent::Started {
            position: 1,
            current: 1,
            total: 1,
        });
        press(&mut app, KeyCode::Char(']'));
        assert_eq!(app.cd.disc.as_ref().unwrap().match_idx, 0);
    }

    fn relookups(app: &App) -> usize {
        app.pending_bg_commands
            .iter()
            .filter(|c| matches!(c, BgCommand::DetectCd { relookup: true, .. }))
            .count()
    }

    #[test]
    fn r_asks_musicbrainz_again_and_stops_cd_playback_first() {
        let (mut app, _rx, tx) = on_disc_view();
        key_with(&mut app, KeyCode::Enter, &tx);
        assert!(app.playing_cd().is_some());
        key_with(&mut app, KeyCode::Char('R'), &tx);
        assert_eq!(relookups(&app), 1);
        assert!(app.cd.detect_in_flight, "the poll waits for its answer");
        assert!(app.now_playing.is_none(), "the TOC read needs the drive");
    }

    #[test]
    fn r_is_refused_mid_rip() {
        let (mut app, _rx, tx) = on_disc_view();
        app.cd.apply_rip_event(RipEvent::Started {
            position: 1,
            current: 1,
            total: 1,
        });
        key_with(&mut app, KeyCode::Char('R'), &tx);
        assert_eq!(relookups(&app), 0);
    }

    #[test]
    fn a_dispatched_rip_is_cancellable_before_its_first_track_starts() {
        let (mut app, _rx, tx) = on_disc_view();
        app.music_dir_cache = Some(PathBuf::from("/tmp/zytunes-disc-cancel-early"));
        app.handle_cd_import_key();
        app.confirm_import();
        let cancel = app
            .pending_bg_commands
            .iter()
            .find_map(|c| match c {
                BgCommand::RipAndImport(req) => Some(Arc::clone(&req.cancel)),
                _ => None,
            })
            .expect("rip dispatched");
        // `c` cancels, not connects, even before the worker's `Started`.
        key_with(&mut app, KeyCode::Char('c'), &tx);
        assert!(cancel.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!app
            .pending_bg_commands
            .iter()
            .any(|c| matches!(c, BgCommand::Connect)));
    }

    // -- CD playback --

    /// `app_with_disc` opened on the Disc view, popup closed, with an
    /// audio channel to watch.
    fn on_disc_view() -> (
        App,
        std::sync::mpsc::Receiver<AudioCommand>,
        mpsc::Sender<AudioCommand>,
    ) {
        let mut app = app_with_disc();
        app.toggle_browse_mode();
        app.close_import_overlay();
        let (tx, rx) = mpsc::channel();
        (app, rx, tx)
    }

    fn played_track(rx: &mpsc::Receiver<AudioCommand>) -> Option<u8> {
        rx.try_iter().find_map(|c| match c {
            AudioCommand::PlayCd { track, disc } => {
                assert_eq!(disc.drive, PathBuf::from("/dev/sr0"));
                Some(track)
            }
            _ => None,
        })
    }

    fn key_with(app: &mut App, code: KeyCode, audio_tx: &mpsc::Sender<AudioCommand>) {
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        app.handle_key(
            KeyEvent::new(code, KeyModifiers::empty()),
            &cmd_tx,
            audio_tx,
        );
    }

    #[test]
    fn enter_plays_the_cursors_track_off_the_disc_and_n_walks_the_disc() {
        let (mut app, rx, tx) = on_disc_view();
        key_with(&mut app, KeyCode::Down, &tx);
        key_with(&mut app, KeyCode::Enter, &tx);
        assert_eq!(played_track(&rx), Some(2));
        let np = app.now_playing.as_ref().expect("playing");
        assert_eq!(np.track_name, "B");
        assert_eq!(np.album, "Album");
        assert_eq!(np.playlist.len(), 3);
        assert_eq!(np.track_id, None, "a CD track is not a library track");
        assert_eq!(app.playing_disc_row(), Some(1));

        key_with(&mut app, KeyCode::Char('n'), &tx);
        assert_eq!(played_track(&rx), Some(3), "next stays on the disc");
    }

    #[test]
    fn enter_on_the_loaded_track_restarts_it_instead_of_reopening_the_drive() {
        let (mut app, rx, tx) = on_disc_view();
        key_with(&mut app, KeyCode::Enter, &tx);
        assert_eq!(played_track(&rx), Some(1));
        key_with(&mut app, KeyCode::Enter, &tx);
        let cmds: Vec<_> = rx.try_iter().collect();
        assert!(cmds.iter().any(|c| matches!(c, AudioCommand::Scrub { .. })));
        assert!(!cmds
            .iter()
            .any(|c| matches!(c, AudioCommand::PlayCd { .. })));
    }

    #[test]
    fn space_with_nothing_loaded_plays_the_cursors_track() {
        let (mut app, rx, tx) = on_disc_view();
        key_with(&mut app, KeyCode::Char(' '), &tx);
        assert_eq!(played_track(&rx), Some(1));
        key_with(&mut app, KeyCode::Char(' '), &tx);
        assert!(rx.try_iter().any(|c| matches!(c, AudioCommand::Pause)));
    }

    #[test]
    fn playback_is_refused_while_ripping() {
        let (mut app, rx, tx) = on_disc_view();
        app.cd.apply_rip_event(RipEvent::Started {
            position: 1,
            current: 1,
            total: 1,
        });
        key_with(&mut app, KeyCode::Enter, &tx);
        assert_eq!(played_track(&rx), None);
        assert!(app.now_playing.is_none());
    }

    #[test]
    fn starting_a_rip_stops_cd_playback() {
        let (mut app, _rx, tx) = on_disc_view();
        app.music_dir_cache = Some(PathBuf::from("/tmp/zytunes-disc-rip-stop"));
        key_with(&mut app, KeyCode::Enter, &tx);
        assert!(app.now_playing.is_some());
        app.handle_cd_import_key();
        app.confirm_import();
        assert!(app.now_playing.is_none());
        assert!(app
            .pending_audio_commands
            .iter()
            .any(|c| matches!(c, AudioCommand::Stop)));
    }

    #[test]
    fn the_disc_leaving_or_changing_stops_its_playback() {
        let (mut app, _rx, tx) = on_disc_view();
        key_with(&mut app, KeyCode::Enter, &tx);
        // The same disc re-polled keeps playing.
        app.on_cd_status(identified("d1", release("r1", &["A", "B", "C"])));
        assert!(app.now_playing.is_some());
        app.on_cd_status(reading("d2"));
        assert!(app.now_playing.is_none(), "another disc went in");
    }

    #[test]
    fn eject_stops_cd_playback_first() {
        let (mut app, _rx, tx) = on_disc_view();
        key_with(&mut app, KeyCode::Enter, &tx);
        key_with(&mut app, KeyCode::Char('e'), &tx);
        assert!(app.now_playing.is_none());
    }

    #[test]
    fn stems_are_refused_for_a_cd_track() {
        let (mut app, _rx, tx) = on_disc_view();
        key_with(&mut app, KeyCode::Enter, &tx);
        app.press_stem_mode();
        assert!(!app
            .pending_bg_commands
            .iter()
            .any(|c| matches!(c, BgCommand::SeparateStems { .. })));
        let (msg, _, is_error) = app.toast_message.as_ref().unwrap();
        assert!(msg.contains("import the disc"));
        assert!(is_error);
    }

    // -- Auto-eject after a rip --

    fn complete(app: &mut App, ejected: bool) {
        app.handle_bg_event(crate::background::BgEvent::RipEvent(RipEvent::Complete {
            ripped: 3,
            failed: 0,
            cancelled: false,
            ejected,
        }));
    }

    #[test]
    fn a_rip_that_ejects_on_the_view_keeps_its_results_up() {
        let (mut app, _rx, tx) = on_disc_view();
        app.anim_frame = 900;
        complete(&mut app, true);
        assert_eq!(app.cd.disc.as_ref().unwrap().ejected_at, Some(900));

        // The poll sees the empty drive: the view stays.
        app.on_cd_status(CdStatusEvent::NoMedia);
        assert_eq!(app.browse_mode, BrowseMode::Disc);
        assert!(app.disc_ejected());

        // Nothing to play, nothing to eject, no popup.
        key_with(&mut app, KeyCode::Enter, &tx);
        assert!(app.now_playing.is_none());
        assert!(app.toast_message.as_ref().unwrap().0.contains("ejected"));
        key_with(&mut app, KeyCode::Char('e'), &tx);
        assert!(!app
            .pending_bg_commands
            .iter()
            .any(|c| matches!(c, BgCommand::EjectCd { .. })));
        assert!(app.import_overlay.is_none());

        // Leaving lets the results go; the cycle no longer offers Disc.
        app.toggle_browse_mode();
        assert_eq!(app.browse_mode, BrowseMode::Library);
        assert!(app.cd.disc.is_none());
    }

    #[test]
    fn an_unreadable_drive_keeps_the_ejected_results_too() {
        let (mut app, _rx, _tx) = on_disc_view();
        complete(&mut app, true);
        app.on_cd_status(CdStatusEvent::UnknownDisc {
            drive: drive(),
            toc: DiscToc {
                first_track: 0,
                last_track: 0,
                lead_out_lba: 0,
                tracks: vec![],
            },
            mb_disc_id: String::new(),
            reason: "IO".into(),
        });
        assert_eq!(app.browse_mode, BrowseMode::Disc);
        assert!(app.disc_ejected());
    }

    #[test]
    fn the_ejected_disc_going_back_in_replays_its_insert() {
        let (mut app, _rx, _tx) = on_disc_view();
        complete(&mut app, true);
        app.on_cd_status(CdStatusEvent::NoMedia);
        app.anim_frame = 1234;
        app.on_cd_status(reading("d1"));
        let disc = app.cd.disc.as_ref().unwrap();
        assert_eq!(disc.ejected_at, None);
        assert_eq!(
            disc.intro_frame,
            Some(1234),
            "intro restarts on the open view"
        );
    }

    #[test]
    fn a_rip_that_ejects_off_the_view_just_goes_with_the_disc() {
        let (mut app, _rx, _tx) = on_disc_view();
        app.toggle_browse_mode(); // → Library
        complete(&mut app, true);
        assert!(!app.disc_ejected());
        app.on_cd_status(CdStatusEvent::NoMedia);
        assert!(app.cd.disc.is_none());
    }

    #[test]
    fn a_rip_that_leaves_the_disc_in_changes_nothing() {
        let (mut app, _rx, _tx) = on_disc_view();
        complete(&mut app, false);
        assert!(!app.disc_ejected());
    }
}
