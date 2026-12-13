//! Acoustic fingerprinting (Chromaprint / AcoustID).
//!
//! Two paths:
//!   1. Read a pre-computed `ACOUSTID_FINGERPRINT` tag — written by
//!      MusicBrainz Picard and the `fpcalc` CLI. Cheap; no decode.
//!   2. Compute one ourselves: symphonia → i16 PCM → `Fingerprinter` →
//!      URL-safe base64 of the standard Chromaprint compressed form.
//!
//! The printable encoding matches AcoustID's wire format (URL-safe base64,
//! no padding), so a fingerprint we compute compares byte-for-byte against
//! a Picard-tagged file that came from the same source.

use std::path::Path;

use base64::engine::{general_purpose::URL_SAFE_NO_PAD, Engine};
use lofty::config::ParseOptions;
use lofty::file::TaggedFileExt;
use lofty::probe::Probe;
use rusty_chromaprint::{Configuration, FingerprintCompressor, Fingerprinter};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

/// Seconds of audio to feed the fingerprinter. Chromaprint's AcoustID-default
/// (Test2) configuration summarises the first ~2 minutes of a track; decoding
/// further is wasted I/O that doesn't change the fingerprint.
const FINGERPRINT_SECONDS: u64 = 120;

/// Read a pre-computed acoustic fingerprint from the file's tags, if any.
///
/// Matches the tag name MusicBrainz Picard / fpcalc write:
///   - Vorbis Comment: `ACOUSTID_FINGERPRINT`
///   - ID3v2: `TXXX:Acoustid Fingerprint`
///   - MP4: `----:com.apple.iTunes:Acoustid Fingerprint`
///
/// Returns the stored string verbatim — it's opaque to callers.
pub fn read_embedded_fingerprint(path: &Path) -> Option<String> {
    // Skip the properties parse — we only need the tag. For VBR MP3, the
    // properties pass scans frames across the whole file for duration, which
    // costs ~100x more than the tag read alone. Hot path on every cached
    // track that lacks a stored fingerprint.
    let tagged = Probe::open(path)
        .ok()?
        .options(ParseOptions::new().read_properties(false))
        .guess_file_type()
        .ok()?
        .read()
        .ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;

    fingerprint_from_tag(tag)
}

/// The stored fingerprint under any spelling Picard uses (see
/// [`crate::picard_keys`]).
pub fn fingerprint_from_tag(tag: &lofty::tag::Tag) -> Option<String> {
    crate::picard_keys::PicardField::AcoustidFingerprint.read(tag)
}

/// Compute an acoustic fingerprint for `path`.
///
/// Decodes the first `FINGERPRINT_SECONDS` of audio with symphonia, feeds it
/// to the AcoustID-default (Test2) fingerprinter, and returns the URL-safe
/// base64 form. Returns `None` on any decode or fingerprint failure —
/// fingerprinting is best-effort; a missing fingerprint is not a scan error.
///
/// Internally panic-isolated: symphonia's AAC decoder and rusty-chromaprint's
/// audio processor each have known panic paths on edge-case audio (malformed
/// frames, channel-count mismatches, internal invariant violations). Without
/// isolation a single bad file kills the rayon scan via panic propagation
/// through `.collect()`, leaving the cache unsaved and forcing every launch
/// to start over. Panics are caught, logged, and converted to `None`.
pub fn compute_fingerprint(path: &Path) -> Option<String> {
    let path_buf = path.to_path_buf();
    // Per-file panics get absorbed silently — the scan-end summary reports
    // the total `fp_failed` count, which is the only number that matters
    // for "is the cache making progress." Listing each panicking file every
    // launch was just noise once we confirmed the panics are upstream
    // (symphonia AAC + rusty-chromaprint internal asserts).
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        compute_fingerprint_inner(&path_buf)
    }))
    .ok()
    .flatten()
}

fn compute_fingerprint_inner(path: &Path) -> Option<String> {
    let raw = decode(path, Extent::FingerprintOnly)?.fingerprint;
    if raw.is_empty() {
        return None;
    }
    let compressed = FingerprintCompressor::from(&Configuration::preset_test2()).compress(&raw);
    Some(URL_SAFE_NO_PAD.encode(compressed))
}

/// What decoding one file to its end showed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DecodedAudio {
    /// The uncompressed Chromaprint of the first `FINGERPRINT_SECONDS`.
    /// Unlike the encoded string, two of these can be compared for
    /// likeness ([`similarity`]): two encodes of one recording never give
    /// the same string.
    pub fingerprint: Vec<u32>,
    /// Audio that really came out of the decoder, which is less than the
    /// header says for a file cut short.
    pub decoded_ms: u64,
    /// symphonia's short codec name (`flac`, `alac`, `mp3`, `pcm_s16le`).
    /// Tells ALAC from AAC, which share the `.m4a` extension.
    pub codec: &'static str,
    pub sample_rate: u32,
    pub bit_depth: Option<u32>,
    pub packets: u64,
    /// Packets the decoder rejected.
    pub bad_packets: u64,
    /// The container could not be read to its end.
    pub read_error: bool,
}

/// Decode all of `path`. `None` when there is no decoder for it (WMA,
/// Opus) or nothing in it decodes. Panic-isolated like
/// [`compute_fingerprint`].
pub fn decode_fully(path: &Path) -> Option<DecodedAudio> {
    let path = path.to_path_buf();
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        decode(&path, Extent::WholeFile)
    }))
    .ok()
    .flatten()
}

/// How alike two fingerprints are.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Similarity {
    /// Share of the longer fingerprint that lines up with the other, 0 to 1.
    pub coverage: f64,
    /// Mean differing bits (of 32) over the part that lines up. Lower is
    /// closer.
    pub bit_error: f64,
}

/// Compare two raw fingerprints. `None` when either is empty or nothing
/// lines up.
pub fn similarity(a: &[u32], b: &[u32]) -> Option<Similarity> {
    if a.is_empty() || b.is_empty() {
        return None;
    }
    let segments =
        rusty_chromaprint::match_fingerprints(a, b, &Configuration::preset_test2()).ok()?;
    let matched: usize = segments.iter().map(|s| s.items_count).sum();
    if matched == 0 {
        return None;
    }
    let weighted: f64 = segments
        .iter()
        .map(|s| s.score * s.items_count as f64)
        .sum();
    Some(Similarity {
        coverage: (matched as f64 / a.len().max(b.len()) as f64).min(1.0),
        bit_error: weighted / matched as f64,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Extent {
    /// Stop once the fingerprint has all the audio it uses.
    FingerprintOnly,
    WholeFile,
}

fn decode(path: &Path, extent: Extent) -> Option<DecodedAudio> {
    let config = Configuration::preset_test2();

    let file = std::fs::File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .ok()?;

    let track = format.first_track_known_codec(TrackType::Audio)?;
    let track_id = track.id;
    let codec_params = track.codec_params.as_ref()?.audio()?;

    // Gapless trimming off: fingerprints are compared against ones computed
    // before symphonia 0.6 (which never trimmed by default), so the decoder
    // must hand chromaprint the same untrimmed PCM.
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(codec_params, &AudioDecoderOptions::default().gapless(false))
        .ok()?;
    let mut out = DecodedAudio {
        codec: decoder.codec_info().short_name,
        bit_depth: codec_params.bits_per_sample,
        ..Default::default()
    };

    // Initialise chromaprint lazily from the first decoded packet's spec, not
    // from `codec_params`. AAC tracks sometimes advertise stereo in container
    // metadata but decode mono frames (or vice versa); using `codec_params`
    // for `Fingerprinter::start` trips chromaprint's internal channel-count
    // assertion when a mismatch fires. The decoded spec is authoritative.
    let mut fp: Option<Fingerprinter> = None;
    let mut max_samples: u64 = 0;
    let mut samples_seen: u64 = 0;
    let mut frames: u64 = 0;
    let mut samples: Vec<i16> = Vec::new();

    // End of stream (`Ok(None)`) and any read error both end the decode:
    // fingerprinting is best-effort over whatever audio was readable.
    loop {
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(_) => {
                out.read_error = true;
                break;
            }
        };
        if packet.track_id != track_id {
            continue;
        }
        out.packets += 1;
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(_) => {
                out.bad_packets += 1;
                continue;
            }
        };
        frames += decoded.frames() as u64;

        if fp.is_none() {
            let spec = decoded.spec();
            let channels = spec.channels().count() as u32;
            if channels == 0 {
                return None;
            }
            let mut new_fp = Fingerprinter::new(&config);
            new_fp.start(spec.rate(), channels).ok()?;
            fp = Some(new_fp);
            out.sample_rate = spec.rate();
            max_samples = u64::from(spec.rate()) * u64::from(channels) * FINGERPRINT_SECONDS;
        }

        // Past the fingerprint's window only the length is still of interest.
        if samples_seen < max_samples {
            // Resizes `samples` to this packet's frame count, so variable-size
            // packets (M4A) never overrun or leave stale samples behind.
            decoded.copy_to_vec_interleaved(&mut samples);
            if samples.is_empty() {
                continue;
            }
            fp.as_mut()
                .expect("fingerprinter initialised above")
                .consume(&samples);
            samples_seen += samples.len() as u64;
        }
        if samples_seen >= max_samples && extent == Extent::FingerprintOnly {
            break;
        }
    }

    let mut fp = fp?;
    fp.finish();
    out.fingerprint = fp.fingerprint().to_vec();
    out.decoded_ms = frames * 1000 / u64::from(out.sample_rate.max(1));
    Some(out)
}

/// Read an embedded fingerprint if present, else compute one from the audio.
/// Inherits `compute_fingerprint`'s panic isolation on the compute fallback.
pub fn fingerprint_for(path: &Path) -> Option<String> {
    read_embedded_fingerprint(path).or_else(|| compute_fingerprint(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_audio::{write_silence_wav, write_sine_wav, write_tune_wav};
    use std::fs;

    /// Per-test scratch dir under one shared `zytunes-fp-tests/` parent so
    /// `cargo test` cleanup removes it all in one shot. Each test owns its
    /// subdir and tears it down on exit, mirroring the dirlib test pattern.
    fn fresh_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("zytunes-fp-tests").join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Write an ID3v2 tag with the given `ACOUSTID_FINGERPRINT`-style
    /// extended-text frame into a WAV file (WAV permits an embedded `id3`
    /// chunk). Lofty's default `primary_tag_type()` for WAV is RIFF INFO,
    /// which has 4-char FourCC keys and silently drops unknown names — so
    /// tests exercising the `ACOUSTID_FINGERPRINT` path must force ID3v2.
    fn write_acoustid_id3_tag(path: &Path, frame_name: &str, value: &str, title: &str) {
        use id3::frame::ExtendedText;
        use id3::{Tag, TagLike, Version};

        let mut tag = Tag::new();
        tag.set_title(title);
        tag.add_frame(ExtendedText {
            description: frame_name.to_string(),
            value: value.to_string(),
        });
        tag.write_to_path(path, Version::Id3v24).unwrap();
    }

    #[test]
    fn compute_fingerprint_emits_something_for_real_audio() {
        let dir = fresh_dir("emits-real-audio");
        let path = dir.join("sine.wav");
        write_sine_wav(&path, 10);
        let fp = compute_fingerprint(&path);
        let fp = fp.expect("should produce a fingerprint for 10s of audio");
        // URL-safe base64, no padding; Chromaprint compressed form is always
        // > 0 bytes for any non-empty signal.
        assert!(!fp.is_empty());
        assert!(!fp.contains('='), "URL-safe-no-pad encoding drops '='");
        assert!(
            !fp.contains('+') && !fp.contains('/'),
            "URL-safe encoding uses '-' and '_' not '+/'"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compute_fingerprint_is_deterministic() {
        let dir = fresh_dir("deterministic");
        let path = dir.join("sine.wav");
        write_sine_wav(&path, 10);
        let a = compute_fingerprint(&path).unwrap();
        let b = compute_fingerprint(&path).unwrap();
        assert_eq!(a, b, "same file must produce identical fingerprints");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Known answer: the exact fingerprint of a generated stereo tune. The
    /// AcoustID match and the library's duplicate detection compare these
    /// strings, so a decoder upgrade (symphonia) or a change to the sample
    /// conversion must not move them. If this fails, decoded PCM changed.
    /// Exact equality is deliberate: chromaprint's FFT runs in floats, but
    /// its output is quantised to coarse bits, and this string matches on
    /// x86_64 and arm64 CI; a stored fingerprint that drifts is the bug.
    #[test]
    fn compute_fingerprint_known_answer() {
        let dir = fresh_dir("known-answer");
        let path = dir.join("tune.wav");
        write_tune_wav(&path, 20);
        let fp = compute_fingerprint(&path).expect("tune must fingerprint");
        assert_eq!(fp, KNOWN_TUNE_FINGERPRINT);
        let _ = fs::remove_dir_all(&dir);
    }

    const KNOWN_TUNE_FINGERPRINT: &str = "AQAAjEkiJUmYNEXzou-gD01n9KKFdtKD5jMOPTuaUBJuItUFnmiu4yqeHsyPJlePo2GI3uhvNMeDHk0fG1_RPFGK8KzQ5OiTbdB7VEeYay-uofrR_IB_SrjIFTeD5uiPklECK9aRsCQHZg1FPEd1NC-ka0ePhhMt_EHzo79waKkyVD9xBWEOcj6a63hegw-cH5eKGv7RW2iO9seD2jOai0f5UPAz5LrQxNqGZ9CR5g-OH2aWExd6mhIaecSJ5mNRH30UNPqOHOLVBTeLM0cTF_2ha2iOXjx6HQ354oe-CM11VI8R0oMVMKl04S9-NDl69eCH5keLXkbz4znuwceXo082IUzFgkl-gbHCDTp6hMlfHBWnozl--LdwncW3LGgAYJAAQi1BBQBEGkYUAU4bga0SDAgjBAKAIOAAAkYgoZgyCgAACCTAEGUJgIgAYoAR0BFjERAWMCAEMgoJGQhhwgosALJAGGQEEUIIQqwgQBGCgMEAAUCMJc4CxBgUBgiCCFSWGkEEQAA";

    #[test]
    fn compute_fingerprint_returns_none_for_non_audio() {
        let dir = fresh_dir("non-audio");
        let path = dir.join("not-audio.wav");
        fs::write(&path, b"this is not audio, it's just bytes").unwrap();
        assert!(compute_fingerprint(&path).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compute_fingerprint_handles_multi_packet_audio() {
        // A 60-second WAV decodes across many packets. The earlier bug sized
        // SampleBuffer once from the first packet's capacity and wrote past
        // the end if a later packet was larger; this test makes sure long
        // files complete cleanly.
        let dir = fresh_dir("multi-packet");
        let path = dir.join("long.wav");
        write_sine_wav(&path, 60);
        let fp = compute_fingerprint(&path).expect("60s WAV must fingerprint");
        assert!(!fp.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compute_fingerprint_handles_short_silence() {
        // Chromaprint needs enough signal to emit hashes; silence may produce
        // a degenerate fingerprint. The contract is only "no panic, no error"
        // — an empty result maps to None, which is acceptable.
        let dir = fresh_dir("short-silence");
        let path = dir.join("silence.wav");
        write_silence_wav(&path, 2);
        let _ = compute_fingerprint(&path); // must not panic
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_embedded_fingerprint_absent_returns_none() {
        let dir = fresh_dir("absent-tag");
        let path = dir.join("no-tag.wav");
        write_sine_wav(&path, 1);
        assert!(read_embedded_fingerprint(&path).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_embedded_fingerprint_returns_tag_value() {
        let dir = fresh_dir("tagged");
        let path = dir.join("tagged.wav");
        write_sine_wav(&path, 1);
        write_acoustid_id3_tag(
            &path,
            "Acoustid Fingerprint",
            "AQADtEmUaEmS5Ac",
            "Fingerprint Test",
        );

        let got = read_embedded_fingerprint(&path);
        assert_eq!(got.as_deref(), Some("AQADtEmUaEmS5Ac"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_embedded_fingerprint_matches_uppercase_key() {
        // Some taggers write `ACOUSTID_FINGERPRINT` as the ID3 TXXX
        // description; match it case-insensitively.
        let dir = fresh_dir("tagged-upper");
        let path = dir.join("tagged.wav");
        write_sine_wav(&path, 1);
        write_acoustid_id3_tag(
            &path,
            "ACOUSTID_FINGERPRINT",
            "AQADtEmUaEmS5Ac",
            "Upper Test",
        );

        let got = read_embedded_fingerprint(&path);
        assert_eq!(got.as_deref(), Some("AQADtEmUaEmS5Ac"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fingerprint_for_prefers_embedded_tag_over_compute() {
        let dir = fresh_dir("prefers-tag");
        let path = dir.join("prefers.wav");
        write_sine_wav(&path, 5);
        // An obviously fake value that could never come out of compute().
        write_acoustid_id3_tag(
            &path,
            "ACOUSTID_FINGERPRINT",
            "SENTINEL-NOT-A-REAL-FP",
            "Tag Beats Compute",
        );

        let got = fingerprint_for(&path).unwrap();
        assert_eq!(
            got, "SENTINEL-NOT-A-REAL-FP",
            "fingerprint_for must short-circuit on the embedded tag"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fingerprint_is_found_under_the_mp4_freeform_key() {
        use lofty::mp4::{Atom, AtomData, AtomIdent, Ilst};
        use lofty::tag::Tag;
        let mut ilst = Ilst::default();
        ilst.insert(Atom::new(
            AtomIdent::Freeform {
                mean: "com.apple.iTunes".into(),
                name: "Acoustid Fingerprint".into(),
            },
            AtomData::UTF8("AQADtHJ0".into()),
        ));
        let tag = Tag::from(ilst);
        assert_eq!(fingerprint_from_tag(&tag).as_deref(), Some("AQADtHJ0"));
    }
}
