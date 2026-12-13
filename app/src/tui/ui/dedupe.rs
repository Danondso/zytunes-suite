//! The Duplicates screen (`U`). State and keys: `app/dedupe.rs`.

use std::path::Path;

use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;

use super::util::{compute_scroll, truncate};
use crate::app::{
    format_bytes_compact, App, Aside, DedupeConfirm, DedupeScreen, DedupeTab, Found, FoundRow,
};
use crate::background::DedupeRun;

pub(super) fn draw_dedupe(f: &mut Frame, app: &App) {
    let Some(screen) = app.dedupe.as_ref() else {
        return;
    };
    let t = app.theme();
    let area = f.area();
    let width = (area.width * 90 / 100)
        .max(50)
        .min(area.width.saturating_sub(2));
    let height = (area.height * 85 / 100)
        .max(10)
        .min(area.height.saturating_sub(2));
    let rect = Rect::new(
        (area.width.saturating_sub(width)) / 2,
        (area.height.saturating_sub(height)) / 2,
        width,
        height,
    );
    f.render_widget(Clear, rect);
    let block = t
        .block()
        .border_style(Style::default().fg(t.selection_bg))
        .title(format!(" Duplicates — {} ", screen.label))
        .style(Style::default().bg(t.main_bg));
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    if inner.height < 5 || inner.width < 30 {
        return;
    }

    let found_count = match &screen.found {
        Found::Ready(songs) => songs
            .iter()
            .map(|s| s.song.extras.len())
            .sum::<usize>()
            .to_string(),
        Found::Comparing { .. } => "…".into(),
        Found::Failed(_) => "!".into(),
    };
    let aside_count = match &screen.aside {
        Aside::Ready(entries) => entries.len().to_string(),
        Aside::Loading => "…".into(),
        Aside::Failed(_) => "!".into(),
    };
    let tab = |label: String, on: bool| {
        if on {
            Span::styled(format!(" {label} "), t.selected())
        } else {
            Span::styled(format!(" {label} "), t.dim())
        }
    };
    let tabs = Line::from(vec![
        tab(
            format!("Found {found_count}"),
            screen.tab == DedupeTab::Found,
        ),
        Span::raw(" "),
        tab(
            format!("Set aside {aside_count}"),
            screen.tab == DedupeTab::SetAside,
        ),
    ]);
    f.render_widget(Paragraph::new(tabs), Rect { height: 1, ..inner });

    let body = Rect {
        y: inner.y + 2,
        height: inner.height - 4,
        ..inner
    };
    let width = body.width as usize;
    let (lines, cursor_line) = match screen.tab {
        DedupeTab::Found => found_lines(app, screen, width),
        DedupeTab::SetAside => aside_lines(app, screen, width),
    };
    let visible = body.height as usize;
    let scroll = compute_scroll(cursor_line, visible, lines.len());
    let shown: Vec<Line> = lines.into_iter().skip(scroll).take(visible).collect();
    f.render_widget(Paragraph::new(shown), body);

    let status = Rect {
        y: inner.y + inner.height - 1,
        height: 1,
        ..inner
    };
    let line = match (&screen.moving, &screen.note) {
        (Some(m), _) => Line::from(Span::styled(
            match m.kind {
                DedupeRun::SetAside => format!(
                    " Setting aside {}/{}…  Esc stops after the current song",
                    m.done, m.total
                ),
                DedupeRun::Restore => format!(" Restoring {} copy(ies)…", m.total),
                DedupeRun::Delete => format!(" Moving {} copy(ies) to the trash…", m.total),
            },
            t.dim(),
        )),
        (None, Some((note, is_error))) => Line::from(Span::styled(
            format!(" {note}"),
            if *is_error { t.error() } else { t.success() },
        )),
        (None, None) => Line::from(Span::styled(hint(screen), t.dim())),
    };
    f.render_widget(Paragraph::new(line), status);

    if let Some(confirm) = &screen.confirm {
        draw_confirm(f, app, screen, confirm);
    }
}

fn hint(screen: &DedupeScreen) -> String {
    match screen.tab {
        DedupeTab::Found => {
            let (n, bytes) = screen.ticked_totals();
            format!(
                " Space tick · ←/→ choose the copy to keep · p play · Enter set aside {n} ({}) · [/] or s artist · A library · Tab · Esc",
                format_bytes_compact(bytes)
            )
        }
        DedupeTab::SetAside => {
            " Space tick · p play · r restore · u restore last run · x to trash · [/] or s artist · Tab · Esc"
                .into()
        }
    }
}

/// The path below the library (or the duplicates folder).
fn shown(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

fn found_lines<'a>(app: &App, screen: &'a DedupeScreen, width: usize) -> (Vec<Line<'a>>, usize) {
    let t = app.theme();
    let songs = match &screen.found {
        Found::Comparing { done, total } => {
            let text = if *total == 0 {
                " Looking for songs with more than one copy…".to_string()
            } else {
                format!(" Comparing audio: {done} of {total} files…")
            };
            return (vec![Line::from(Span::styled(text, t.dim()))], 0);
        }
        Found::Failed(why) => {
            return (
                vec![Line::from(Span::styled(format!(" {why}"), t.error()))],
                0,
            )
        }
        Found::Ready(songs) if songs.is_empty() => {
            let text = " No song here has a second copy. ] goes to the next artist that has one, A searches the whole library.";
            return (vec![Line::from(Span::styled(text, t.dim()))], 0);
        }
        Found::Ready(songs) => songs,
    };
    let cursor = screen.found_rows().get(screen.found_cursor).copied();
    let root = &screen.music_root;
    let playing = playing_path(app);
    let shown = |path: &Path, root: &Path| {
        let name = shown(path, root);
        if playing.as_deref() == Some(path) {
            format!("▶ {name}")
        } else {
            name
        }
    };
    let mut lines = Vec::new();
    let mut cursor_line = 0;
    let row = |mark: &str, label: &str, quality: String, path: String, on: bool, style: Style| {
        let text = truncate(&format!("{mark} {label:<6} {quality:<16} {path}"), width);
        Line::from(Span::styled(text, if on { t.selected() } else { style }))
    };
    for (s, found) in songs.iter().enumerate() {
        let song = &found.song;
        let track = &song.keep.track;
        let heading = format!(
            " {} — {} / {}",
            song.title(),
            track.grouping_artist(),
            track.album
        );
        lines.push(Line::from(Span::styled(
            truncate(&heading, width),
            Style::default()
                .fg(t.header_text)
                .add_modifier(Modifier::BOLD),
        )));
        let on = cursor == Some(FoundRow::Keep(s));
        if on {
            cursor_line = lines.len();
        }
        lines.push(row(
            "    ",
            "keep",
            song.keep.quality(),
            shown(&song.keep.path, root),
            on,
            t.success(),
        ));
        for (e, extra) in song.extras.iter().enumerate() {
            let on = cursor == Some(FoundRow::Extra(s, e));
            if on {
                cursor_line = lines.len();
            }
            let mark = if found.ticked[e] { " [x]" } else { " [ ]" };
            let label = if extra.is_certain() { "extra" } else { "check" };
            lines.push(row(
                mark,
                label,
                extra.copy.quality(),
                shown(&extra.copy.path, root),
                on,
                Style::default().fg(t.sidebar_text),
            ));
            let notes = extra.doubts.iter().map(ToString::to_string).chain(
                (!extra.kept_lacks.is_empty())
                    .then(|| format!("the kept copy lacks: {}", extra.kept_lacks.join(", "))),
            );
            for note in notes {
                lines.push(Line::from(Span::styled(
                    truncate(&format!("             · {note}"), width),
                    t.dim(),
                )));
            }
        }
    }
    (lines, cursor_line)
}

/// The file playing now, to mark its row.
fn playing_path(app: &App) -> Option<std::path::PathBuf> {
    let np = app.now_playing.as_ref()?;
    np.playlist
        .get(np.track_index)?
        .location
        .as_ref()
        .map(Into::into)
}

fn aside_lines<'a>(app: &App, screen: &'a DedupeScreen, width: usize) -> (Vec<Line<'a>>, usize) {
    let t = app.theme();
    match &screen.aside {
        Aside::Loading => return (vec![Line::from(Span::styled(" Reading…", t.dim()))], 0),
        Aside::Failed(why) => {
            return (
                vec![Line::from(Span::styled(format!(" {why}"), t.error()))],
                0,
            )
        }
        Aside::Ready(entries) if entries.is_empty() => {
            let text = format!(" Nothing is set aside in {}", screen.dir.display());
            return (vec![Line::from(Span::styled(text, t.dim()))], 0);
        }
        Aside::Ready(_) => {}
    }
    let mut lines = vec![Line::from(Span::styled(
        truncate(&format!(" In {}", screen.dir.display()), width),
        t.dim(),
    ))];
    let mut cursor_line = 0;
    let mut run = None;
    for (i, entry) in screen.aside_rows().into_iter().enumerate() {
        if run != Some(entry.run) {
            run = Some(entry.run);
            lines.push(Line::from(Span::styled(
                format!(" Set aside {}", when(entry.run)),
                Style::default()
                    .fg(t.header_text)
                    .add_modifier(Modifier::BOLD),
            )));
        }
        let on = i == screen.aside_cursor;
        if on {
            cursor_line = lines.len();
        }
        let mark = if screen.aside_ticked.contains(&entry.id) {
            "[x]"
        } else {
            "[ ]"
        };
        let text = format!(
            " {mark} {} / {} — {}   kept: {}",
            entry.artist,
            entry.album,
            entry.title,
            shown(&entry.kept, &screen.music_root)
        );
        let style = if on {
            t.selected()
        } else {
            Style::default().fg(t.sidebar_text)
        };
        lines.push(Line::from(Span::styled(truncate(&text, width), style)));
    }
    (lines, cursor_line)
}

/// A run's time, as `2026-12-12 14:03` in UTC.
fn when(unix_ms: u64) -> String {
    let secs = unix_ms / 1000;
    let days = (secs / 86_400) as i64;
    // Civil date from days since 1970 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year}-{month:02}-{day:02} {:02}:{:02} UTC",
        secs / 3600 % 24,
        secs / 60 % 60
    )
}

fn draw_confirm(f: &mut Frame, app: &App, screen: &DedupeScreen, confirm: &DedupeConfirm) {
    let t = app.theme();
    let area = f.area();
    let mut lines = vec![Line::from("")];
    match confirm {
        DedupeConfirm::SetAside { count, bytes } => {
            lines.push(Line::from(format!(
                " Set aside {count} copy(ies), {}, into",
                format_bytes_compact(*bytes)
            )));
            lines.push(Line::from(format!(" {}", screen.dir.display())));
            lines.push(Line::from(Span::styled(
                " Nothing is deleted. The Set aside tab puts them back.",
                t.modal_dim(),
            )));
        }
        DedupeConfirm::Delete { ids, bytes } => {
            lines.push(Line::from(format!(
                " Move {} copy(ies), {}, to the system trash?",
                ids.len(),
                format_bytes_compact(*bytes)
            )));
            lines.push(Line::from(Span::styled(
                " They can be got back from the trash until it is emptied.",
                t.modal_dim(),
            )));
            lines.push(Line::from(Span::styled(
                " Their play counts go to the copies that were kept.",
                t.modal_dim(),
            )));
        }
        DedupeConfirm::Restore { ids } => {
            lines.push(Line::from(format!(
                " Put {} copy(ies) back where they were?",
                ids.len()
            )));
            lines.push(Line::from(Span::styled(
                " A name taken since gets a numbered one; nothing is replaced.",
                t.modal_dim(),
            )));
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " Enter/y:go  Esc/n:cancel",
        t.modal_dim(),
    )));
    let longest = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let w = (longest + 3).max(40).min(area.width.saturating_sub(4));
    let h = (lines.len() as u16 + 2).min(area.height.saturating_sub(2));
    let rect = Rect::new(
        (area.width - w) / 2,
        (area.height.saturating_sub(h)) / 2,
        w,
        h,
    );
    f.render_widget(Clear, rect);
    let block = t
        .block()
        .style(t.modal())
        .border_style(t.success())
        .title(" Duplicates ")
        .title_alignment(Alignment::Center);
    f.render_widget(Paragraph::new(lines).block(block).style(t.modal()), rect);
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_screen_shows_what_will_move_and_why() {
        let mut app = crate::app::App::new();
        let mut keep = zytunes::library::Track {
            name: "Possum Kingdom".into(),
            artist: "Toadies".into(),
            album: "Rubberneck".into(),
            location: Some("/m/Toadies/Rubberneck/04 Possum Kingdom.m4a".into()),
            ..Default::default()
        };
        let file = |track: &zytunes::library::Track| zytunes::dedupe::SongFile {
            path: track.location.clone().unwrap().into(),
            track: track.clone(),
            stamp: zytunes::cache::FileFingerprint {
                mtime_secs: 0,
                size: 5_000_000,
            },
            audio: None,
            has_art: false,
        };
        let kept = file(&keep);
        keep.location = Some("/m/Toadies/Rubberneck/04 Possum Kingdom.mp3".into());
        let song = zytunes::dedupe::Song {
            keep: kept,
            extras: vec![zytunes::dedupe::Extra {
                copy: file(&keep),
                similarity: None,
                doubts: vec![zytunes::dedupe::Doubt::HardToRank],
                kept_lacks: vec!["year"],
            }],
        };
        app.dedupe = Some(crate::app::DedupeScreen {
            tab: crate::app::DedupeTab::Found,
            label: "Toadies".into(),
            artist: Some("Toadies".into()),
            stepping: None,
            quiet_end: false,
            previewing: None,
            found: crate::app::Found::Ready(vec![crate::app::FoundSong::for_test(song)]),
            found_cursor: 1,
            aside: crate::app::Aside::Loading,
            aside_cursor: 0,
            aside_ticked: Default::default(),
            confirm: None,
            moving: None,
            note: None,
            dir: "/Duplicates".into(),
            music_root: "/m".into(),
            cancel: Default::default(),
            gen: 0,
        });
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        term.draw(|f| super::draw_dedupe(f, &app)).unwrap();
        let buf = term.backend().buffer();
        let text: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        for expected in [
            "Duplicates — Toadies",
            "Found 1",
            "Set aside …",
            "Possum Kingdom — Toadies / Rubberneck",
            "keep",
            "Toadies/Rubberneck/04 Possum Kingdom.m4a",
            "[ ] check",
            "· bitrates do not say which sounds better",
            "· the kept copy lacks: year",
            "Enter set aside 0",
        ] {
            assert!(
                text.contains(expected),
                "{expected:?} missing from:\n{text}"
            );
        }
    }

    #[test]
    fn run_times_read_as_dates() {
        assert_eq!(super::when(0), "1970-01-01 00:00 UTC");
        assert_eq!(super::when(1_797_123_203_362), "2026-12-13 00:53 UTC");
        assert_eq!(super::when(951_782_400_000), "2000-02-29 00:00 UTC");
    }
}
