//! A rodio [`Source`] playing one track straight off an audio CD (Linux;
//! macOS plays the mounted AIFF files through the ordinary file path).
//!
//! The audio comes from [`TrackReader`], whose read thread reads ahead
//! into a bounded buffer, so the output callback only ever copies bytes
//! that are already in memory as long as the drive keeps up (it reads
//! several times faster than real time). The source is built off the
//! callback: [`CdSource::open`] waits for the drive to spin up and seek
//! before it is handed to the player. Seeking reopens the reader at the
//! new position.

use std::io::Read;
use std::num::NonZero;
use std::path::Path;
use std::time::Duration;

use rodio::{ChannelCount, Sample, SampleRate, Source};
use zytunes::cd::discid::DiscToc;
use zytunes::cd::read::TrackReader;

/// Read-ahead: 12 reads of 25 sectors, about 4 s of audio.
const READ_AHEAD_CHUNKS: usize = 12;
/// How long a (re)open waits for the drive to deliver the first audio.
const SPIN_UP: Duration = Duration::from_secs(20);

/// One CD track as 44.1 kHz stereo `f32` samples.
pub struct CdSource {
    reader: TrackReader,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    total: Option<Duration>,
}

impl CdSource {
    /// Open track `track` of the disc in `drive`, `skip` into it. Blocks
    /// until the drive delivers audio (at most [`SPIN_UP`]).
    pub fn open(drive: &Path, toc: &DiscToc, track: u8, skip: Duration) -> Result<Self, String> {
        let skip_ms = skip.as_millis() as u64;
        let mut reader = TrackReader::open(drive, toc, track, skip_ms, READ_AHEAD_CHUNKS)
            .map_err(|e| format!("CD: {e}"))?;
        reader.wait_ready(SPIN_UP).map_err(|e| format!("CD: {e}"))?;
        Ok(Self {
            reader,
            buf: vec![0; 8192],
            pos: 0,
            len: 0,
            total: toc.track_length_ms(track).map(Duration::from_millis),
        })
    }

    /// Make at least one whole 16-bit sample available. False at the end
    /// of the track (or on a read error, which ends it early).
    fn fill(&mut self) -> bool {
        // Carry over an odd trailing byte from the last read.
        self.buf.copy_within(self.pos..self.len, 0);
        self.len -= self.pos;
        self.pos = 0;
        while self.len < 2 {
            match self.reader.read(&mut self.buf[self.len..]) {
                Ok(0) | Err(_) => return false,
                Ok(n) => self.len += n,
            }
        }
        true
    }
}

impl Iterator for CdSource {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        if self.len - self.pos < 2 && !self.fill() {
            return None;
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
        for skip in [30, 60] {
            let started = Instant::now();
            let source =
                CdSource::open(&drive.path, &toc, track, Duration::from_secs(skip)).expect("open");
            let opened = started.elapsed();
            assert_eq!(
                source.total_duration(),
                toc.track_length_ms(track).map(Duration::from_millis)
            );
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
