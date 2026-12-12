//! In-process smoke tests for the TUI. Drives the real `App` against a
//! `TestBackend` through the harness so each scenario flows through the same
//! key/event dispatchers production uses.
#![cfg(feature = "tui-testing")]

use crossterm::event::KeyCode;
use zytunes::background::{BgCommand, BgEvent, DeviceInfo, StorageInfo};
use zytunes::device::DeviceFamily;
use zytunes::testing::{Harness, MockLibrary};

/// Boots the harness, ticks once, and snapshots the rendered buffer. The
/// loading-library banner should appear because `App::new()` defaults
/// `loading_library` to false but the binary flips it on at startup — we
/// flip it on here too so the snapshot reflects what users actually see at
/// process start.
#[test]
fn boots_to_loading_state() {
    let mut h = Harness::new(120, 40);
    h.app.loading_library = true;
    h.step();

    let frame = h.render();
    insta::assert_snapshot!("boots_to_loading_state", frame);
}

/// `LibraryLoaded` populates the sidebar artist list and clears the loading
/// flag. Sidebar should hold the two distinct artists from `MockLibrary`.
#[test]
fn library_loaded_populates_sidebar() {
    let mut h = Harness::new(120, 40);
    h.app.loading_library = true;
    h.push_event(BgEvent::LibraryLoaded(Ok(Box::new(MockLibrary::small()))));
    h.step();

    assert!(!h.app.loading_library);
    assert_eq!(h.app.sidebar_items.len(), 2);
    assert!(!h.app.sidebar_items.is_empty());

    let frame = h.render();
    insta::assert_snapshot!("library_loaded_populates_sidebar", frame);
}

/// Connect flow: `DeviceDetected` flips status to Connecting, `SessionReady`
/// flips it to Connected, `DeviceTracksLoaded` populates the device index,
/// then pressing `v` toggles into Device browse mode. The harness should not
/// emit any user-visible commands during the flow (the binary's `c` handler
/// sends `Connect`, but we skipped that step so cmd_rx stays empty).
#[test]
fn device_connect_flow() {
    let mut h = Harness::new(120, 40);

    // Library has to be loaded first so the App can correlate device tracks.
    h.push_event(BgEvent::LibraryLoaded(Ok(Box::new(MockLibrary::small()))));
    h.step();

    h.push_event(BgEvent::DeviceDetected(DeviceInfo {
        name: "Zune 30 (test)".into(),
        firmware_version: Some("3.30".into()),
        serial_number: Some("TEST-0001".into()),
        usb_mode: Some("MTPZ".into()),
        manufacturer: Some("Microsoft".into()),
        model: Some("Zune 30".into()),
        family: DeviceFamily::Zune,
        volume_format: None,
    }));
    h.push_event(BgEvent::SessionReady(Some(StorageInfo {
        used_bytes: 1_000_000_000,
        free_bytes: 28_000_000_000,
        total_bytes: 29_000_000_000,
        used_percent: 4,
    })));
    h.push_event(BgEvent::DeviceTracksLoaded(vec![device_entry(
        100,
        "Radiohead/Kid A/Idioteque.mp3",
    )]));
    h.step();

    assert_eq!(
        h.app.device.status,
        zytunes::app::DeviceStatus::Connected,
        "session-ready should flip status to Connected"
    );
    assert_eq!(h.app.device.tracks.len(), 1);

    // Switch to Device browse mode through the public dispatcher.
    let outcome = h.key(KeyCode::Char('v'));
    assert_eq!(outcome, zytunes::app::KeyOutcome::Continue);
    assert_eq!(h.app.browse_mode, zytunes::app::BrowseMode::Device);

    // `v` doesn't enqueue any bg commands; the only commands the App might
    // have enqueued are auto-photo/video sync ones if env vars are set, so
    // tolerate those rather than asserting an exact empty list.
    let cmds = h.drain_commands();
    assert!(
        cmds.iter().all(|c| matches!(
            c,
            BgCommand::SyncPhotos { .. } | BgCommand::SyncVideos { .. }
        )),
        "unexpected bg commands: {:?}",
        cmds.iter().map(label).collect::<Vec<_>>()
    );

    let frame = h.render();
    insta::assert_snapshot!("device_connect_flow", frame);
}

/// Connected Zune in Device mode, as `device_connect_flow` leaves it.
fn connected_device_harness() -> Harness {
    let mut h = Harness::new(120, 40);
    h.push_event(BgEvent::LibraryLoaded(Ok(Box::new(MockLibrary::small()))));
    h.push_event(BgEvent::DeviceDetected(DeviceInfo {
        name: "Zune 30 (test)".into(),
        firmware_version: Some("3.30".into()),
        serial_number: Some("TEST-0001".into()),
        usb_mode: Some("MTPZ".into()),
        manufacturer: Some("Microsoft".into()),
        model: Some("Zune 30".into()),
        family: DeviceFamily::Zune,
        volume_format: None,
    }));
    h.push_event(BgEvent::SessionReady(None));
    h.push_event(BgEvent::DeviceTracksLoaded(vec![device_entry(
        100,
        "Radiohead/Kid A/Idioteque.mp3",
    )]));
    h.step();
    h.key(KeyCode::Char('v'));
    assert_eq!(h.app.browse_mode, zytunes::app::BrowseMode::Device);
    h.drain_commands();
    h
}

fn toast(h: &Harness) -> Option<(String, bool)> {
    h.app
        .toast_message
        .as_ref()
        .map(|(msg, _, is_error)| (msg.clone(), *is_error))
}

/// `B` asks first (showing where the files go), `Enter` hands the job to
/// the worker, and the worker's progress and completion drive the sync bar
/// and a toast.
#[test]
fn device_dump_flow() {
    let mut h = connected_device_harness();
    h.app.dump_dir = Some("/backups/zune".into());
    // The connect flow's "Loaded … tracks" toast would sit on the modal.
    h.app.toast_message = None;

    h.key(KeyCode::Char('B'));
    assert_eq!(
        h.app.pending_dump.as_deref(),
        Some(std::path::Path::new("/backups/zune"))
    );
    assert!(
        h.drain_commands().is_empty(),
        "nothing runs before the confirm"
    );
    insta::assert_snapshot!("device_dump_confirm", h.render());

    h.key(KeyCode::Enter);
    assert!(h.app.pending_dump.is_none());
    let cmds = h.drain_commands();
    assert!(
        matches!(
            cmds.as_slice(),
            [BgCommand::DumpDevice { dest }] if dest == std::path::Path::new("/backups/zune")
        ),
        "expected one DumpDevice, got {:?}",
        cmds.iter().map(label).collect::<Vec<_>>()
    );
    assert!(matches!(
        h.app.sync.status,
        zytunes::app::SyncStatus::Running { .. }
    ));

    // Esc mid-dump cancels through the sync path.
    h.key(KeyCode::Esc);
    assert!(matches!(
        h.drain_commands().as_slice(),
        [BgCommand::CancelSync]
    ));

    h.push_event(BgEvent::DumpComplete {
        copied: 3,
        already_there: 10,
        failed: 0,
        cancelled: true,
        error: None,
    });
    h.step();
    assert!(matches!(h.app.sync.status, zytunes::app::SyncStatus::Idle));
    assert_eq!(
        toast(&h),
        Some((
            "Dump cancelled: 3 copied, 10 already there, 0 failed".into(),
            false
        ))
    );
}

#[test]
fn device_dump_esc_at_the_confirm_runs_nothing() {
    let mut h = connected_device_harness();
    h.app.dump_dir = Some("/backups/zune".into());
    h.key(KeyCode::Char('B'));
    h.key(KeyCode::Esc);
    assert!(h.app.pending_dump.is_none());
    assert!(h.drain_commands().is_empty());
}

#[test]
fn device_dump_needs_a_connected_device_and_no_running_transfer() {
    let mut h = Harness::new(120, 40);
    h.app.browse_mode = zytunes::app::BrowseMode::Device;
    h.app.dump_dir = Some("/backups/zune".into());
    h.key(KeyCode::Char('B'));
    assert!(h.app.pending_dump.is_none());
    assert_eq!(toast(&h), Some(("Connect a device first".into(), true)));

    let mut h = connected_device_harness();
    h.app.dump_dir = Some("/backups/zune".into());
    h.app.sync.status = zytunes::app::SyncStatus::Running {
        current: 1,
        total: 5,
    };
    h.key(KeyCode::Char('B'));
    assert!(h.app.pending_dump.is_none());
    assert_eq!(
        toast(&h),
        Some(("Wait for the current transfer to finish".into(), true))
    );
}

#[test]
fn a_dump_the_device_ended_is_an_error_toast() {
    let mut h = connected_device_harness();
    h.app.sync.status = zytunes::app::SyncStatus::Running {
        current: 4,
        total: 9,
    };
    h.push_event(BgEvent::DumpComplete {
        copied: 4,
        already_there: 0,
        failed: 1,
        cancelled: false,
        error: Some("Device stopped responding".into()),
    });
    h.step();
    assert!(matches!(h.app.sync.status, zytunes::app::SyncStatus::Idle));
    assert_eq!(
        toast(&h),
        Some((
            "Dump stopped (4 copied, 0 already there, 1 failed): Device stopped responding".into(),
            true
        ))
    );
}

fn device_entry(object_id: u64, name: &str) -> zytunes::mtp::parse::DeviceEntry {
    zytunes::mtp::parse::DeviceEntry {
        object_id,
        storage_id: 0,
        format: "MP3".to_string(),
        size: 4_000_000,
        name: name.to_string(),
        track_number: None,
        disc_number: None,
        play_count: None,
        last_played: None,
        skip_count: None,
        rating: None,
        duration_ms: None,
    }
}

fn label(cmd: &BgCommand) -> &'static str {
    match cmd {
        BgCommand::LoadLibrary { .. } => "LoadLibrary",
        BgCommand::Connect => "Connect",
        BgCommand::LoadDeviceTracks => "LoadDeviceTracks",
        BgCommand::Disconnect => "Disconnect",
        BgCommand::ExecuteSyncQueue(_) => "ExecuteSyncQueue",
        BgCommand::AppendSyncQueue(_) => "AppendSyncQueue",
        BgCommand::RemoveFromDevice(_) => "RemoveFromDevice",
        BgCommand::SyncPhotos { .. } => "SyncPhotos",
        BgCommand::SyncVideos { .. } => "SyncVideos",
        BgCommand::CancelSync => "CancelSync",
        BgCommand::DumpDevice { .. } => "DumpDevice",
        BgCommand::LoadAlbumArt { .. } => "LoadAlbumArt",
        _ => "other",
    }
}

/// A three-track disc, identified by MusicBrainz.
fn identified_disc() -> zytunes::background::CdStatusEvent {
    use zytunes::cd::discid::{DiscToc, TocTrack};
    use zytunes::cd::drive::CdDrive;
    use zytunes::musicbrainz::{ArtistCredit, Medium, Release, Track};
    let titles = ["Opening Theme", "Level Two", "Boss Fight"];
    zytunes::background::CdStatusEvent::Identified {
        drive: CdDrive {
            path: "/dev/sr0".into(),
            name: "Optical".into(),
            media_present: Some(true),
        },
        // 3:20, 2:00, 1:20.
        toc: DiscToc {
            first_track: 1,
            last_track: 3,
            lead_out_lba: 30_150,
            tracks: vec![
                TocTrack {
                    number: 1,
                    offset_lba: 150,
                },
                TocTrack {
                    number: 2,
                    offset_lba: 15_150,
                },
                TocTrack {
                    number: 3,
                    offset_lba: 24_150,
                },
            ],
        },
        mb_disc_id: "TEST-DISC-ID".into(),
        primary: Box::new(Release {
            id: "r1".into(),
            title: "Cartridge Classics".into(),
            date: None,
            country: None,
            artist_credit: vec![ArtistCredit {
                name: "The Chiptunes".into(),
                joinphrase: None,
                artist: None,
            }],
            media: vec![Medium {
                position: Some(1),
                format: Some("CD".into()),
                track_count: Some(3),
                discs: vec![],
                tracks: titles
                    .iter()
                    .enumerate()
                    .map(|(i, t)| Track {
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
        }),
        alternates: vec![],
    }
}

/// Inserting a disc flags it in the footer; `v` opens the Disc view, the
/// MusicBrainz popup opens by itself, and after Esc the disc flies into
/// the drive. Then a rip shows per-row status.
#[test]
fn disc_view_flow() {
    use zytunes::background::{RipEvent, RipTrackResult};
    let mut h = Harness::new(120, 40);
    h.push_event(BgEvent::LibraryLoaded(Ok(Box::new(MockLibrary::small()))));
    h.step();

    h.push_event(BgEvent::CdStatus(identified_disc()));
    h.step();
    assert!(h.render().contains("CD inserted — press v"));

    h.key(KeyCode::Char('v'));
    assert!(h.app.import_overlay.is_some(), "popup offered on arrival");
    h.key(KeyCode::Esc);
    insta::assert_snapshot!("disc_view_intro", h.render());

    for _ in 0..40 {
        h.tick();
    }
    h.push_event(BgEvent::RipEvent(RipEvent::Started {
        position: 1,
        current: 1,
        total: 2,
    }));
    h.push_event(BgEvent::RipEvent(RipEvent::TrackDone {
        position: 1,
        track_title: "Opening Theme".into(),
        result: RipTrackResult::Ripped,
    }));
    h.push_event(BgEvent::RipEvent(RipEvent::Started {
        position: 2,
        current: 2,
        total: 2,
    }));
    h.push_event(BgEvent::RipEvent(RipEvent::Progress { elapsed_ms: 60_000 }));
    h.step();
    let frame = h.render();
    assert!(frame.contains("★ DONE"));
    assert!(frame.contains("50%"));
    insta::assert_snapshot!("disc_view_ripping", frame);

    // The rip finishes and auto-ejects: the view stays with the results
    // while the disc slides back out of the drive.
    h.push_event(BgEvent::RipEvent(RipEvent::TrackDone {
        position: 2,
        track_title: "Level Two".into(),
        result: RipTrackResult::Ripped,
    }));
    h.push_event(BgEvent::RipEvent(RipEvent::Complete {
        ripped: 2,
        failed: 0,
        cancelled: false,
        ejected: true,
    }));
    h.push_event(BgEvent::CdStatus(
        zytunes::background::CdStatusEvent::NoMedia,
    ));
    h.step();
    for _ in 0..40 {
        h.tick();
    }
    h.step();
    let frame = h.render();
    assert!(frame.contains("DISC EJECTED"));
    insta::assert_snapshot!("disc_view_ejected", frame);
}

/// Two pressings of the disc: `]` shows the other one's details, and the
/// popup opens on it.
#[test]
fn disc_view_match_picker() {
    use zytunes::background::CdStatusEvent;
    let mut h = Harness::new(120, 40);
    h.push_event(BgEvent::LibraryLoaded(Ok(Box::new(MockLibrary::small()))));
    h.step();
    let CdStatusEvent::Identified {
        drive,
        toc,
        mb_disc_id,
        primary,
        ..
    } = identified_disc()
    else {
        unreachable!()
    };
    let mut other = (*primary).clone();
    other.id = "r2".into();
    other.country = Some("JP".into());
    other.date = Some("1994-03-02".into());
    other.barcode = Some("4988001234567".into());
    h.push_event(BgEvent::CdStatus(CdStatusEvent::Identified {
        drive,
        toc,
        mb_disc_id,
        primary,
        alternates: vec![other],
    }));
    h.step();
    h.key(KeyCode::Char('v'));
    h.key(KeyCode::Esc);
    for _ in 0..40 {
        h.tick();
    }
    h.key(KeyCode::Char(']'));
    h.step();
    let frame = h.render();
    assert!(frame.contains("MATCH 2/2"));
    assert!(frame.contains("JP · 1994-03-02 · 4988001234567"));
    insta::assert_snapshot!("disc_view_match_picker", frame);
    h.key(KeyCode::Char('i'));
    assert_eq!(
        h.app.import_overlay.as_ref().unwrap().current_release().id,
        "r2"
    );
}

/// A lookup that failed says why on the view, and `R` asks again.
#[test]
fn disc_view_lookup_failed() {
    use zytunes::background::CdStatusEvent;
    let mut h = Harness::new(120, 40);
    h.push_event(BgEvent::LibraryLoaded(Ok(Box::new(MockLibrary::small()))));
    h.step();
    let CdStatusEvent::Identified {
        drive,
        toc,
        mb_disc_id,
        ..
    } = identified_disc()
    else {
        unreachable!()
    };
    h.push_event(BgEvent::CdStatus(CdStatusEvent::UnknownDisc {
        drive,
        toc,
        mb_disc_id,
        reason: "MusicBrainz lookup failed: transport error: timed out reading response".into(),
    }));
    h.step();
    h.key(KeyCode::Char('v'));
    for _ in 0..40 {
        h.tick();
    }
    h.step();
    let frame = h.render();
    assert!(frame.contains("R ASKS AGAIN · / SEARCHES"));
    assert!(frame.contains("timed out reading response"));
    insta::assert_snapshot!("disc_view_lookup_failed", frame);
    h.key(KeyCode::Char('R'));
    assert!(h
        .drain_commands()
        .iter()
        .any(|c| matches!(c, BgCommand::DetectCd { relookup: true, .. })));
}
