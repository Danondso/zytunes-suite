//! Reading one track's raw audio off a disc, exactly as long as the TOC
//! says it is. The Linux rip (piped into an encoder) and CD playback read
//! through [`TrackReader`].
//!
//! Linux reads sectors with the kernel's `CDROMREADAUDIO` ioctl rather
//! than ffmpeg's `libcdio` input, which is unusable here on three counts:
//! it is one stream for the whole disc (its tracks are only chapters, so
//! `-map` cannot pick one), it probes the drive for ~4 s on every open
//! (every seek, every track change), and its overreading hangs forever
//! at the end of a disc. The ioctl opens instantly, seeks in ~0.3 s,
//! reads the disc's last sectors without trouble, and returns the same
//! bytes (checked against ffmpeg on a real disc). No error correction
//! either way: ffmpeg's `libcdio` input defaults to paranoia disabled.
//!
//! macOS has no such ioctl; it rips and plays the AIFF files it mounts.

use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::time::Duration;

use super::discid::DiscToc;
use super::rip::RipError;

/// Bytes per CD sector of audio: 588 stereo frames of 16-bit samples.
pub const BYTES_PER_SECTOR: u64 = 2352;
/// Stereo frames per CD sector.
pub const FRAMES_PER_SECTOR: u64 = 588;
/// Bytes per stereo frame of 16-bit samples.
pub const BYTES_PER_FRAME: u64 = 4;
/// The disc's sample rate.
pub const SAMPLE_RATE: u64 = 44_100;

/// Sectors per ioctl: a third of a second. The kernel caps one read at
/// 75 sectors.
const SECTORS_PER_READ: u32 = 25;
/// Attempts per batch before a read error ends the track.
const READ_ATTEMPTS: usize = 3;

/// Bytes of PCM in track `track_number` from `skip_ms` in, or `None` when
/// the track is not on the disc.
pub fn track_pcm_bytes(toc: &DiscToc, track_number: u8, skip_ms: u64) -> Option<u64> {
    let span = toc.track_span(track_number)?;
    let total = u64::from(span.sectors) * BYTES_PER_SECTOR;
    Some(total.saturating_sub(skip_frames(skip_ms) * BYTES_PER_FRAME))
}

fn skip_frames(skip_ms: u64) -> u64 {
    skip_ms * SAMPLE_RATE / 1000
}

/// Stops a [`TrackReader`] from another thread (a cancelled rip whose
/// copy thread is waiting on the drive).
#[derive(Clone)]
pub struct ReaderKiller(Arc<AtomicBool>);

impl ReaderKiller {
    pub fn kill(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// One track's PCM (16-bit little-endian stereo at 44.1 kHz), read off
/// the disc on a background thread into a bounded buffer.
pub struct TrackReader {
    chunks: Receiver<io::Result<Vec<u8>>>,
    pending: Vec<u8>,
    pos: usize,
    /// Bytes still owed to the caller.
    remaining: u64,
    stop: Arc<AtomicBool>,
}

impl TrackReader {
    /// Start reading track `track_number` from `skip_ms` in. `buffer`
    /// bounds how many reads (25 sectors, ~0.33 s each) are done ahead.
    pub fn open(
        drive_device: &Path,
        toc: &DiscToc,
        track_number: u8,
        skip_ms: u64,
        buffer: usize,
    ) -> Result<Self, RipError> {
        let span = toc
            .track_span(track_number)
            .ok_or(RipError::UnknownTrack(track_number))?;
        let remaining = track_pcm_bytes(toc, track_number, skip_ms).unwrap_or(0);
        let track_frames = u64::from(span.sectors) * FRAMES_PER_SECTOR;
        let first_frame =
            u64::from(span.start_lsn) * FRAMES_PER_SECTOR + skip_frames(skip_ms).min(track_frames);
        let plan = ReadPlan {
            first_sector: (first_frame / FRAMES_PER_SECTOR) as u32,
            end_sector: span.start_lsn + span.sectors,
            lead_bytes: ((first_frame % FRAMES_PER_SECTOR) * BYTES_PER_FRAME) as usize,
        };
        let device = sys::Device::open(drive_device)
            .map_err(|e| RipError::DiscRead(format!("{}: {e}", drive_device.display())))?;

        let (tx, rx) = mpsc::sync_channel(buffer.max(1));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        std::thread::spawn(move || read_sectors(device, plan, tx, thread_stop));
        Ok(Self {
            chunks: rx,
            pending: Vec::new(),
            pos: 0,
            remaining,
            stop,
        })
    }

    /// Wait up to `timeout` for the first audio to arrive (the drive
    /// spinning up and seeking), so a caller can hand the reader to a
    /// real-time consumer that must not block. Errors when nothing came.
    pub fn wait_ready(&mut self, timeout: Duration) -> io::Result<()> {
        if self.pos < self.pending.len() || self.remaining == 0 {
            return Ok(());
        }
        match self.chunks.recv_timeout(timeout) {
            Ok(Ok(chunk)) => {
                self.pending = chunk;
                self.pos = 0;
                Ok(())
            }
            Ok(Err(e)) => Err(e),
            Err(RecvTimeoutError::Timeout) => {
                self.stop.store(true, Ordering::SeqCst);
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the drive did not start reading",
                ))
            }
            // The read thread ended without audio: `read` reports why.
            Err(RecvTimeoutError::Disconnected) => Ok(()),
        }
    }

    /// A handle that stops the reader from another thread.
    pub fn killer(&self) -> ReaderKiller {
        ReaderKiller(Arc::clone(&self.stop))
    }
}

/// Which sectors to read, and how much of the first one to drop (a skip
/// that lands mid-sector).
struct ReadPlan {
    first_sector: u32,
    end_sector: u32,
    lead_bytes: usize,
}

/// Read the plan's sectors in batches into `tx` until done, stopped, or
/// the receiver is gone. A batch that keeps failing ends the read with
/// its error.
fn read_sectors(
    device: sys::Device,
    plan: ReadPlan,
    tx: SyncSender<io::Result<Vec<u8>>>,
    stop: Arc<AtomicBool>,
) {
    let mut sector = plan.first_sector;
    let mut lead = plan.lead_bytes;
    while sector < plan.end_sector && !stop.load(Ordering::SeqCst) {
        let count = SECTORS_PER_READ.min(plan.end_sector - sector);
        let mut buf = vec![0u8; count as usize * BYTES_PER_SECTOR as usize];
        let mut result = device.read_sectors(sector, &mut buf);
        for _ in 1..READ_ATTEMPTS {
            if result.is_ok() || stop.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
            result = device.read_sectors(sector, &mut buf);
        }
        if let Err(e) = result {
            let _ = tx.send(Err(io::Error::new(
                e.kind(),
                format!("reading sector {sector}: {e}"),
            )));
            return;
        }
        if lead > 0 {
            buf.drain(..lead);
            lead = 0;
        }
        if tx.send(Ok(buf)).is_err() {
            return;
        }
        sector += count;
    }
}

/// What a non-blocking [`TrackReader::try_read`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TryRead {
    /// This many bytes were copied in.
    Data(usize),
    /// The drive has not delivered the next audio yet.
    Pending,
    /// The track is complete.
    End,
}

impl TrackReader {
    /// Copy what is already buffered into `buf`, up to the track's end.
    fn take_buffered(&mut self, buf: &mut [u8]) -> Option<usize> {
        if self.pos >= self.pending.len() {
            return None;
        }
        let n = (self.pending.len() - self.pos)
            .min(buf.len())
            .min(self.remaining as usize);
        buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
        self.pos += n;
        self.remaining -= n as u64;
        Some(n)
    }

    /// The read thread ended before the track did.
    fn ended_early(&self) -> io::Error {
        // Not `Interrupted` for a stopped read: `io::copy` (the rip's
        // feeder) retries that kind, forever here.
        if self.stop.load(Ordering::SeqCst) {
            io::Error::other("disc read stopped")
        } else {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("disc read ended {} bytes short", self.remaining),
            )
        }
    }

    /// Like `read`, but never waits on the drive: for a real-time
    /// consumer (the audio output callback), which must not block.
    pub fn try_read(&mut self, buf: &mut [u8]) -> io::Result<TryRead> {
        loop {
            if self.remaining == 0 {
                return Ok(TryRead::End);
            }
            if let Some(n) = self.take_buffered(buf) {
                return Ok(TryRead::Data(n));
            }
            match self.chunks.try_recv() {
                Ok(Ok(chunk)) => {
                    self.pending = chunk;
                    self.pos = 0;
                }
                Ok(Err(e)) => return Err(e),
                Err(mpsc::TryRecvError::Empty) => return Ok(TryRead::Pending),
                Err(mpsc::TryRecvError::Disconnected) => return Err(self.ended_early()),
            }
        }
    }
}

impl Read for TrackReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.remaining == 0 {
                return Ok(0);
            }
            if let Some(n) = self.take_buffered(buf) {
                return Ok(n);
            }
            match self.chunks.recv() {
                Ok(Ok(chunk)) => {
                    self.pending = chunk;
                    self.pos = 0;
                }
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err(self.ended_early()),
            }
        }
    }
}

impl Drop for TrackReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;

    /// `CDROMREADAUDIO` from `<linux/cdrom.h>`.
    const CDROMREADAUDIO: libc::c_ulong = 0x530e;
    /// `addr_format`: the address is a logical block (LSN).
    const CDROM_LBA: u8 = 0x01;

    /// `struct cdrom_read_audio`. Its `union cdrom_addr` is 4 bytes
    /// (`int lba`, or a 3-byte MSF we never use).
    #[repr(C)]
    struct CdromReadAudio {
        lba: libc::c_int,
        addr_format: u8,
        nframes: libc::c_int,
        buf: *mut u8,
    }

    pub struct Device(File);

    impl Device {
        /// `O_NONBLOCK` opens the drive without waiting on (or failing
        /// for) the tray and media checks a plain open makes.
        pub fn open(path: &Path) -> io::Result<Self> {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
                .map(Device)
        }

        /// Read `buf.len() / 2352` sectors of audio starting at `lsn`.
        pub fn read_sectors(&self, lsn: u32, buf: &mut [u8]) -> io::Result<()> {
            let mut request = CdromReadAudio {
                lba: lsn as libc::c_int,
                addr_format: CDROM_LBA,
                nframes: (buf.len() / super::BYTES_PER_SECTOR as usize) as libc::c_int,
                buf: buf.as_mut_ptr(),
            };
            // SAFETY: `request` points at `buf`, which outlives the call
            // and holds exactly `nframes` sectors.
            let rc = unsafe {
                libc::ioctl(
                    self.0.as_raw_fd(),
                    CDROMREADAUDIO as _,
                    &mut request as *mut CdromReadAudio,
                )
            };
            if rc < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    use std::io;
    use std::path::Path;

    pub struct Device;

    impl Device {
        pub fn open(_path: &Path) -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "reading CD audio from the drive is Linux-only",
            ))
        }

        pub fn read_sectors(&self, _lsn: u32, _buf: &mut [u8]) -> io::Result<()> {
            unreachable!("never opened")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cd::discid::TocTrack;

    fn toc() -> DiscToc {
        DiscToc {
            first_track: 1,
            last_track: 2,
            lead_out_lba: 100_000,
            tracks: vec![
                TocTrack {
                    number: 1,
                    offset_lba: 150,
                },
                TocTrack {
                    number: 2,
                    offset_lba: 50_000,
                },
            ],
        }
    }

    #[test]
    fn pcm_bytes_cover_whole_sectors_minus_the_skip() {
        // Track 1: 49_850 sectors.
        assert_eq!(track_pcm_bytes(&toc(), 1, 0), Some(49_850 * 2352));
        // 1 s in: 44_100 frames fewer.
        assert_eq!(
            track_pcm_bytes(&toc(), 1, 1000),
            Some(49_850 * 2352 - 44_100 * 4)
        );
        assert_eq!(track_pcm_bytes(&toc(), 3, 0), None);
    }

    /// A reader over a fake read thread: `chunks` arrive, then the sender
    /// is either dropped (the read ended) or held open (a slow drive).
    fn fake(remaining: u64) -> (TrackReader, SyncSender<io::Result<Vec<u8>>>) {
        let (tx, rx) = mpsc::sync_channel(8);
        let reader = TrackReader {
            chunks: rx,
            pending: Vec::new(),
            pos: 0,
            remaining,
            stop: Arc::new(AtomicBool::new(false)),
        };
        (reader, tx)
    }

    #[test]
    fn stops_at_exactly_the_track_length_even_if_more_arrives() {
        let (mut r, tx) = fake(6);
        tx.send(Ok(vec![1, 2, 3, 4])).unwrap();
        tx.send(Ok(vec![5, 6, 7, 8])).unwrap();
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        assert_eq!(out, [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn a_read_that_ends_early_is_an_error() {
        let (mut r, tx) = fake(10_000);
        tx.send(Ok(vec![1; 4])).unwrap();
        drop(tx);
        let mut out = Vec::new();
        let err = r.read_to_end(&mut out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn a_drive_error_reaches_the_caller() {
        let (mut r, tx) = fake(10_000);
        tx.send(Err(io::Error::other("reading sector 7: EIO")))
            .unwrap();
        let mut buf = [0u8; 4];
        assert!(r
            .read(&mut buf)
            .unwrap_err()
            .to_string()
            .contains("sector 7"));
    }

    #[test]
    fn try_read_never_waits() {
        let (mut r, tx) = fake(8);
        let mut buf = [0u8; 8];
        assert_eq!(r.try_read(&mut buf).unwrap(), TryRead::Pending);
        tx.send(Ok(vec![5; 4])).unwrap();
        assert_eq!(r.try_read(&mut buf).unwrap(), TryRead::Data(4));
        tx.send(Ok(vec![6; 8])).unwrap();
        assert_eq!(
            r.try_read(&mut buf).unwrap(),
            TryRead::Data(4),
            "stops at the end"
        );
        assert_eq!(r.try_read(&mut buf).unwrap(), TryRead::End);

        let (mut broken, tx) = fake(8);
        tx.send(Err(io::Error::other("EIO"))).unwrap();
        assert!(broken.try_read(&mut buf).is_err());
    }

    #[test]
    fn wait_ready_buffers_the_first_chunk_or_times_out() {
        let (mut r, tx) = fake(8);
        tx.send(Ok(vec![3; 4])).unwrap();
        r.wait_ready(Duration::from_millis(50)).unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(r.read(&mut buf).unwrap(), 4);
        assert_eq!(buf, [3; 4]);

        let (mut silent, _tx) = fake(8);
        let err = silent.wait_ready(Duration::from_millis(20)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(silent.stop.load(Ordering::SeqCst), "the read is let go");
    }

    /// A killed reader must end a rip's `io::copy`, which retries
    /// `Interrupted` reads.
    #[test]
    fn a_killed_reader_ends_io_copy() {
        let (mut r, tx) = fake(10_000);
        r.killer().kill();
        drop(tx); // the read thread sees the flag and exits
        let err = io::copy(&mut r, &mut io::sink()).unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn dropping_or_killing_stops_the_read_thread() {
        let (r, _tx) = fake(8);
        let killer = r.killer();
        let flag = Arc::clone(&r.stop);
        killer.kill();
        assert!(flag.load(Ordering::SeqCst));
        flag.store(false, Ordering::SeqCst);
        drop(r);
        assert!(flag.load(Ordering::SeqCst));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn opening_a_missing_drive_is_a_disc_read_error() {
        let err = TrackReader::open(Path::new("/nonexistent/sr9"), &toc(), 1, 0, 4)
            .err()
            .expect("no such drive");
        assert!(matches!(err, RipError::DiscRead(m) if m.contains("/nonexistent/sr9")));
    }
}
