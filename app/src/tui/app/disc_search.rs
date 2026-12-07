//! The CD view's MusicBrainz search (`/`): the way to a release when the
//! disc lookup finds the wrong one or none at all.
//!
//! Type an artist and album, pick a hit, and the full release becomes one
//! of the disc's matches ([`super::DiscSession::add_searched`]), on the
//! disc of its set that is in the drive. The import popup then opens on
//! it. Requests go through the same worker commands as the tag manager's
//! search (`MbSearchReleases` / `MbReleaseDetails`); the response token
//! says which of the two asked.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use zytunes::musicbrainz::{render_artist_credit, Release, ReleaseSearchHit};

use super::tag_manager::fresh_request_token;
use super::{App, BrowseMode, SearchInputField};
use crate::background::BgCommand;

/// Where the search is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscSearchPhase {
    /// Editing the artist / album fields.
    Input,
    /// The search is with MusicBrainz.
    Searching,
    /// Hits are listed; the user picks one.
    Results,
    /// The picked release's full listing is being fetched.
    Loading,
}

/// The open search.
#[derive(Debug, Clone)]
pub struct DiscSearch {
    pub phase: DiscSearchPhase,
    pub artist: String,
    pub album: String,
    pub field: SearchInputField,
    pub hits: Vec<ReleaseSearchHit>,
    pub hit_idx: usize,
    /// Why the last request failed, shown under the fields.
    pub error: Option<String>,
    /// The disc the search is for: a release that arrives after another
    /// disc went in is not applied to it.
    pub mb_disc_id: String,
    /// Tracks on the disc, so hits with a disc of that length stand out.
    pub toc_tracks: usize,
    /// Token of the request in flight; responses with another are stale.
    token: u64,
}

impl DiscSearch {
    /// A hit has a disc with as many tracks as the one in the drive.
    pub fn fits(&self, hit: &ReleaseSearchHit) -> bool {
        hit.media
            .iter()
            .any(|m| m.track_count == Some(self.toc_tracks as u32))
    }

    fn field_mut(&mut self) -> &mut String {
        match self.field {
            SearchInputField::Artist => &mut self.artist,
            SearchInputField::Album => &mut self.album,
        }
    }
}

/// A hit as the results list names it:
/// `Artist — Album  (GB · 2001 · 2×CD · 24 tracks)`.
pub fn hit_label(hit: &ReleaseSearchHit) -> String {
    let artist = render_artist_credit(&hit.artist_credit);
    let media = match hit.media.len() {
        0 => None,
        n => {
            let format = hit.media[0].format.clone().unwrap_or_else(|| "disc".into());
            Some(if n == 1 {
                format
            } else {
                format!("{n}×{format}")
            })
        }
    };
    let tracks = hit
        .track_count
        .or_else(|| hit.media.iter().map(|m| m.track_count).sum())
        .map(|n| format!("{n} tracks"));
    let details: Vec<String> = [hit.country.clone(), hit.date.clone(), media, tracks]
        .into_iter()
        .flatten()
        .collect();
    if details.is_empty() {
        format!("{artist} — {}", hit.title)
    } else {
        format!("{artist} — {}  ({})", hit.title, details.join(" · "))
    }
}

impl App {
    /// `/` on the CD view: search MusicBrainz for the disc, the fields
    /// filled from the match shown (empty for an unknown disc). Refused
    /// while a rip runs, since the rows carry the rip's release until it ends.
    pub(super) fn open_disc_search(&mut self) {
        if self.cd.rip.is_some() {
            self.set_toast("The rip's release stays until it ends".into(), true);
            return;
        }
        let Some(disc) = self.cd.disc.as_ref().filter(|d| d.ejected_at.is_none()) else {
            return;
        };
        let (artist, album) = match disc.current_match() {
            Some(m) => (
                render_artist_credit(&m.release.artist_credit),
                m.release.title.clone(),
            ),
            None => (String::new(), String::new()),
        };
        self.disc_search = Some(DiscSearch {
            phase: DiscSearchPhase::Input,
            artist,
            album,
            field: SearchInputField::Artist,
            hits: Vec::new(),
            hit_idx: 0,
            error: None,
            mb_disc_id: disc.mb_disc_id.clone(),
            toc_tracks: disc.toc.tracks.len(),
            token: 0,
        });
    }

    /// Keys while the search is open. Claims every key but Ctrl-C, which
    /// falls through to the quit hatch.
    pub(super) fn handle_disc_search_key(&mut self, key: KeyEvent) -> bool {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        let (mb_base_url, mb_user_agent) = (self.mb_base_url.clone(), self.mb_user_agent.clone());
        let Some(search) = self.disc_search.as_mut() else {
            return false;
        };
        match (search.phase, key.code) {
            (DiscSearchPhase::Input, KeyCode::Esc) => self.disc_search = None,
            (DiscSearchPhase::Input, KeyCode::Tab | KeyCode::BackTab) => {
                search.field = match search.field {
                    SearchInputField::Artist => SearchInputField::Album,
                    SearchInputField::Album => SearchInputField::Artist,
                };
            }
            (DiscSearchPhase::Input, KeyCode::Backspace) => {
                search.field_mut().pop();
            }
            (DiscSearchPhase::Input, KeyCode::Char(c)) => search.field_mut().push(c),
            (DiscSearchPhase::Input, KeyCode::Enter) => {
                if search.artist.trim().is_empty() && search.album.trim().is_empty() {
                    search.error = Some("Type an artist or an album".into());
                    return true;
                }
                search.error = None;
                search.phase = DiscSearchPhase::Searching;
                search.token = fresh_request_token();
                self.pending_bg_commands.push(BgCommand::MbSearchReleases {
                    token: search.token,
                    artist: search.artist.clone(),
                    album: search.album.clone(),
                    mb_base_url,
                    mb_user_agent,
                });
            }
            (DiscSearchPhase::Results, KeyCode::Up | KeyCode::Char('k')) => {
                search.hit_idx = search.hit_idx.saturating_sub(1);
            }
            (DiscSearchPhase::Results, KeyCode::Down | KeyCode::Char('j')) => {
                search.hit_idx = (search.hit_idx + 1).min(search.hits.len().saturating_sub(1));
            }
            (DiscSearchPhase::Results, KeyCode::Enter) => {
                let Some(hit) = search.hits.get(search.hit_idx) else {
                    return true;
                };
                search.phase = DiscSearchPhase::Loading;
                search.token = fresh_request_token();
                self.pending_bg_commands.push(BgCommand::MbReleaseDetails {
                    token: search.token,
                    mbid: hit.id.clone(),
                    mb_base_url,
                    mb_user_agent,
                });
            }
            // Back to the fields to change the query; a request in flight
            // is dropped when it answers (its token no longer matches).
            (_, KeyCode::Esc) => {
                search.phase = DiscSearchPhase::Input;
                search.token = 0;
            }
            _ => {}
        }
        true
    }

    /// `true` when `token` answers the open search's request. The MB
    /// response handlers ask this first, then fall back to the tag manager.
    pub(super) fn disc_search_owns(&self, token: u64) -> bool {
        self.disc_search
            .as_ref()
            .is_some_and(|s| s.token != 0 && s.token == token)
    }

    pub(super) fn on_disc_search_results(&mut self, result: Result<Vec<ReleaseSearchHit>, String>) {
        let Some(search) = self.disc_search.as_mut() else {
            return;
        };
        search.token = 0;
        match result {
            Ok(mut hits) => {
                // Releases with a disc as long as this one first; MusicBrainz's
                // own ranking within each group.
                hits.sort_by_key(|h| !search.fits(h));
                search.hits = hits;
                search.hit_idx = 0;
                search.phase = DiscSearchPhase::Results;
            }
            Err(e) => {
                search.error = Some(e);
                search.phase = DiscSearchPhase::Input;
            }
        }
    }

    /// The picked release arrived: it becomes the disc's match shown, and
    /// the import popup opens on it.
    pub(super) fn on_disc_search_release(&mut self, result: Result<Box<Release>, String>) {
        let Some(search) = self.disc_search.as_mut() else {
            return;
        };
        search.token = 0;
        let release = match result {
            Ok(r) => *r,
            Err(e) => {
                search.error = Some(e);
                search.phase = DiscSearchPhase::Results;
                return;
            }
        };
        let disc_id = search.mb_disc_id.clone();
        self.disc_search = None;
        let Some(disc) = self
            .cd
            .disc
            .as_mut()
            .filter(|d| d.mb_disc_id == disc_id && d.ejected_at.is_none())
        else {
            self.set_toast("The disc changed — search again for this one".into(), true);
            return;
        };
        disc.add_searched(release);
        let label = disc.current_match().map(|m| m.label()).unwrap_or_default();
        self.set_toast(format!("Match: {label}"), false);
        if self.cd.rip.is_none() && self.browse_mode == BrowseMode::Disc {
            self.handle_cd_import_key();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::disc_state::fixtures::*;
    use super::*;
    use crate::background::{BgEvent, CdStatusEvent, RipEvent};

    fn press(app: &mut App, code: KeyCode) {
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let (audio_tx, _audio_rx) = std::sync::mpsc::channel();
        app.handle_key(
            KeyEvent::new(code, KeyModifiers::empty()),
            &cmd_tx,
            &audio_tx,
        );
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    /// On the CD view with disc `d2`, which MusicBrainz does not know.
    fn unknown_disc_on_view() -> App {
        let mut app = App::new();
        app.on_cd_status(CdStatusEvent::UnknownDisc {
            drive: drive(),
            toc: toc(),
            mb_disc_id: "d2".into(),
            reason: "disc ID not in MusicBrainz".into(),
        });
        app.toggle_browse_mode();
        assert_eq!(app.browse_mode, BrowseMode::Disc);
        app
    }

    fn hit(id: &str, tracks_per_disc: &[u32]) -> ReleaseSearchHit {
        let media: Vec<_> = tracks_per_disc
            .iter()
            .map(|n| serde_json::json!({"format": "CD", "track-count": n}))
            .collect();
        serde_json::from_value(serde_json::json!({
            "id": id, "title": id, "media": media,
            "artist-credit": [{"name": "Artist"}],
        }))
        .unwrap()
    }

    /// The token and query of the last search sent.
    fn last_search(app: &App) -> Option<(u64, String, String)> {
        app.pending_bg_commands.iter().rev().find_map(|c| match c {
            BgCommand::MbSearchReleases {
                token,
                artist,
                album,
                ..
            } => Some((*token, artist.clone(), album.clone())),
            _ => None,
        })
    }

    fn last_details(app: &App) -> Option<(u64, String)> {
        app.pending_bg_commands.iter().rev().find_map(|c| match c {
            BgCommand::MbReleaseDetails { token, mbid, .. } => Some((*token, mbid.clone())),
            _ => None,
        })
    }

    #[test]
    fn a_search_picks_a_release_for_an_unknown_disc_on_the_right_disc_of_the_set() {
        let mut app = unknown_disc_on_view();
        press(&mut app, KeyCode::Char('/'));
        let search = app.disc_search.as_ref().expect("search opens");
        assert_eq!((search.artist.as_str(), search.album.as_str()), ("", ""));

        type_text(&mut app, "Artist");
        press(&mut app, KeyCode::Tab);
        type_text(&mut app, "Set");
        press(&mut app, KeyCode::Enter);
        let (token, artist, album) = last_search(&app).expect("search sent");
        assert_eq!((artist.as_str(), album.as_str()), ("Artist", "Set"));

        // The release with a three-track disc (like this one) lists first.
        app.handle_bg_event(BgEvent::MbSearchResults {
            token,
            result: Ok(vec![hit("single", &[12]), hit("set", &[3, 3])]),
        });
        let search = app.disc_search.as_ref().unwrap();
        assert_eq!(search.phase, DiscSearchPhase::Results);
        assert_eq!(search.hits[0].id, "set");

        press(&mut app, KeyCode::Enter);
        let (token, mbid) = last_details(&app).expect("release fetched");
        assert_eq!(mbid, "set");

        let set = two_disc_release("set", &["A", "B", "C"], &["X", "Y", "Z"], [&[], &["d2"]]);
        app.handle_bg_event(BgEvent::MbReleaseLoaded {
            token,
            result: Ok(Box::new(set)),
        });
        assert!(app.disc_search.is_none());
        assert_eq!(titles(&app.cd), ["X", "Y", "Z"], "disc 2 of the set");
        let overlay = app.import_overlay.as_ref().expect("the popup opens on it");
        assert_eq!(overlay.current_release().id, "set");
        assert_eq!(overlay.current_tracks()[0].title, "X");
    }

    #[test]
    fn the_search_starts_from_the_match_shown() {
        let mut app = App::new();
        let mut r = release("r1", &["A", "B", "C"]);
        r.artist_credit = serde_json::from_value(serde_json::json!([{"name": "Band"}])).unwrap();
        app.on_cd_status(identified("d1", r));
        app.toggle_browse_mode();
        app.close_import_overlay();
        press(&mut app, KeyCode::Char('/'));
        let search = app.disc_search.as_ref().unwrap();
        assert_eq!(
            (search.artist.as_str(), search.album.as_str()),
            ("Band", "Album")
        );
    }

    #[test]
    fn responses_to_another_request_are_left_alone() {
        let mut app = unknown_disc_on_view();
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "x");
        press(&mut app, KeyCode::Enter);
        let (token, ..) = last_search(&app).unwrap();
        app.handle_bg_event(BgEvent::MbSearchResults {
            token: token + 1_000,
            result: Ok(vec![hit("other", &[3])]),
        });
        assert_eq!(
            app.disc_search.as_ref().unwrap().phase,
            DiscSearchPhase::Searching
        );

        // Esc back to the fields: the answer to the abandoned search is
        // dropped too.
        press(&mut app, KeyCode::Esc);
        app.handle_bg_event(BgEvent::MbSearchResults {
            token,
            result: Ok(vec![hit("late", &[3])]),
        });
        let search = app.disc_search.as_ref().unwrap();
        assert_eq!(search.phase, DiscSearchPhase::Input);
        assert!(search.hits.is_empty());
    }

    #[test]
    fn a_failed_search_says_why_on_the_fields() {
        let mut app = unknown_disc_on_view();
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Enter);
        assert!(last_search(&app).is_none(), "nothing to search for");
        assert!(app.disc_search.as_ref().unwrap().error.is_some());

        type_text(&mut app, "x");
        press(&mut app, KeyCode::Enter);
        let (token, ..) = last_search(&app).unwrap();
        app.handle_bg_event(BgEvent::MbSearchResults {
            token,
            result: Err("503 Service Unavailable".into()),
        });
        let search = app.disc_search.as_ref().unwrap();
        assert_eq!(search.phase, DiscSearchPhase::Input);
        assert_eq!(search.error.as_deref(), Some("503 Service Unavailable"));
    }

    #[test]
    fn a_release_for_a_disc_that_left_is_not_applied() {
        let mut app = unknown_disc_on_view();
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "x");
        press(&mut app, KeyCode::Enter);
        let (token, ..) = last_search(&app).unwrap();
        app.handle_bg_event(BgEvent::MbSearchResults {
            token,
            result: Ok(vec![hit("set", &[3])]),
        });
        press(&mut app, KeyCode::Enter);
        let (token, _) = last_details(&app).unwrap();
        app.on_cd_status(reading("d9"));
        app.handle_bg_event(BgEvent::MbReleaseLoaded {
            token,
            result: Ok(Box::new(release("set", &["A", "B", "C"]))),
        });
        assert!(app.disc_search.is_none());
        let disc = app.cd.disc.as_ref().unwrap();
        assert_eq!(disc.mb_disc_id, "d9");
        assert!(disc.matches.is_empty());
    }

    #[test]
    fn the_search_is_refused_mid_rip() {
        let mut app = unknown_disc_on_view();
        app.cd.apply_rip_event(RipEvent::Started {
            position: 1,
            current: 1,
            total: 1,
        });
        press(&mut app, KeyCode::Char('/'));
        assert!(app.disc_search.is_none());
    }

    #[test]
    fn hits_are_named_with_what_tells_them_apart() {
        let mut h = hit("Set", &[10, 12]);
        h.country = Some("GB".into());
        h.date = Some("2001".into());
        assert_eq!(
            hit_label(&h),
            "Artist — Set  (GB · 2001 · 2×CD · 22 tracks)"
        );
    }
}
