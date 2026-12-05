//! CD state: the detection poll, the disc in the drive, and rip progress.
//!
//! [`CdState`] is fed by two event streams from the background worker:
//! [`CdStatusEvent`]s from the `DetectCd` poll ([`CdState::apply_status`])
//! and [`RipEvent`]s from a running `RipAndImport`
//! ([`CdState::apply_rip_event`]). Both are pure state transitions, with no
//! toasts or commands; the `App` handlers in `events.rs` act on what they
//! return.
//!
//! The disc in the drive is a [`DiscSession`]: one row per TOC track, each
//! with its own [`RowStatus`]. A session lives as long as the same disc ID
//! keeps coming back from the poll, so a re-detect never wipes the rows'
//! rip results.

use std::time::Instant;

use zytunes::cd::discid::DiscToc;
use zytunes::cd::drive::CdDrive;
use zytunes::musicbrainz::{render_artist_credit, Release};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, BrowseMode};
use crate::background::{BgCommand, CdStatusEvent, RipEvent, RipTrackResult};

/// CD-import state tracked by the TUI.
///
/// The periodic poll lives on the App tick (see
/// `App::maybe_request_cd_detect`) rather than in the background worker so
/// the worker stays purely command-driven.
pub struct CdState {
    /// Last status received from the background worker.
    pub last_status: Option<CdStatusEvent>,
    /// When the most recent `DetectCd` command was sent. `Default` seeds
    /// this to `Some(Instant::now())` at startup so the first tick
    /// doesn't fire libdiscid + a public-MB round-trip before the user
    /// has done anything — that would delay first-render by 1-3 s on
    /// slow links. The 5 s throttle in `maybe_request_cd_detect` then
    /// fires the first real `DetectCd` 5 s after launch.
    pub last_request: Option<Instant>,
    /// True while a `DetectCd` is in flight. Cleared by the status that
    /// settles it — not by a `Reading`, which only means the lookup has
    /// started. Prevents stacking duplicate commands.
    pub detect_in_flight: bool,
    /// Active rip progress. `Some` while a `RipAndImport` is running;
    /// cleared on `RipEvent::Complete`.
    pub rip: Option<RipProgressState>,
    /// The disc in the drive, once its TOC has been read. `None` with no
    /// drive, an empty drive, or an unreadable disc.
    pub disc: Option<DiscSession>,
}

impl Default for CdState {
    fn default() -> Self {
        Self {
            last_status: None,
            last_request: Some(Instant::now()),
            detect_in_flight: false,
            rip: None,
            disc: None,
        }
    }
}

/// Live state for an in-flight rip: the track being ripped now. Each
/// track's own outcome lives on its [`DiscRow`].
#[derive(Debug, Clone)]
pub struct RipProgressState {
    /// Disc track number of the track being ripped.
    pub position: u32,
    pub current: usize,
    pub total: usize,
    /// Elapsed audio time in the current track in ms, parsed from
    /// ffmpeg's `out_time_us` progress lines. Resets on each
    /// `RipEvent::Started`.
    pub elapsed_ms: u64,
    /// Track-level errors collected during the rip. Surfaced in the
    /// completion toast so the user can re-attempt failed tracks.
    pub errors: Vec<String>,
}

/// What a finished rip reports back to `App` for its toast and log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RipSummary {
    pub ripped: usize,
    pub failed: usize,
    pub cancelled: bool,
    pub ejected: bool,
    pub errors: Vec<String>,
}

/// How far the disc in the drive has got with MusicBrainz.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscPhase {
    /// TOC read; the lookup has not answered yet.
    Reading,
    /// MusicBrainz matched the disc. The release list lives in
    /// `CdState::last_status`.
    Identified,
    /// The lookup failed or found nothing. Rows keep their TOC data.
    Unknown { reason: String },
}

/// The disc in the drive: identity, lookup phase, and one row per track.
#[derive(Debug, Clone)]
pub struct DiscSession {
    pub mb_disc_id: String,
    pub drive: CdDrive,
    pub phase: DiscPhase,
    pub rows: Vec<DiscRow>,
    /// Album and artist of the release the titles came from.
    pub album: Option<String>,
    pub artist: Option<String>,
    /// Row the Disc view's cursor is on.
    pub cursor: usize,
    /// The user has opened the Disc view for this disc. Until then the
    /// footer shows the "CD inserted" alert and `v` jumps straight here.
    pub visited: bool,
    /// `App::anim_frame` when the Disc view first showed this disc: the
    /// insert animation runs from there.
    pub intro_frame: Option<usize>,
    /// The import popup has opened by itself once for this disc. After
    /// that only `i` / Enter opens it.
    pub import_offered: bool,
    /// True once a rip was started from the import overlay: the rows'
    /// titles are then the release the user picked, and a later poll's
    /// primary match must not overwrite them.
    titles_from_import: bool,
}

/// One track of the disc in the drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscRow {
    /// Track number on the disc (1-based, from the TOC).
    pub position: u8,
    /// MusicBrainz title once identified; `Track N` until then.
    pub title: String,
    /// Length from the TOC. This is the audio ffmpeg actually reads, so
    /// it is what rip progress is measured against.
    pub length_ms: Option<u64>,
    pub status: RowStatus,
}

/// Where one track stands in the rip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowStatus {
    /// Not part of any rip yet (or deselected / cancelled before its turn).
    Idle,
    /// Selected for the running rip, waiting its turn.
    Queued,
    /// Being ripped now.
    Ripping { elapsed_ms: u64 },
    /// In the library.
    Done,
    /// The rip of this track failed.
    Failed(String),
}

impl DiscRow {
    /// Rip progress of a `Ripping` row as a whole percent, floored and
    /// capped at 99 so the row never reads 100% while ffmpeg is still
    /// finishing. `None` for any other status or an unknown length.
    pub fn rip_percent(&self) -> Option<u8> {
        let RowStatus::Ripping { elapsed_ms } = self.status else {
            return None;
        };
        let total = self.length_ms.filter(|&ms| ms > 0)?;
        Some((elapsed_ms.saturating_mul(100) / total).min(99) as u8)
    }
}

impl DiscSession {
    fn new(drive: CdDrive, toc: DiscToc, mb_disc_id: String) -> Self {
        let rows = toc
            .tracks
            .iter()
            .map(|t| DiscRow {
                position: t.number,
                title: format!("Track {}", t.number),
                length_ms: toc.track_length_ms(t.number),
                status: RowStatus::Idle,
            })
            .collect();
        Self {
            mb_disc_id,
            drive,
            phase: DiscPhase::Reading,
            rows,
            album: None,
            artist: None,
            cursor: 0,
            visited: false,
            intro_frame: None,
            import_offered: false,
            titles_from_import: false,
        }
    }

    /// Take row titles from `release` (its first medium with tracks, the
    /// same medium the rip pipeline reads). Rows the release has no track
    /// for keep their current title.
    fn set_titles(&mut self, release: &Release) {
        self.album = Some(release.title.clone());
        self.artist = Some(render_artist_credit(&release.artist_credit));
        let Some(medium) = release.media.iter().find(|m| !m.tracks.is_empty()) else {
            return;
        };
        for row in &mut self.rows {
            if let Some(t) = medium
                .tracks
                .iter()
                .find(|t| t.position == Some(u32::from(row.position)))
            {
                row.title = t.title.clone();
            }
        }
    }

    fn row_mut(&mut self, position: u32) -> Option<&mut DiscRow> {
        self.rows
            .iter_mut()
            .find(|r| u32::from(r.position) == position)
    }
}

impl CdState {
    /// Apply one status from the `DetectCd` poll.
    pub fn apply_status(&mut self, status: CdStatusEvent) {
        if !matches!(status, CdStatusEvent::Reading { .. }) {
            self.detect_in_flight = false;
        }
        match &status {
            CdStatusEvent::NoDrive | CdStatusEvent::NoMedia => {
                // A rip still reporting keeps its rows until it completes;
                // the poll cannot run mid-rip anyway (same worker thread).
                if self.rip.is_none() {
                    self.disc = None;
                }
            }
            CdStatusEvent::Reading {
                drive,
                toc,
                mb_disc_id,
            } => {
                self.session_for(drive, toc, mb_disc_id);
            }
            CdStatusEvent::Identified {
                drive,
                toc,
                mb_disc_id,
                primary,
                ..
            } => {
                let disc = self.session_for(drive, toc, mb_disc_id);
                disc.phase = DiscPhase::Identified;
                if !disc.titles_from_import {
                    disc.set_titles(primary);
                }
            }
            CdStatusEvent::UnknownDisc {
                drive,
                toc,
                mb_disc_id,
                reason,
            } => {
                if mb_disc_id.is_empty() {
                    // The TOC could not be read: nothing to show rows for.
                    if self.rip.is_none() {
                        self.disc = None;
                    }
                } else {
                    let disc = self.session_for(drive, toc, mb_disc_id);
                    disc.phase = DiscPhase::Unknown {
                        reason: reason.clone(),
                    };
                }
            }
        }
        self.last_status = Some(status);
    }

    /// The session for `mb_disc_id`, starting a fresh one when the drive
    /// now holds a different disc.
    fn session_for(
        &mut self,
        drive: &CdDrive,
        toc: &DiscToc,
        mb_disc_id: &str,
    ) -> &mut DiscSession {
        if self
            .disc
            .as_ref()
            .is_none_or(|d| d.mb_disc_id != mb_disc_id)
        {
            self.disc = Some(DiscSession::new(
                drive.clone(),
                toc.clone(),
                mb_disc_id.to_owned(),
            ));
        }
        self.disc.as_mut().expect("just ensured")
    }

    /// A rip of `positions` from `release` was dispatched: the rows take
    /// the chosen release's titles, the selected ones queue, and earlier
    /// results on the others stay.
    pub fn begin_rip(&mut self, release: &Release, positions: &[u32]) {
        let Some(disc) = self.disc.as_mut() else {
            return;
        };
        disc.set_titles(release);
        disc.titles_from_import = true;
        for row in &mut disc.rows {
            if positions.contains(&u32::from(row.position)) {
                row.status = RowStatus::Queued;
            }
        }
    }

    /// Apply one rip event. Returns the summary when the rip completes.
    pub fn apply_rip_event(&mut self, event: RipEvent) -> Option<RipSummary> {
        match event {
            RipEvent::Started {
                position,
                current,
                total,
            } => {
                let errors = self.rip.take().map(|r| r.errors).unwrap_or_default();
                self.rip = Some(RipProgressState {
                    position,
                    current,
                    total,
                    elapsed_ms: 0,
                    errors,
                });
                self.set_row_status(position, RowStatus::Ripping { elapsed_ms: 0 });
                None
            }
            RipEvent::Progress { elapsed_ms } => {
                let position = self.rip.as_mut().map(|rip| {
                    rip.elapsed_ms = elapsed_ms;
                    rip.position
                })?;
                self.set_row_status(position, RowStatus::Ripping { elapsed_ms });
                None
            }
            RipEvent::TrackDone {
                position,
                track_title,
                result,
            } => {
                let status = match result {
                    RipTrackResult::Ripped => RowStatus::Done,
                    RipTrackResult::Failed(e) => {
                        if let Some(rip) = self.rip.as_mut() {
                            rip.errors.push(format!("{track_title}: {e}"));
                        }
                        RowStatus::Failed(e)
                    }
                    RipTrackResult::Cancelled => RowStatus::Idle,
                };
                self.set_row_status(position, status);
                None
            }
            RipEvent::Complete {
                ripped,
                failed,
                cancelled,
                ejected,
            } => {
                let errors = self.rip.take().map(|r| r.errors).unwrap_or_default();
                // Whatever the rip never reached (cancelled, or a worker
                // that bailed) goes back to idle rather than reading as
                // still queued.
                if let Some(disc) = self.disc.as_mut() {
                    for row in &mut disc.rows {
                        if matches!(row.status, RowStatus::Queued | RowStatus::Ripping { .. }) {
                            row.status = RowStatus::Idle;
                        }
                    }
                }
                Some(RipSummary {
                    ripped,
                    failed,
                    cancelled,
                    ejected,
                    errors,
                })
            }
        }
    }

    fn set_row_status(&mut self, position: u32, status: RowStatus) {
        if let Some(row) = self.disc.as_mut().and_then(|d| d.row_mut(position)) {
            row.status = status;
        }
    }
}

impl App {
    /// Apply a `DetectCd` status and keep the Disc view in step with it:
    /// leave the view when the disc is gone, start a newly inserted disc's
    /// intro when the user is already looking, and offer the import popup.
    pub(super) fn on_cd_status(&mut self, status: CdStatusEvent) {
        self.cd.apply_status(status);
        if self.browse_mode == BrowseMode::Disc {
            if self.cd.disc.is_some() {
                self.on_disc_view_opened();
            } else {
                self.set_browse_mode(BrowseMode::Library);
            }
        }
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

    /// Keys of the Disc view. It replaces the browser, so it claims the
    /// browser's keys (navigation, Tab, queueing, sorting…) and lets the
    /// app-wide ones through: quit, help, themes, `v`, `i`, `c`, playback
    /// of the now-playing track, the log, the sync queue.
    pub(super) fn handle_disc_view_key(&mut self, key: KeyEvent) -> bool {
        if self.browse_mode != BrowseMode::Disc {
            return false;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_disc_cursor(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_disc_cursor(1),
            KeyCode::PageUp => self.move_disc_cursor(-10),
            KeyCode::PageDown => self.move_disc_cursor(10),
            KeyCode::Home => self.move_disc_cursor(isize::MIN),
            KeyCode::End => self.move_disc_cursor(isize::MAX),
            KeyCode::Enter => self.handle_cd_import_key(),
            KeyCode::Char('e') => self.eject_disc(),
            // App-wide keys keep their global meaning.
            KeyCode::Char(
                'q' | '?' | 'h' | 'o' | 't' | 'T' | 'W' | 'P' | 'v' | 'i' | 'c' | ' ' | '<' | ','
                | '>' | '.' | 'n' | 'p' | 'L' | 'M' | 'S' | 'C' | 'X',
            )
            | KeyCode::Esc => return false,
            // Everything else belongs to the browser the view replaces.
            _ => {}
        }
        true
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
        if self.cd.rip.is_some() {
            self.set_toast("Cancel the rip (c) before ejecting".into(), true);
            return;
        }
        let Some(disc) = &self.cd.disc else {
            return;
        };
        self.pending_bg_commands.push(BgCommand::EjectCd {
            drive_path: disc.drive.path.clone(),
        });
        self.set_toast("Ejecting disc…".into(), false);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use zytunes::cd::discid::TocTrack;
    use zytunes::musicbrainz::{Medium, Track as MbTrack};

    fn drive() -> CdDrive {
        CdDrive {
            path: PathBuf::from("/dev/sr0"),
            name: "Optical".into(),
            media_present: Some(true),
        }
    }

    /// Three tracks: 100 s, 60 s, 40 s.
    fn toc() -> DiscToc {
        DiscToc {
            first_track: 1,
            last_track: 3,
            lead_out_lba: 15_150,
            tracks: vec![
                TocTrack {
                    number: 1,
                    offset_lba: 150,
                },
                TocTrack {
                    number: 2,
                    offset_lba: 7_650,
                },
                TocTrack {
                    number: 3,
                    offset_lba: 12_150,
                },
            ],
        }
    }

    fn release(id: &str, titles: &[&str]) -> Release {
        Release {
            id: id.into(),
            title: "Album".into(),
            date: None,
            country: None,
            artist_credit: vec![],
            media: vec![Medium {
                position: Some(1),
                format: Some("CD".into()),
                track_count: Some(titles.len() as u32),
                tracks: titles
                    .iter()
                    .enumerate()
                    .map(|(i, t)| MbTrack {
                        id: format!("t{i}"),
                        number: (i + 1).to_string(),
                        position: Some(i as u32 + 1),
                        title: (*t).into(),
                        length: None,
                        recording: None,
                        artist_credit: vec![],
                    })
                    .collect(),
            }],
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

    fn reading(id: &str) -> CdStatusEvent {
        CdStatusEvent::Reading {
            drive: drive(),
            toc: toc(),
            mb_disc_id: id.into(),
        }
    }

    fn identified(id: &str, release: Release) -> CdStatusEvent {
        CdStatusEvent::Identified {
            drive: drive(),
            toc: toc(),
            mb_disc_id: id.into(),
            primary: Box::new(release),
            alternates: vec![],
        }
    }

    fn statuses(cd: &CdState) -> Vec<RowStatus> {
        cd.disc
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .map(|r| r.status.clone())
            .collect()
    }

    fn titles(cd: &CdState) -> Vec<String> {
        cd.disc
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .map(|r| r.title.clone())
            .collect()
    }

    #[test]
    fn reading_starts_a_session_from_the_toc_and_keeps_the_poll_in_flight() {
        let mut cd = CdState {
            detect_in_flight: true,
            ..CdState::default()
        };
        cd.apply_status(reading("d1"));
        assert!(cd.detect_in_flight, "Reading is not the settled answer");
        let disc = cd.disc.as_ref().unwrap();
        assert_eq!(disc.phase, DiscPhase::Reading);
        assert_eq!(titles(&cd), ["Track 1", "Track 2", "Track 3"]);
        let lengths: Vec<_> = disc.rows.iter().map(|r| r.length_ms).collect();
        assert_eq!(lengths, [Some(100_000), Some(60_000), Some(40_000)]);
    }

    #[test]
    fn identified_titles_the_rows_and_settles_the_poll() {
        let mut cd = CdState::default();
        cd.apply_status(reading("d1"));
        cd.detect_in_flight = true;
        cd.apply_status(identified("d1", release("r1", &["A", "B", "C"])));
        assert!(!cd.detect_in_flight);
        assert_eq!(cd.disc.as_ref().unwrap().phase, DiscPhase::Identified);
        assert_eq!(titles(&cd), ["A", "B", "C"]);
    }

    #[test]
    fn a_repeat_poll_of_the_same_disc_keeps_the_rows() {
        let mut cd = CdState::default();
        cd.apply_status(identified("d1", release("r1", &["A", "B", "C"])));
        cd.apply_rip_event(RipEvent::TrackDone {
            position: 2,
            track_title: "B".into(),
            result: RipTrackResult::Ripped,
        });
        cd.disc.as_mut().unwrap().visited = true;
        cd.apply_status(identified("d1", release("r1", &["A", "B", "C"])));
        assert_eq!(statuses(&cd)[1], RowStatus::Done);
        assert!(cd.disc.as_ref().unwrap().visited, "same session kept");
    }

    #[test]
    fn a_different_disc_replaces_the_session() {
        let mut cd = CdState::default();
        cd.apply_status(identified("d1", release("r1", &["A", "B", "C"])));
        cd.apply_status(reading("d2"));
        let disc = cd.disc.as_ref().unwrap();
        assert_eq!(disc.mb_disc_id, "d2");
        assert_eq!(disc.phase, DiscPhase::Reading);
        assert_eq!(titles(&cd)[0], "Track 1");
    }

    #[test]
    fn unknown_disc_keeps_toc_rows_with_the_reason() {
        let mut cd = CdState::default();
        cd.apply_status(CdStatusEvent::UnknownDisc {
            drive: drive(),
            toc: toc(),
            mb_disc_id: "d1".into(),
            reason: "disc ID not in MusicBrainz".into(),
        });
        let disc = cd.disc.as_ref().unwrap();
        assert_eq!(
            disc.phase,
            DiscPhase::Unknown {
                reason: "disc ID not in MusicBrainz".into()
            }
        );
        assert_eq!(disc.rows.len(), 3);
    }

    #[test]
    fn an_unreadable_toc_or_empty_drive_clears_the_session() {
        let mut cd = CdState::default();
        cd.apply_status(reading("d1"));
        cd.apply_status(CdStatusEvent::UnknownDisc {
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
        assert!(cd.disc.is_none());

        cd.apply_status(reading("d1"));
        cd.apply_status(CdStatusEvent::NoMedia);
        assert!(cd.disc.is_none());
    }

    #[test]
    fn rip_moves_rows_through_queued_ripping_and_done_or_failed() {
        let mut cd = CdState::default();
        cd.apply_status(identified("d1", release("r1", &["A", "B", "C"])));
        cd.begin_rip(&release("r2", &["A2", "B2", "C2"]), &[1, 3]);
        assert_eq!(titles(&cd), ["A2", "B2", "C2"], "chosen release wins");
        assert_eq!(
            statuses(&cd),
            [RowStatus::Queued, RowStatus::Idle, RowStatus::Queued]
        );

        cd.apply_rip_event(RipEvent::Started {
            position: 1,
            current: 1,
            total: 2,
        });
        cd.apply_rip_event(RipEvent::Progress { elapsed_ms: 50_000 });
        assert_eq!(cd.disc.as_ref().unwrap().rows[0].rip_percent(), Some(50));

        cd.apply_rip_event(RipEvent::TrackDone {
            position: 1,
            track_title: "A2".into(),
            result: RipTrackResult::Ripped,
        });
        cd.apply_rip_event(RipEvent::Started {
            position: 3,
            current: 2,
            total: 2,
        });
        cd.apply_rip_event(RipEvent::TrackDone {
            position: 3,
            track_title: "C2".into(),
            result: RipTrackResult::Failed("read error".into()),
        });
        assert_eq!(
            statuses(&cd),
            [
                RowStatus::Done,
                RowStatus::Idle,
                RowStatus::Failed("read error".into())
            ]
        );

        let summary = cd
            .apply_rip_event(RipEvent::Complete {
                ripped: 1,
                failed: 1,
                cancelled: false,
                ejected: false,
            })
            .expect("complete summarises");
        assert_eq!(summary.errors, ["C2: read error"]);
        assert!(cd.rip.is_none());

        // A later poll's primary match does not retitle the rows.
        cd.apply_status(identified("d1", release("r1", &["A", "B", "C"])));
        assert_eq!(titles(&cd), ["A2", "B2", "C2"]);
    }

    #[test]
    fn cancel_returns_the_cancelled_and_unreached_tracks_to_idle() {
        let mut cd = CdState::default();
        cd.apply_status(identified("d1", release("r1", &["A", "B", "C"])));
        cd.begin_rip(&release("r1", &["A", "B", "C"]), &[1, 2, 3]);
        cd.apply_rip_event(RipEvent::Started {
            position: 1,
            current: 1,
            total: 3,
        });
        cd.apply_rip_event(RipEvent::TrackDone {
            position: 1,
            track_title: "A".into(),
            result: RipTrackResult::Ripped,
        });
        cd.apply_rip_event(RipEvent::Started {
            position: 2,
            current: 2,
            total: 3,
        });
        cd.apply_rip_event(RipEvent::TrackDone {
            position: 2,
            track_title: "B".into(),
            result: RipTrackResult::Cancelled,
        });
        let summary = cd
            .apply_rip_event(RipEvent::Complete {
                ripped: 1,
                failed: 0,
                cancelled: true,
                ejected: false,
            })
            .unwrap();
        assert!(summary.cancelled);
        assert!(summary.errors.is_empty(), "a cancel is not an error");
        assert_eq!(
            statuses(&cd),
            [RowStatus::Done, RowStatus::Idle, RowStatus::Idle]
        );
    }

    #[test]
    fn rip_percent_floors_caps_and_needs_a_length() {
        let mut row = DiscRow {
            position: 1,
            title: "A".into(),
            length_ms: Some(60_000),
            status: RowStatus::Ripping { elapsed_ms: 59_999 },
        };
        assert_eq!(row.rip_percent(), Some(99));
        row.status = RowStatus::Ripping { elapsed_ms: 61_000 };
        assert_eq!(row.rip_percent(), Some(99), "never 100% mid-rip");
        row.length_ms = None;
        assert_eq!(row.rip_percent(), None);
        row.length_ms = Some(60_000);
        row.status = RowStatus::Done;
        assert_eq!(row.rip_percent(), None);
    }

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

        // `a` would queue the hidden track list's selection: claimed.
        press(&mut app, KeyCode::Char('a'));
        assert!(app.sync.queue.is_empty());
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
}
