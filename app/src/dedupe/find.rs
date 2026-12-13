//! Group a library's tracks into songs held more than once, and pick the
//! copy worth keeping.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::cache::FileFingerprint;
use crate::fingerprint::{decode_fully, similarity, DecodedAudio, Similarity};
use crate::library::Track;

/// Two copies of one recording may differ in length by this much: encoder
/// padding, and the gap a ripper adds or trims.
const LENGTH_SLACK_MS: u64 = 3_000;

/// Fingerprints this alike are one recording. Measured on real albums:
/// FLAC, AAC and 128 kbps MP3 copies of a song line up 99% or more at under
/// 3 bits, and the likest of 8,715 pairs of different songs lines up 6%.
const SAME_COVERAGE: f64 = 0.9;
const SAME_BIT_ERROR: f64 = 4.0;

/// Less alike than this is a different recording, and is not offered.
const DIFFERENT_COVERAGE: f64 = 0.5;

/// One packet in this many may be rejected by the decoder before the file
/// counts as damaged: the odd first or last packet routinely is.
const BAD_PACKET_SHARE: u64 = 50;

/// At the same bitrate AAC and Vorbis sound better than MP3. Counting their
/// bitrate up by this much settles near ties (AAC 127 against MP3 128).
const NEWER_CODEC_BONUS: f64 = 1.1;

/// An MP3 ahead by more than that and less than this may or may not sound
/// better, so the bitrates alone do not say which to keep.
const MP3_HANDICAP: f64 = 1.5;

/// Which albums to look at. Names match case-insensitively on any part, so
/// `petty` finds Tom Petty.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    /// Any of these; empty for every artist.
    pub artists: Vec<String>,
    /// Any of these; empty for every album.
    pub albums: Vec<String>,
}

impl Scope {
    fn includes(&self, track: &Track) -> bool {
        let any = |wanted: &[String], name: &str| {
            let name = fold(name);
            wanted.is_empty() || wanted.iter().any(|w| name.contains(&fold(w)))
        };
        any(&self.artists, track.grouping_artist()) && any(&self.albums, &track.album)
    }
}

/// One file of a song, with what decoding it showed.
#[derive(Debug, Clone)]
pub struct SongFile {
    pub track: Track,
    pub path: PathBuf,
    /// The file as it was before it was decoded. One that differs by the
    /// time it is to be moved is not the file that was compared.
    pub stamp: FileFingerprint,
    /// `None` when the file cannot be decoded here.
    pub audio: Option<DecodedAudio>,
    pub has_art: bool,
}

/// Why a likely copy is not a certain one. The user decides these.
#[derive(Debug, Clone, PartialEq)]
pub enum Doubt {
    CannotDecode,
    /// It decodes, but is too short to fingerprint, so it was not compared.
    TooShortToCompare,
    /// The kept copy is damaged too, so neither is known good.
    KeptIsDamaged,
    LengthsDiffer {
        kept_ms: u64,
        extra_ms: u64,
    },
    WeakMatch(Similarity),
    /// The same audio under two numbers may be meant (a reprise, a hidden
    /// track).
    TrackNumbersDiffer(u32, u32),
    TitlesDiffer,
    /// Two lossy codecs whose bitrates do not settle which sounds better.
    HardToRank,
    /// The user picked another copy to keep, and this one was compared
    /// with the copy first picked, not with it.
    KeptByHand,
}

impl fmt::Display for Doubt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Doubt::CannotDecode => write!(f, "cannot be decoded here, so it was not compared"),
            Doubt::TooShortToCompare => {
                write!(f, "too short to fingerprint, so it was not compared")
            }
            Doubt::KeptIsDamaged => write!(f, "the best copy is damaged too"),
            Doubt::LengthsDiffer { kept_ms, extra_ms } => write!(
                f,
                "lengths differ: {} against {}",
                minutes(*kept_ms),
                minutes(*extra_ms)
            ),
            Doubt::WeakMatch(s) => write!(
                f,
                "sounds similar but not the same ({:.0}% lines up, {:.1} bits off)",
                s.coverage * 100.0,
                s.bit_error
            ),
            Doubt::TrackNumbersDiffer(kept, extra) => {
                write!(f, "different track numbers: {kept} and {extra}")
            }
            Doubt::TitlesDiffer => write!(f, "same audio under another title"),
            Doubt::HardToRank => write!(f, "bitrates do not say which sounds better"),
            Doubt::KeptByHand => write!(f, "you chose the copy to keep; tick to confirm"),
        }
    }
}

/// A copy that is not the one to keep.
#[derive(Debug, Clone)]
pub struct Extra {
    pub copy: SongFile,
    pub similarity: Option<Similarity>,
    /// Empty when this is surely the same recording as the kept copy.
    pub doubts: Vec<Doubt>,
    /// Tags (and cover art) this copy has and the kept one lacks.
    pub kept_lacks: Vec<&'static str>,
}

impl Extra {
    pub fn is_certain(&self) -> bool {
        self.doubts.is_empty()
    }
}

impl Song {
    /// Keep the extra at `index` instead. No copy has been compared with
    /// it, so none stays certain.
    /// Keep the extra at `index` instead; the copy kept until now takes
    /// its place. That pair was compared, so what was found about it
    /// stands (a ranking doubt does not: the user has ranked them). The
    /// other extras were compared with the old keeper, not this one.
    pub fn keep_instead(&mut self, index: usize) {
        let Some(chosen) = self.extras.get_mut(index) else {
            return;
        };
        std::mem::swap(&mut self.keep, &mut chosen.copy);
        let compared = chosen.doubts.iter().all(|d| *d != Doubt::KeptByHand);
        for (i, extra) in self.extras.iter_mut().enumerate() {
            if i == index && compared {
                extra
                    .doubts
                    .retain(|d| !matches!(d, Doubt::HardToRank | Doubt::KeptIsDamaged));
                for doubt in &mut extra.doubts {
                    if let Doubt::TrackNumbersDiffer(a, b) = doubt {
                        std::mem::swap(a, b);
                    }
                    if let Doubt::LengthsDiffer { kept_ms, extra_ms } = doubt {
                        std::mem::swap(kept_ms, extra_ms);
                    }
                }
            } else {
                extra.similarity = None;
                extra.doubts = vec![Doubt::KeptByHand];
            }
            extra.kept_lacks = lacking(&self.keep, &extra.copy);
        }
    }

    pub fn title(&self) -> &str {
        &self.keep.track.name
    }
}

/// A song held more than once.
#[derive(Debug, Clone)]
pub struct Song {
    pub keep: SongFile,
    pub extras: Vec<Extra>,
}

/// Two tracks whose tags looked alike and whose audio is not.
#[derive(Debug, Clone)]
pub struct Unlike {
    pub a: PathBuf,
    pub b: PathBuf,
    pub similarity: Option<Similarity>,
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    /// Ordered by artist, album, then track.
    pub songs: Vec<Song>,
    pub unlike: Vec<Unlike>,
    /// Tracks looked at, copies or not.
    pub tracks: usize,
}

/// Look for copies among `tracks`. `None` when `cancelled` said to stop.
///
/// Only tracks whose tags suggest a copy are decoded. `on_progress` is
/// told `(decoded, to decode)`, from several threads.
pub fn find_duplicates<'a>(
    tracks: impl Iterator<Item = &'a Track>,
    scope: &Scope,
    on_progress: &(dyn Fn(usize, usize) + Sync),
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Report> {
    let mut albums: BTreeMap<(String, String), Vec<&Track>> = BTreeMap::new();
    let mut seen = 0;
    for track in tracks.filter(|t| scope.includes(t)) {
        seen += 1;
        albums
            .entry((fold(track.grouping_artist()), fold(&track.album)))
            .or_default()
            .push(track);
    }
    let candidates: Vec<Vec<&Track>> = albums.into_values().flat_map(candidate_sets).collect();

    let total = candidates.iter().map(Vec::len).sum();
    let done = std::sync::atomic::AtomicUsize::new(0);
    let examined: Vec<Vec<SongFile>> = candidates
        .into_par_iter()
        .map(|set| {
            set.into_par_iter()
                .filter_map(|track| {
                    if cancelled() {
                        return None;
                    }
                    let copy = examine(track);
                    let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    on_progress(n, total);
                    copy
                })
                .collect()
        })
        .collect();
    if cancelled() {
        return None;
    }

    let mut report = Report {
        tracks: seen,
        ..Default::default()
    };
    for set in examined {
        judge(set, &mut report);
    }
    Some(report)
}

/// The sets of two or more tracks of one album that may be one song.
fn candidate_sets(mut album: Vec<&Track>) -> Vec<Vec<&Track>> {
    // The library hands tracks over in hash order; the report should not
    // change from run to run.
    album.sort_by(|a, b| {
        (a.disc_number, a.track_number, &a.location).cmp(&(
            b.disc_number,
            b.track_number,
            &b.location,
        ))
    });
    let mut files = HashSet::new();
    album.retain(|t| {
        t.location
            .as_deref()
            .is_some_and(|l| is_new_file(l, &mut files))
    });

    let mut sets: Vec<Vec<&Track>> = Vec::new();
    for track in album {
        // Every set this track links to becomes one.
        let (linked, mut rest): (Vec<_>, Vec<_>) = sets
            .into_iter()
            .partition(|set| set.iter().any(|other| may_be_copies(track, other)));
        let mut merged: Vec<&Track> = linked.into_iter().flatten().collect();
        merged.push(track);
        rest.push(merged);
        sets = rest;
    }
    sets.retain(|set| set.len() > 1);
    sets
}

/// Whether the tags of `tracks` suggest any album holds a song twice. Only
/// looks at tags, so it is quick enough to run over a library to find the
/// artists worth comparing.
pub fn may_hold_copies<'a>(tracks: impl IntoIterator<Item = &'a Track>) -> bool {
    let mut albums: BTreeMap<String, Vec<&Track>> = BTreeMap::new();
    for track in tracks.into_iter().filter(|t| t.location.is_some()) {
        albums.entry(fold(&track.album)).or_default().push(track);
    }
    albums.values().any(|album| {
        album
            .iter()
            .enumerate()
            .any(|(i, a)| album[i + 1..].iter().any(|b| may_be_copies(a, b)))
    })
}

/// Whether `location` is a file not met before. A hard link or symlink to
/// one that was is the same file under another name: setting it aside
/// would free nothing.
fn is_new_file(location: &str, files: &mut HashSet<(u64, u64)>) -> bool {
    let Ok(meta) = std::fs::metadata(location) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        files.insert((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = (meta, files);
        true
    }
}

/// Worth decoding to find out. Deliberately loose: the audio decides.
fn may_be_copies(a: &Track, b: &Track) -> bool {
    if let (Some(da), Some(db)) = (a.disc_number, b.disc_number) {
        if da != db {
            return false;
        }
    }
    let same = |x: &Option<String>, y: &Option<String>| x.is_some() && x == y;
    same(&a.mb_recording_id, &b.mb_recording_id)
        || fold(&a.name) == fold(&b.name)
        || (a.track_number.is_some() && a.track_number == b.track_number)
}

/// The same title, or the same MusicBrainz recording.
fn same_song_by_tags(a: &Track, b: &Track) -> bool {
    let same = |x: &Option<String>, y: &Option<String>| x.is_some() && x == y;
    same(&a.mb_recording_id, &b.mb_recording_id) || fold(&a.name) == fold(&b.name)
}

fn examine(track: &Track) -> Option<SongFile> {
    let path = PathBuf::from(track.location.as_deref()?);
    Some(SongFile {
        // Read first: a change made while decoding must show.
        stamp: FileFingerprint::from_path(&path)?,
        audio: decode_fully(&path),
        has_art: has_cover_art(&path),
        track: track.clone(),
        path,
    })
}

fn has_cover_art(path: &Path) -> bool {
    use lofty::config::ParseOptions;
    use lofty::file::TaggedFileExt;
    lofty::probe::Probe::open(path)
        .ok()
        .and_then(|p| {
            p.options(ParseOptions::new().read_properties(false))
                .guess_file_type()
                .ok()
        })
        .and_then(|p| p.read().ok())
        .is_some_and(|f| f.tags().iter().any(|t| !t.pictures().is_empty()))
}

/// Split one candidate set into songs. Every extra is compared with the
/// copy that is kept, never with another extra: A like B and B like C does
/// not make A like C. What does not match the best copy is judged again on
/// its own, so two songs sharing a title each keep one.
fn judge(mut set: Vec<SongFile>, report: &mut Report) {
    while set.len() > 1 {
        let keep = take_best(&mut set);
        let (extras, others) = split_by_likeness(&keep, set, report);
        if !extras.is_empty() {
            report.songs.push(Song { keep, extras });
        }
        set = others;
    }
}

fn take_best(set: &mut Vec<SongFile>) -> SongFile {
    let best = (0..set.len())
        .min_by(|&a, &b| better_first(&set[a], &set[b]))
        .expect("callers pass a set with files in it");
    set.remove(best)
}

/// The copies of `keep` in `set`, and the rest.
fn split_by_likeness(
    keep: &SongFile,
    set: Vec<SongFile>,
    report: &mut Report,
) -> (Vec<Extra>, Vec<SongFile>) {
    let (mut extras, mut others) = (Vec::new(), Vec::new());
    for copy in set {
        match compare(keep, &copy) {
            Likeness::Copy { similarity, doubts } => extras.push(Extra {
                similarity,
                doubts,
                kept_lacks: lacking(keep, &copy),
                copy,
            }),
            Likeness::Different(similarity) => {
                report.unlike.push(Unlike {
                    a: keep.path.clone(),
                    b: copy.path.clone(),
                    similarity,
                });
                others.push(copy);
            }
        }
    }
    (extras, others)
}

enum Likeness {
    /// The same recording, for certain only without doubts.
    Copy {
        similarity: Option<Similarity>,
        doubts: Vec<Doubt>,
    },
    Different(Option<Similarity>),
}

fn compare(keep: &SongFile, copy: &SongFile) -> Likeness {
    let mut doubts = Vec::new();
    let mut alike = None;
    if let (Some(kept), Some(extra)) = (&keep.audio, &copy.audio) {
        alike = similarity(&kept.fingerprint, &extra.fingerprint);
        // A clip too short to fingerprint says nothing either way.
        let comparable = !kept.fingerprint.is_empty() && !extra.fingerprint.is_empty();
        match alike {
            Some(s) if s.coverage >= SAME_COVERAGE && s.bit_error <= SAME_BIT_ERROR => {}
            Some(s) if s.coverage >= DIFFERENT_COVERAGE => doubts.push(Doubt::WeakMatch(s)),
            _ if comparable => return Likeness::Different(alike),
            _ => doubts.push(Doubt::TooShortToCompare),
        }
        if kept.decoded_ms.abs_diff(extra.decoded_ms) > LENGTH_SLACK_MS {
            doubts.push(Doubt::LengthsDiffer {
                kept_ms: kept.decoded_ms,
                extra_ms: extra.decoded_ms,
            });
        }
        if !keep.is_whole() {
            doubts.push(Doubt::KeptIsDamaged);
        }
    } else {
        doubts.push(Doubt::CannotDecode);
    }
    // Uncompared audio leaves only the tags, and a shared track number
    // alone (two discs with no disc tags) is not enough of them.
    let uncompared = doubts
        .iter()
        .any(|d| matches!(d, Doubt::CannotDecode | Doubt::TooShortToCompare));
    if uncompared && !same_song_by_tags(&keep.track, &copy.track) {
        return Likeness::Different(alike);
    }
    if let (Some(a), Some(b)) = (keep.track.track_number, copy.track.track_number) {
        if a != b {
            doubts.push(Doubt::TrackNumbersDiffer(a, b));
        }
    }
    if fold(&keep.track.name) != fold(&copy.track.name) {
        doubts.push(Doubt::TitlesDiffer);
    }
    if keep.is_hard_to_rank_against(copy) {
        doubts.push(Doubt::HardToRank);
    }
    Likeness::Copy {
        similarity: alike,
        doubts,
    }
}

impl SongFile {
    pub fn decoded_ms(&self) -> Option<u64> {
        self.audio.as_ref().map(|a| a.decoded_ms)
    }

    pub fn size_bytes(&self) -> u64 {
        self.stamp.size
    }

    /// Decodes to its end, at the length its own header says. A copy
    /// shorter than another is not damaged for that: it may be another
    /// edit or master, and the user hears which ([`Doubt::LengthsDiffer`]).
    fn is_whole(&self) -> bool {
        self.audio.as_ref().is_some_and(|a| {
            let expected = self.track.total_time_ms.unwrap_or(0);
            !a.read_error
                && a.bad_packets * BAD_PACKET_SHARE <= a.packets
                && a.decoded_ms + LENGTH_SLACK_MS >= expected
        })
    }

    pub fn is_lossless(&self) -> bool {
        self.audio
            .as_ref()
            .is_some_and(|a| matches!(a.codec, "flac" | "alac") || a.codec.starts_with("pcm"))
    }

    /// The audio's bitrate, worked out from the file size for an untagged
    /// file the scan has no properties of.
    pub fn bitrate_kbps(&self) -> u32 {
        self.track.audio_bitrate_kbps.unwrap_or_else(|| {
            let ms = self.decoded_ms().unwrap_or(0).max(1);
            u32::try_from(self.size_bytes() * 8 / ms).unwrap_or(u32::MAX)
        })
    }

    /// `(bit depth, sample rate)`.
    fn resolution(&self) -> (u32, u32) {
        self.audio.as_ref().map_or((0, 0), |a| {
            let depth = a
                .bit_depth
                .or(self.track.bit_depth.map(u32::from))
                .unwrap_or(16);
            (depth, a.sample_rate)
        })
    }

    /// Codec and quality in a few characters: `FLAC 16/44.1`, `MP3 320k`.
    pub fn quality(&self) -> String {
        let Some(audio) = &self.audio else {
            let ext = self.path.extension().unwrap_or_default().to_string_lossy();
            return format!("{} (not decodable)", ext.to_uppercase());
        };
        let codec = if audio.codec.starts_with("pcm") {
            "PCM".to_string()
        } else {
            audio.codec.to_uppercase()
        };
        if self.is_lossless() {
            let (depth, rate) = self.resolution();
            format!("{codec} {depth}/{}", f64::from(rate) / 1000.0)
        } else {
            format!("{codec} {}k", self.bitrate_kbps())
        }
    }

    /// Bitrate for ranking lossy copies of different codecs.
    fn weighed_bitrate(&self) -> u32 {
        let newer = self.audio.as_ref().is_some_and(|a| a.codec != "mp3");
        let bonus = if newer { NEWER_CODEC_BONUS } else { 1.0 };
        (f64::from(self.bitrate_kbps()) * bonus) as u32
    }

    /// This is an MP3 kept for a bitrate that is not far enough above a
    /// more efficient codec's.
    fn is_hard_to_rank_against(&self, other: &SongFile) -> bool {
        let (Some(a), Some(b)) = (&self.audio, &other.audio) else {
            return false;
        };
        !other.is_lossless()
            && a.codec == "mp3"
            && b.codec != "mp3"
            && f64::from(self.bitrate_kbps()) < f64::from(other.bitrate_kbps()) * MP3_HANDICAP
    }

    /// The stem this file would have were it the only copy: without the
    /// ` (2)` filing adds or the ` 1` iTunes does. `None` when it is not
    /// named as a second copy.
    fn plain_stem(&self) -> Option<String> {
        let stem = self.path.file_stem()?.to_str()?;
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if let Some((rest, n)) = stem.strip_suffix(')').and_then(|s| s.rsplit_once(" (")) {
            if digits(n) {
                return Some(rest.to_string());
            }
        }
        // "Song 1" is only a copy's name when the title is not "Song 1".
        let (rest, n) = stem.rsplit_once(' ')?;
        let title = fold(&self.track.name);
        let in_title = digits(&title) || title.ends_with(&format!(" {n}"));
        (digits(n) && !rest.is_empty() && !in_title).then(|| rest.to_string())
    }

    /// [`Self::plain_stem`] as a path beside this one.
    pub(super) fn plain_path(&self) -> Option<PathBuf> {
        let mut name = std::ffi::OsString::from(self.plain_stem()?);
        if let Some(ext) = self.path.extension() {
            name.push(".");
            name.push(ext);
        }
        Some(self.path.with_file_name(name))
    }

    /// How the file is named, best first: `01 - Song` as filing names it,
    /// another plain name, then a second copy's.
    fn name_rank(&self) -> u8 {
        let stem = self.path.file_stem().unwrap_or_default().to_string_lossy();
        let canonical = stem.split_once(" - ").is_some_and(|(n, _)| {
            let n = n.replace('-', "");
            !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
        });
        match (self.plain_stem(), canonical) {
            (Some(_), _) => 2,
            (None, false) => 1,
            (None, true) => 0,
        }
    }

    fn tags(&self) -> [(&'static str, bool); 9] {
        let t = &self.track;
        [
            ("cover art", self.has_art),
            ("album artist", t.album_artist.is_some()),
            ("track number", t.track_number.is_some()),
            ("disc number", t.disc_number.is_some()),
            ("year", t.year.is_some()),
            ("genre", t.genre.is_some()),
            ("MusicBrainz release", t.mb_release_id.is_some()),
            ("MusicBrainz recording", t.mb_recording_id.is_some()),
            ("lyrics", t.lyrics.is_some()),
        ]
    }
}

/// Best copy first; the first difference decides. A whole MP3 beats a FLAC
/// cut short, and lossless beats any bitrate, because a quiet FLAC can have
/// a lower one than a 320 kbps MP3. Between copies of one quality, the
/// clearly longer one.
fn better_first(a: &SongFile, b: &SongFile) -> Ordering {
    let tag_count = |c: &SongFile| c.tags().iter().filter(|(_, has)| *has).count();
    b.audio
        .is_some()
        .cmp(&a.audio.is_some())
        .then_with(|| b.is_whole().cmp(&a.is_whole()))
        .then_with(|| b.is_lossless().cmp(&a.is_lossless()))
        .then_with(|| {
            if a.is_lossless() && b.is_lossless() {
                b.resolution().cmp(&a.resolution())
            } else {
                b.weighed_bitrate().cmp(&a.weighed_bitrate())
            }
        })
        .then_with(|| match (a.decoded_ms(), b.decoded_ms()) {
            (Some(x), Some(y)) if x.abs_diff(y) > LENGTH_SLACK_MS => y.cmp(&x),
            _ => Ordering::Equal,
        })
        .then_with(|| tag_count(b).cmp(&tag_count(a)))
        .then_with(|| a.name_rank().cmp(&b.name_rank()))
        .then_with(|| a.path.cmp(&b.path))
}

fn lacking(keep: &SongFile, extra: &SongFile) -> Vec<&'static str> {
    keep.tags()
        .into_iter()
        .zip(extra.tags())
        .filter(|((_, kept), (_, has))| *has && !*kept)
        .map(|((name, _), _)| name)
        .collect()
}

/// `s` for comparing names: one case, one Unicode form, straight quotes,
/// single spaces, so `To…` and `to...` are one title. No words are dropped:
/// "(Live)" makes another song.
fn fold(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let plain: String = s
        .nfkc()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{201c}' | '\u{201d}' => '"',
            '\u{2010}'..='\u{2015}' => '-',
            c => c,
        })
        .collect();
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn minutes(ms: u64) -> String {
    format!("{}:{:02}", ms / 60_000, ms / 1000 % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_audio::{write_other_tune_wav, write_tune_variation_wav, write_tune_wav};

    fn fresh_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("zytunes-dedupe").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn track(path: &Path, title: &str, number: u32) -> Track {
        Track {
            name: title.into(),
            artist: "Artist".into(),
            album: "Album".into(),
            track_number: Some(number),
            location: Some(path.to_string_lossy().into_owned()),
            ..Default::default()
        }
    }

    /// `src` encoded by ffmpeg as `name` beside it, `None` without ffmpeg.
    fn encode(src: &Path, name: &str, args: &[&str]) -> Option<PathBuf> {
        let dest = src.with_file_name(name);
        let out = std::process::Command::new("ffmpeg")
            .args(["-y", "-loglevel", "error", "-i"])
            .arg(src)
            .args(args)
            .arg(&dest)
            .output()
            .ok()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Some(dest)
    }

    fn find(tracks: &[Track]) -> Report {
        find_duplicates(tracks.iter(), &Scope::default(), &|_, _| {}, &|| false).unwrap()
    }

    /// The one song of `report`, with one extra.
    fn only_pair(report: &Report) -> (&SongFile, &Extra) {
        assert_eq!(report.songs.len(), 1, "{report:#?}");
        assert_eq!(report.songs[0].extras.len(), 1);
        (&report.songs[0].keep, &report.songs[0].extras[0])
    }

    #[test]
    fn lossless_is_kept_over_an_mp3_with_a_higher_bitrate() {
        let dir = fresh_dir("lossless");
        let wav = dir.join("src.wav");
        write_tune_wav(&wav, 20);
        let Some(flac) = encode(&wav, "a.flac", &[]) else {
            return;
        };
        let mp3 = encode(&wav, "b.mp3", &["-b:a", "320k"]).unwrap();
        let mut quiet = track(&flac, "Song", 1);
        quiet.audio_bitrate_kbps = Some(200);
        let mut loud = track(&mp3, "Song", 1);
        loud.audio_bitrate_kbps = Some(320);

        let report = find(&[loud, quiet]);
        let (keep, extra) = only_pair(&report);
        assert_eq!(keep.path, flac);
        assert_eq!(extra.doubts, vec![]);
    }

    #[test]
    fn alac_is_kept_over_aac_in_the_same_container() {
        let dir = fresh_dir("alac");
        let wav = dir.join("src.wav");
        write_tune_wav(&wav, 20);
        let Some(aac) = encode(&wav, "a.m4a", &["-c:a", "aac", "-b:a", "256k"]) else {
            return;
        };
        let alac = encode(&wav, "b.m4a", &["-c:a", "alac"]).unwrap();
        let report = find(&[track(&aac, "Song", 1), track(&alac, "Song", 1)]);
        let (keep, extra) = only_pair(&report);
        assert_eq!(keep.path, alac);
        assert!(extra.is_certain(), "{:?}", extra.doubts);
    }

    #[test]
    fn a_whole_mp3_is_kept_over_a_flac_cut_short() {
        let dir = fresh_dir("truncated");
        let wav = dir.join("src.wav");
        write_tune_wav(&wav, 20);
        let Some(flac) = encode(&wav, "a.flac", &[]) else {
            return;
        };
        let mp3 = encode(&wav, "b.mp3", &["-b:a", "128k"]).unwrap();
        let bytes = std::fs::read(&flac).unwrap();
        std::fs::write(&flac, &bytes[..bytes.len() * 7 / 10]).unwrap();

        let mut tracks = [track(&flac, "Song", 1), track(&mp3, "Song", 1)];
        tracks[0].total_time_ms = Some(20_000);
        let report = find(&tracks);
        let (keep, extra) = only_pair(&report);
        assert_eq!(keep.path, mp3);
        assert!(!extra.is_certain(), "a length mismatch is the user's call");
    }

    #[test]
    fn of_two_equal_copies_the_longer_is_kept_and_the_gap_left_to_the_user() {
        // Each header agrees with its own file: another edit, not damage.
        let dir = fresh_dir("shorter");
        let (long, short) = (dir.join("a.wav"), dir.join("b.wav"));
        write_tune_wav(&long, 30);
        write_tune_wav(&short, 24);
        let mut tagged = track(&short, "Song", 1);
        tagged.year = Some(1994);
        let report = find(&[track(&long, "Song", 1), tagged]);
        let (keep, extra) = only_pair(&report);
        assert_eq!(keep.path, long);
        assert!(extra
            .doubts
            .iter()
            .any(|d| matches!(d, Doubt::LengthsDiffer { .. })));
    }

    #[test]
    fn lossless_is_kept_over_a_longer_lossy_copy() {
        let dir = fresh_dir("longer-lossy");
        let (short, long) = (dir.join("short.wav"), dir.join("long.wav"));
        write_tune_wav(&short, 24);
        write_tune_wav(&long, 30);
        let Some(aac) = encode(&long, "long.m4a", &["-c:a", "aac", "-b:a", "128k"]) else {
            return;
        };
        let alac = encode(&short, "short.m4a", &["-c:a", "alac"]).unwrap();
        let report = find(&[track(&aac, "Song", 1), track(&alac, "Song", 1)]);
        let (keep, extra) = only_pair(&report);
        assert_eq!(keep.path, alac);
        assert!(extra
            .doubts
            .iter()
            .any(|d| matches!(d, Doubt::LengthsDiffer { .. })));
    }

    #[test]
    fn two_songs_sharing_a_title_each_keep_one() {
        // A, A', B, B' under one title: B is nobody's copy but B'.
        let dir = fresh_dir("two-songs");
        let names = ["a1.wav", "a2.wav", "b1.wav", "b2.wav"].map(|n| dir.join(n));
        write_tune_wav(&names[0], 20);
        write_tune_wav(&names[1], 20);
        write_other_tune_wav(&names[2], 40);
        write_other_tune_wav(&names[3], 40);
        let tracks = names.each_ref().map(|p| track(p, "Untitled", 1));
        let report = find(&tracks);
        let mut pairs: Vec<_> = report
            .songs
            .iter()
            .map(|s| {
                assert!(s.extras.iter().all(Extra::is_certain), "{s:#?}");
                let mut files = vec![s.keep.path.clone()];
                files.extend(s.extras.iter().map(|e| e.copy.path.clone()));
                files.sort();
                files
            })
            .collect();
        pairs.sort();
        assert_eq!(pairs, [names[..2].to_vec(), names[2..].to_vec()]);
    }

    #[test]
    fn same_tags_with_other_audio_are_not_copies() {
        let dir = fresh_dir("other-audio");
        let (a, b) = (dir.join("a.wav"), dir.join("b.wav"));
        write_tune_wav(&a, 20);
        write_other_tune_wav(&b, 20);
        let report = find(&[track(&a, "Song", 1), track(&b, "Song", 1)]);
        assert!(report.songs.is_empty(), "{report:#?}");
        assert_eq!(report.unlike.len(), 1);
    }

    #[test]
    fn audio_that_is_only_similar_is_left_to_the_user() {
        let dir = fresh_dir("variation");
        let (a, b) = (dir.join("a.wav"), dir.join("b.wav"));
        write_tune_wav(&a, 20);
        write_tune_variation_wav(&b, 20);
        let report = find(&[track(&a, "Song", 1), track(&b, "Song", 1)]);
        let (_, extra) = only_pair(&report);
        assert!(matches!(extra.doubts[..], [Doubt::WeakMatch(_)]));
    }

    #[test]
    fn the_same_audio_as_two_tracks_is_left_to_the_user() {
        let dir = fresh_dir("reprise");
        let (a, b) = (dir.join("a.wav"), dir.join("b.wav"));
        write_tune_wav(&a, 20);
        write_tune_wav(&b, 20);
        let report = find(&[track(&a, "Song", 1), track(&b, "Song", 9)]);
        let (_, extra) = only_pair(&report);
        assert_eq!(extra.doubts, vec![Doubt::TrackNumbersDiffer(1, 9)]);
    }

    #[test]
    fn a_file_nothing_here_decodes_is_never_certain() {
        let dir = fresh_dir("undecodable");
        let (wav, wma) = (dir.join("a.wav"), dir.join("b.wma"));
        write_tune_wav(&wav, 20);
        std::fs::write(&wma, b"not decodable").unwrap();
        let report = find(&[track(&wma, "Song", 1), track(&wav, "Song", 1)]);
        let (keep, extra) = only_pair(&report);
        assert_eq!(keep.path, wav);
        assert_eq!(extra.doubts, vec![Doubt::CannotDecode]);
    }

    #[test]
    fn uncomparable_files_need_more_than_a_shared_track_number() {
        let dir = fresh_dir("undecodable-numbers");
        let (a, b) = (dir.join("a.wma"), dir.join("b.wma"));
        std::fs::write(&a, b"not decodable").unwrap();
        std::fs::write(&b, b"not decodable either").unwrap();
        let report = find(&[track(&a, "Intro", 1), track(&b, "Outro", 1)]);
        assert!(report.songs.is_empty(), "{report:#?}");
        let report = find(&[track(&a, "Intro", 1), track(&b, "intro", 1)]);
        assert_eq!(only_pair(&report).1.doubts, vec![Doubt::CannotDecode]);
    }

    #[test]
    fn a_clip_too_short_to_fingerprint_says_so() {
        let dir = fresh_dir("short-clip");
        let (a, b) = (dir.join("a.wav"), dir.join("b.wav"));
        write_tune_wav(&a, 1);
        write_tune_wav(&b, 1);
        let report = find(&[track(&a, "Song", 1), track(&b, "Song", 1)]);
        let (_, extra) = only_pair(&report);
        assert!(
            extra.doubts.contains(&Doubt::TooShortToCompare),
            "{:?}",
            extra.doubts
        );
    }

    #[test]
    fn other_albums_and_discs_are_never_compared() {
        let dir = fresh_dir("elsewhere");
        let files = ["a.wav", "b.wav", "c.wav"].map(|n| dir.join(n));
        let mut tracks = files.each_ref().map(|p| {
            write_tune_wav(p, 5);
            track(p, "Song", 1)
        });
        tracks[0].disc_number = Some(1);
        tracks[1].disc_number = Some(2);
        tracks[2].album = "Greatest Hits".into();
        let report = find(&tracks);
        assert!(report.songs.is_empty() && report.unlike.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn one_file_under_two_names_is_not_two_copies() {
        let dir = fresh_dir("links");
        let files = ["a.wav", "b.wav", "c.wav"].map(|n| dir.join(n));
        write_tune_wav(&files[0], 5);
        std::fs::hard_link(&files[0], &files[1]).unwrap();
        std::os::unix::fs::symlink(&files[0], &files[2]).unwrap();
        let report = find(&files.each_ref().map(|p| track(p, "Song", 1)));
        assert!(report.songs.is_empty(), "{report:#?}");
    }

    #[test]
    fn equal_audio_keeps_the_better_tagged_then_the_plain_name() {
        let dir = fresh_dir("ties");
        let (plain, numbered) = (dir.join("01 - Song.wav"), dir.join("01 - Song (2).wav"));
        write_tune_wav(&plain, 20);
        write_tune_wav(&numbered, 20);
        let mut tracks = [track(&numbered, "Song", 1), track(&plain, "Song", 1)];
        assert_eq!(only_pair(&find(&tracks)).0.path, plain);
        tracks[0].year = Some(1994);
        assert_eq!(only_pair(&find(&tracks)).0.path, numbered);
        tracks[1].genre = Some("Rock".into());
        tracks[1].lyrics = Some("la".into());
        let report = find(&tracks);
        let (keep, extra) = only_pair(&report);
        assert_eq!(keep.path, plain);
        assert_eq!(extra.kept_lacks, ["year"]);
    }

    #[test]
    fn may_hold_copies_looks_within_each_album() {
        let t = |album: &str, title: &str, n: u32| Track {
            album: album.into(),
            location: Some(format!("/m/{album}/{n}")),
            ..track(Path::new("/m"), title, n)
        };
        assert!(!may_hold_copies(&[t("A", "One", 1), t("A", "Two", 2)]));
        assert!(!may_hold_copies(&[t("A", "One", 1), t("B", "One", 1)]));
        assert!(may_hold_copies(&[
            t("A", "One", 1),
            t("B", "x", 3),
            t("a", "one", 4)
        ]));
        assert!(may_hold_copies(&[t("A", "One", 1), t("A", "One (2)", 1)]));
    }

    #[test]
    fn scope_matches_part_of_a_name() {
        let scope = Scope {
            artists: vec!["petty".into()],
            albums: vec!["FULL  moon".into()],
        };
        let mut t = Track {
            artist: "Tom Petty".into(),
            album: "Full Moon Fever".into(),
            ..Default::default()
        };
        assert!(scope.includes(&t));
        t.album = "Wildflowers".into();
        assert!(!scope.includes(&t));
    }

    #[test]
    fn keeping_another_copy_keeps_what_was_found_about_that_pair() {
        let file = |name: &str| SongFile {
            track: track(Path::new(name), "Song", 1),
            path: name.into(),
            stamp: FileFingerprint {
                mtime_secs: 0,
                size: 0,
            },
            audio: None,
            has_art: false,
        };
        let extra = |name: &str, doubts| Extra {
            copy: file(name),
            similarity: None,
            doubts,
            kept_lacks: vec![],
        };
        let mut song = Song {
            keep: file("aac"),
            extras: vec![
                extra("mp3", vec![]),
                extra(
                    "alac",
                    vec![
                        Doubt::LengthsDiffer {
                            kept_ms: 2,
                            extra_ms: 1,
                        },
                        Doubt::HardToRank,
                    ],
                ),
            ],
        };
        song.keep_instead(1);
        assert_eq!(song.keep.path, Path::new("alac"));
        assert_eq!(song.extras[1].copy.path, Path::new("aac"));
        assert_eq!(
            song.extras[1].doubts,
            [Doubt::LengthsDiffer {
                kept_ms: 1,
                extra_ms: 2
            }]
        );
        assert_eq!(song.extras[0].doubts, [Doubt::KeptByHand]);
        // mp3 was never compared with alac, so it is not vouched for now.
        song.keep_instead(0);
        assert_eq!(song.extras[0].doubts, [Doubt::KeptByHand]);
    }

    #[test]
    fn near_equal_bitrates_go_to_the_newer_codec() {
        let dir = fresh_dir("near-equal");
        let wav = dir.join("src.wav");
        write_tune_wav(&wav, 20);
        let Some(mp3) = encode(&wav, "a.mp3", &["-b:a", "128k"]) else {
            return;
        };
        let aac = encode(&wav, "b.m4a", &["-c:a", "aac", "-b:a", "128k"]).unwrap();
        let mut tracks = [track(&mp3, "Song", 1), track(&aac, "Song", 1)];
        let mut kept = |mp3_kbps, aac_kbps| {
            tracks[0].audio_bitrate_kbps = Some(mp3_kbps);
            tracks[1].audio_bitrate_kbps = Some(aac_kbps);
            let report = find(&tracks);
            let (keep, extra) = only_pair(&report);
            (keep.path.clone(), extra.doubts.clone())
        };
        assert_eq!(kept(128, 127), (aac.clone(), vec![]));
        assert_eq!(kept(320, 256), (mp3.clone(), vec![Doubt::HardToRank]));
        assert_eq!(kept(320, 128), (mp3, vec![]));
        assert_eq!(kept(192, 256), (aac, vec![]));
    }

    #[test]
    fn name_rank_spots_second_copies_without_mistaking_titles() {
        let rank = |file: &str, title: &str| {
            let path = PathBuf::from(file);
            SongFile {
                track: track(&path, title, 1),
                path,
                stamp: FileFingerprint {
                    mtime_secs: 0,
                    size: 0,
                },
                audio: None,
                has_art: false,
            }
            .name_rank()
        };
        assert_eq!(rank("03 - Backslider.mp3", "Backslider"), 0);
        assert_eq!(rank("1-03 - Backslider.mp3", "Backslider"), 0);
        assert_eq!(rank("03 Backslider.mp3", "Backslider"), 1);
        assert_eq!(rank("03 Backslider 1.mp3", "Backslider"), 2);
        assert_eq!(rank("03 - Backslider (2).mp3", "Backslider"), 2);
        assert_eq!(rank("05 Symphony 9.mp3", "Symphony 9"), 1);
        assert_eq!(rank("01 1999.mp3", "1999"), 1);
    }

    #[test]
    fn typography_does_not_make_another_title() {
        assert_eq!(fold("Don\u{2019}t  Go To\u{2026}"), fold("don't go to..."));
        assert_ne!(fold("Song (Live)"), fold("Song"));
    }

    /// Every pair of different songs in real albums must score as
    /// different. `ZYTUNES_DEDUPE_SAMPLES` is album folders, joined like
    /// PATH; the files are only read.
    #[test]
    #[ignore = "needs real music: set ZYTUNES_DEDUPE_SAMPLES"]
    fn real_songs_are_told_apart() {
        let dirs = std::env::var_os("ZYTUNES_DEDUPE_SAMPLES").expect("ZYTUNES_DEDUPE_SAMPLES");
        let mut songs: Vec<(String, Vec<u32>)> = Vec::new();
        for dir in std::env::split_paths(&dirs) {
            let files: Vec<PathBuf> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| crate::dirlib::is_audio_file(p))
                .collect();
            songs.par_extend(files.into_par_iter().filter_map(|p| {
                let title = crate::dirlib::track_from_lofty(&p, 0)?.name;
                Some((fold(&title), decode_fully(&p)?.fingerprint))
            }));
        }
        let (mut pairs, mut closest) = (0, Vec::new());
        for (i, (title, print)) in songs.iter().enumerate() {
            for (other, other_print) in &songs[i + 1..] {
                if title == other {
                    continue;
                }
                pairs += 1;
                if let Some(s) = similarity(print, other_print) {
                    closest.push((s.coverage, s.bit_error, title, other));
                }
            }
        }
        closest.sort_by(|a, b| b.0.total_cmp(&a.0));
        println!("{pairs} pairs of different songs; the likest:");
        for (coverage, error, a, b) in closest.iter().take(12) {
            println!("  {coverage:.2} covered, {error:.2} bits off: {a} / {b}");
        }
        assert!(pairs > 0);
        assert!(closest.iter().all(|(c, ..)| *c < DIFFERENT_COVERAGE));
    }
}
