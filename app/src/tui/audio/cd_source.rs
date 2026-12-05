//! A rodio [`Source`] playing one track straight off an audio CD (Linux;
//! macOS plays the mounted AIFF files through the ordinary file path).
//!
//! The audio comes from [`TrackReader`], whose read thread reads ahead
//! into a bounded buffer. The output callback never waits on the drive:
//! it copies what is buffered and plays silence if the drive falls
//! behind (a retried sector, a spun-down drive waking), since a blocked
//! callback would stall every sound the app plays. A read error ends the
//! source and is left in its [`CdFault`] for the audio thread to report.
//! The source is built off the callback: [`CdSource::open`] waits for
//! the drive to spin up and seek first. Seeking reopens the reader at
//! the new position.

use std::num::NonZero;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rodio::{ChannelCount, Sample, SampleRate, Source};
use zytunes::cd::read::{TrackReader, TryRead};

use super::CdOrigin;

/// Read-ahead: 12 reads of 25 sectors, about 4 s of audio.
const READ_AHEAD_CHUNKS: usize = 12;
/// How long a (re)open waits for the drive to deliver the first audio.
const SPIN_UP: Duration = Duration::from_secs(20);

/// Why a [`CdSource`] ended early (a drive read error). The audio thread
/// checks it when the player runs dry, so a failed read is reported as
/// an error instead of passing for the end of the track.
pub type CdFault = Arc<Mutex<Option<String>>>;

/// One CD track as 44.1 kHz stereo `f32` samples.
pub struct CdSource {
    reader: TrackReader,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    total: Option<Duration>,
    fault: CdFault,
}

/// What a refill of the sample buffer found.
enum Fill {
    Ready,
    /// The drive is behind: play silence rather than block the output.
    Underrun,
    End,
}

impl CdSource {
    /// Open track `track` of `disc`, `skip` into it. Blocks until the
    /// drive delivers audio (at most [`SPIN_UP`]), off the output
    /// callback, so the source starts with data in hand.
    pub fn open(disc: &CdOrigin, track: u8, skip: Duration) -> Result<Self, String> {
        let skip_ms = skip.as_millis() as u64;
        let mut reader =
            TrackReader::open(&disc.drive, &disc.toc, track, skip_ms, READ_AHEAD_CHUNKS)
                .map_err(|e| format!("CD: {e}"))?;
        reader.wait_ready(SPIN_UP).map_err(|e| format!("CD: {e}"))?;
        Ok(Self {
            reader,
            buf: vec![0; 8192],
            pos: 0,
            len: 0,
            total: disc
                .toc
                .track_length_ms(track)
                .map(|ms| Duration::from_millis(ms).saturating_sub(skip)),
            fault: Arc::new(Mutex::new(None)),
        })
    }

    /// The slot this source records a read error in.
    pub fn fault(&self) -> CdFault {
        Arc::clone(&self.fault)
    }

    /// Make at least one whole 16-bit sample available without waiting
    /// on the drive: this runs on the audio output callback, where a
    /// blocked read would stall every sound the app plays.
    fn fill(&mut self) -> Fill {
        // Carry over an odd trailing byte from the last read.
        self.buf.copy_within(self.pos..self.len, 0);
        self.len -= self.pos;
        self.pos = 0;
        while self.len < 2 {
            match self.reader.try_read(&mut self.buf[self.len..]) {
                Ok(TryRead::Data(n)) => self.len += n,
                Ok(TryRead::Pending) => return Fill::Underrun,
                Ok(TryRead::End) => return Fill::End,
                Err(e) => {
                    if let Ok(mut fault) = self.fault.lock() {
                        *fault = Some(e.to_string());
                    }
                    return Fill::End;
                }
            }
        }
        Fill::Ready
    }
}

impl Iterator for CdSource {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        if self.len - self.pos < 2 {
            match self.fill() {
                Fill::Ready => {}
                Fill::Underrun => return Some(0.0),
                Fill::End => return None,
            }
        }
        let s = i16::from_le_bytes([self.buf[self.pos], self.buf[self.pos + 1]]);
        self.pos += 2;
        Some(f32::from(s) / 32768.0)
    }
}

impl Source for CdSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        NonZero::new(2).expect("two")
    }

    fn sample_rate(&self) -> SampleRate {
        NonZero::new(44_100).expect("CD rate")
    }

    fn total_duration(&self) -> Option<Duration> {
        self.total
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;
    use std::time::Instant;
    use zytunes::cd::drive::{enumerate_drives, read_disc_toc};

    /// Plays a second from 30 s into the middle track of the disc in the
    /// drive, then seeks (reopens) 60 s in. Needs a disc:
    /// `ZYTUNES_CD_TEST=1 cargo test --bin zytunes-tui cd_source -- --ignored --nocapture`
    #[test]
    #[ignore = "needs an audio CD; set ZYTUNES_CD_TEST=1"]
    fn streams_real_audio_off_the_disc_and_reopens_for_a_seek() {
        if std::env::var_os("ZYTUNES_CD_TEST").is_none() {
            return;
        }
        let drive = enumerate_drives().into_iter().next().expect("a drive");
        let toc = read_disc_toc(&drive).expect("a disc");
        let track = toc.tracks[toc.tracks.len() / 2].number;
        let disc = CdOrigin {
            drive: drive.path.clone(),
            positions: toc.tracks.iter().map(|t| t.number).collect(),
            toc: toc.clone(),
            mb_disc_id: String::new(),
        };
        for skip in [30, 60] {
            let started = Instant::now();
            let source = CdSource::open(&disc, track, Duration::from_secs(skip)).expect("open");
            let opened = started.elapsed();
            assert_eq!(
                source.total_duration(),
                toc.track_length_ms(track)
                    .map(|ms| Duration::from_millis(ms) - Duration::from_secs(skip)),
                "what is left after the seek"
            );
            // Let the read-ahead fill so the pull below measures data in
            // hand, not underrun silence.
            std::thread::sleep(Duration::from_millis(500));
            let second: Vec<f32> = source.take(44_100 * 2).collect();
            eprintln!(
                "track {track} @ {skip}s: opened in {opened:?}, 1 s pulled in {:?}",
                started.elapsed() - opened
            );
            assert_eq!(second.len(), 44_100 * 2);
            assert!(second.iter().any(|s| s.abs() > 0.01), "audible audio");
            assert!(second.iter().all(|s| (-1.0..=1.0).contains(s)));
        }
    }
}
