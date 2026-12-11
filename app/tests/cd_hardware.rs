//! Checks against a real audio CD in the default drive. Ignored by
//! default; run with a disc in:
//!
//! ```text
//! ZYTUNES_CD_TEST=1 cargo test --test cd_hardware -- --ignored --nocapture
//! ```
//!
//! Linux only: macOS rips from the mounted AIFF files, not the drive.
#![cfg(not(target_os = "macos"))]

use std::io::Read;
use std::time::Instant;

use zytunes::cd::discid::DiscToc;
use zytunes::cd::drive::{enumerate_drives, read_disc_toc, CdDrive};
use zytunes::cd::read::{track_pcm_bytes, TrackReader};
use zytunes::cd::rip::{rip_track, RipFidelity};

fn disc() -> Option<(CdDrive, DiscToc)> {
    if std::env::var_os("ZYTUNES_CD_TEST").is_none() {
        eprintln!("set ZYTUNES_CD_TEST=1 with a disc in the drive to run");
        return None;
    }
    let drive = enumerate_drives()
        .into_iter()
        .next()
        .expect("an optical drive");
    let toc = read_disc_toc(&drive).expect("a readable disc");
    Some((drive, toc))
}

/// Size of the `data` chunk of a WAV file.
fn wav_data_len(bytes: &[u8]) -> u64 {
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        if id == b"data" {
            return len as u64;
        }
        at += 8 + len + (len & 1);
    }
    panic!("no data chunk");
}

/// The last track runs right up to the lead-out: the rip must finish, at
/// exactly the TOC's length.
#[test]
#[ignore = "needs an audio CD; set ZYTUNES_CD_TEST=1"]
fn rips_the_last_track_to_exactly_its_toc_length() {
    let Some((drive, toc)) = disc() else { return };
    let last = toc.tracks.last().expect("tracks").number;
    let out = std::env::temp_dir().join(format!("zytunes-cd-hw-track{last}.wav"));
    let started = Instant::now();
    rip_track(&drive.path, &toc, last, RipFidelity::Wav, &out).expect("rip");
    let wav = std::fs::read(&out).unwrap();
    let _ = std::fs::remove_file(&out);
    eprintln!("track {last} ripped in {:?}", started.elapsed());
    assert_eq!(wav_data_len(&wav), track_pcm_bytes(&toc, last, 0).unwrap());
}

/// A reader opened mid-track (a playback seek) delivers audio fast: the
/// ioctl needs no drive probing, unlike ffmpeg's `libcdio` (~6 s).
#[test]
#[ignore = "needs an audio CD; set ZYTUNES_CD_TEST=1"]
fn a_seek_delivers_audio_within_a_second_or_two() {
    let Some((drive, toc)) = disc() else { return };
    let track = toc.tracks[toc.tracks.len() / 2].number;
    let started = Instant::now();
    let mut reader = TrackReader::open(&drive.path, &toc, track, 30_000, 8).expect("open");
    let mut second = vec![0u8; 44_100 * 4];
    reader.read_exact(&mut second).expect("a second of audio");
    let took = started.elapsed();
    eprintln!("track {track} @ 30 s: first second of audio in {took:?}");
    assert!(second.iter().any(|&b| b != 0), "real audio, not silence");
    assert!(took.as_secs_f32() < 3.0, "took {took:?}");
}

/// The disc's last sectors read like any others (ffmpeg's `libcdio`
/// overread hung forever there).
#[test]
#[ignore = "needs an audio CD; set ZYTUNES_CD_TEST=1"]
fn the_end_of_the_disc_reads_through() {
    let Some((drive, toc)) = disc() else { return };
    let last = toc.tracks.last().expect("tracks").number;
    let length_ms = toc.track_length_ms(last).unwrap();
    let skip = length_ms.saturating_sub(2_000);
    let started = Instant::now();
    let mut reader = TrackReader::open(&drive.path, &toc, last, skip, 8).expect("open");
    let mut tail = Vec::new();
    reader.read_to_end(&mut tail).expect("read to the end");
    eprintln!(
        "last ~2 s of track {last}: {} bytes in {:?}",
        tail.len(),
        started.elapsed()
    );
    assert_eq!(
        tail.len() as u64,
        track_pcm_bytes(&toc, last, skip).unwrap()
    );
}
