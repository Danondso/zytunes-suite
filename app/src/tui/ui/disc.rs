//! The Disc view: the audio CD in the drive, drawn in place of the browser.
//!
//! ```text
//! ╔══════════════════ ░▒▓ AUDIO CD ▓▒░ ═══════════════════╗
//! ║ ╔════════════════════════════╗   ★ DISC IDENTIFIED ★   ║
//! ║ ║ ▓▒░ ZY-ROM 52X      ●  ◐   ║                         ║
//! ║ ║ ┌──────────────────────┐   ║   Abbey Road            ║
//! ║ ║ │██████████░░░░░░░░░░░░│ ▲   The Beatles  ◖ disc ◗   ║
//! ║ ║ └──────────────────────┘   ║   TRACKS 17  TIME 47:23 ║
//! ║ ╚════════════════════════════╝                         ║
//! ║   #  TITLE                         TIME  STATUS        ║
//! ║ ► 01 Come Together                 4:20  ★ DONE        ║
//! ║   02 Something                     3:03  ▓▓▓▓░░░░ 42%  ║
//! ```
//!
//! A disc opened for the first time flies in from the right and slides
//! into the drive's slot ([`INTRO_FRAMES`]). The drive's LED says where
//! the disc stands: amber blinking while MusicBrainz is being asked,
//! green when identified (blinking while ripping), red for an unknown
//! disc. Everything animates off `App::anim_frame` (20 fps), so a frame
//! number fully determines a picture.

use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Cell, Paragraph, Row, Table, TableState};
use ratatui::Frame;

use crate::app::{App, DiscPhase, DiscRow, DiscSession, RowStatus};
use crate::theme::Theme;

/// Width of the drive drawing.
const DRIVE_W: usize = 30;
/// The drive plus room on its right for the disc to fly in from.
const CANVAS_W: usize = DRIVE_W + 2 + DISC_W;
const CANVAS_H: usize = 6;
/// Interior width of the drive's slot.
const SLOT_W: usize = 22;
/// The disc sprite. `.` is transparent.
const DISC: [&str; 3] = [".▄█████▄.", "██▀ ◉ ▀██", ".▀█████▀."];
const DISC_W: usize = 9;
// The slot (starting at column 3) must end before the eject glyph.
const _: () = assert!(3 + SLOT_W < DRIVE_W - 3);

/// Frames the disc hovers beside the drive before sliding in.
const HOVER_FRAMES: usize = 6;
/// Frames of the whole insert animation (hover + slide).
pub(crate) const INTRO_FRAMES: usize = HOVER_FRAMES + 16;

const LED_AMBER: Color = Color::Rgb(255, 176, 0);
const LED_GREEN: Color = Color::Rgb(64, 255, 96);
const LED_RED: Color = Color::Rgb(255, 64, 64);

/// Spinner shown beside the LED while a rip runs.
const SPINNER: [char; 4] = ['◐', '◓', '◑', '◒'];

/// The drive's activity light.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Led {
    Off,
    Amber,
    Green,
    Red,
}

/// The LED for `disc` at `t` frames into its intro: dark until the disc
/// is in, then amber blinking while MusicBrainz is asked, green (blinking
/// fast while ripping), red for an unknown disc.
pub(crate) fn led_state(phase: &DiscPhase, ripping: bool, t: usize) -> Led {
    if t < INTRO_FRAMES {
        return Led::Off;
    }
    let blink = |period: usize| (t / period).is_multiple_of(2);
    match phase {
        DiscPhase::Reading if blink(8) => Led::Amber,
        DiscPhase::Reading => Led::Off,
        DiscPhase::Identified if ripping && !blink(3) => Led::Off,
        DiscPhase::Identified => Led::Green,
        DiscPhase::Unknown { .. } => Led::Red,
    }
}

/// Column of the disc sprite's left edge `t` frames into the intro, or
/// `None` once it is all the way in.
pub(crate) fn disc_x(t: usize) -> Option<usize> {
    let start = DRIVE_W + 2;
    let end = DRIVE_W - DISC_W; // fully hidden behind the drive's wall
    if t < HOVER_FRAMES {
        return Some(start);
    }
    if t >= INTRO_FRAMES {
        return None;
    }
    let slide = t - HOVER_FRAMES;
    let span = INTRO_FRAMES - HOVER_FRAMES;
    Some(start - (start - end) * slide / span)
}

/// Where the disc sprite is: flying in for the intro, or, once a rip has
/// ejected it (`ejected_since` frames ago), the same path played
/// backwards so it slides out and comes to rest beside the drive.
pub(crate) fn disc_sprite_x(since_intro: usize, ejected_since: Option<usize>) -> Option<usize> {
    match ejected_since {
        Some(t) => disc_x(INTRO_FRAMES.saturating_sub(t)),
        None => disc_x(since_intro),
    }
}

/// A grid of styled cells, flattened to `Line`s for a `Paragraph`.
struct Canvas {
    cells: Vec<Vec<(char, Style)>>,
}

impl Canvas {
    fn new(w: usize, h: usize) -> Self {
        Self {
            cells: vec![vec![(' ', Style::default()); w]; h],
        }
    }

    fn put(&mut self, x: usize, y: usize, ch: char, style: Style) {
        if let Some(cell) = self.cells.get_mut(y).and_then(|r| r.get_mut(x)) {
            *cell = (ch, style);
        }
    }

    fn text(&mut self, x: usize, y: usize, s: &str, style: Style) {
        for (i, ch) in s.chars().enumerate() {
            self.put(x + i, y, ch, style);
        }
    }

    fn into_lines(self) -> Vec<Line<'static>> {
        self.cells
            .into_iter()
            .map(|row| {
                let mut spans: Vec<Span<'static>> = Vec::new();
                let mut run = String::new();
                let mut run_style = Style::default();
                for (ch, style) in row {
                    if style != run_style && !run.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut run), run_style));
                    }
                    run_style = style;
                    run.push(ch);
                }
                spans.push(Span::styled(run, run_style));
                Line::from(spans)
            })
            .collect()
    }
}

/// Draw the Disc view into the browser's area.
pub(super) fn draw_disc_view(f: &mut Frame, app: &App, area: Rect) {
    let t = app.theme();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(t.active_border())
        .title(Span::styled(
            " ░▒▓ AUDIO CD ▓▒░ ",
            Style::default()
                .fg(t.accent_secondary)
                .add_modifier(Modifier::BOLD),
        ))
        .title_alignment(Alignment::Center)
        .style(Style::default().bg(t.main_bg));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let Some(disc) = &app.cd.disc else {
        // The view closes when the disc goes; this only shows for the
        // frame in between.
        f.render_widget(Paragraph::new("No disc in the drive").style(t.dim()), inner);
        return;
    };

    let frame = app.anim_frame;
    let since_intro = disc
        .intro_frame
        .map_or(INTRO_FRAMES, |start| frame.wrapping_sub(start));
    let ripping = app.cd.rip.is_some();

    let header_h = if inner.height >= 14 {
        CANVAS_H as u16
    } else {
        0
    };
    // The row under the drive: a gap, or the detail line when there is one.
    let detail = detail_line(t, disc, app);
    let gap = u16::from(header_h > 0 || detail.is_some());
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_h),
            Constraint::Length(gap),
            Constraint::Min(3),
        ])
        .split(inner);
    if let Some(line) = detail {
        f.render_widget(Paragraph::new(line), parts[1].inner(margin_x(1)));
    }

    if header_h > 0 {
        let show_drive = inner.width as usize >= CANVAS_W + 30;
        let header = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(if show_drive { CANVAS_W as u16 + 4 } else { 0 }),
                Constraint::Min(20),
            ])
            .split(parts[0]);
        if show_drive {
            let drive = drive_canvas(t, disc, app, since_intro, frame);
            f.render_widget(Paragraph::new(drive), header[0].inner(margin_x(1)));
        }
        draw_hud(f, t, disc, app, since_intro, frame, header[1]);
    }

    draw_disc_table(f, t, disc, app.playing_disc_row(), ripping, frame, parts[2]);
}

/// The full-width line under the drive: why a lookup failed, or which of
/// several MusicBrainz matches, and which disc of a set, the rows show.
/// `None` when there is nothing to choose between.
fn detail_line(t: &Theme, disc: &DiscSession, app: &App) -> Option<Line<'static>> {
    let dim = Style::default().fg(t.dim_text);
    let badge = Style::default()
        .fg(t.accent_secondary)
        .add_modifier(Modifier::BOLD);
    let disc_of = disc.current_match().and_then(|m| m.disc_of());
    match &disc.phase {
        // A failed lookup with no match from a search: say why.
        DiscPhase::Unknown { reason } if disc.matches.is_empty() => {
            // A server's error body can run to many lines; the first says it.
            let first = reason.lines().next().unwrap_or_default();
            Some(Line::from(vec![
                Span::styled(format!("✗ {first}"), t.error()),
                Span::styled("  R asks again", dim),
            ]))
        }
        _ if (disc.matches.len() > 1 || disc_of.is_some()) && app.cd.rip.is_none() => {
            let details = disc
                .current_match()
                .map(|m| crate::app::release_details(&m.release))
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| "no country / date / barcode".into());
            let mut spans = Vec::new();
            let mut hints = Vec::new();
            if disc.matches.len() > 1 {
                spans.push(Span::styled(
                    format!("MATCH {}/{} ", disc.match_idx + 1, disc.matches.len()),
                    badge,
                ));
                hints.push("[ ] other match");
            }
            if let Some((n, of)) = disc_of {
                spans.push(Span::styled(format!("DISC {n}/{of} "), badge));
                hints.push("d other disc");
            }
            hints.push("/ search");
            spans.push(Span::styled(details, Style::default().fg(t.header_text)));
            spans.push(Span::styled(format!("  {}", hints.join(" · ")), dim));
            Some(Line::from(spans))
        }
        _ => None,
    }
}

fn margin_x(x: u16) -> ratatui::layout::Margin {
    ratatui::layout::Margin {
        horizontal: x,
        vertical: 0,
    }
}

/// The drive, its LED and slot, and (during the intro) the disc flying in.
fn drive_canvas(
    t: &Theme,
    disc: &DiscSession,
    app: &App,
    since_intro: usize,
    frame: usize,
) -> Vec<Line<'static>> {
    let mut c = Canvas::new(CANVAS_W, CANVAS_H);
    let frame_style = Style::default().fg(t.border);
    let face = Style::default().fg(t.header_text);
    let dim = Style::default().fg(t.dim_text);

    let bar = "═".repeat(DRIVE_W - 2);
    c.text(0, 0, &format!("╔{bar}╗"), frame_style);
    c.text(0, 5, &format!("╚{bar}╝"), frame_style);
    for y in 1..5 {
        c.put(0, y, '║', frame_style);
        // Row 3 is the slot's mouth on the right wall: left open so the
        // disc visibly goes in through it.
        if y != 3 {
            c.put(DRIVE_W - 1, y, '║', frame_style);
        }
    }
    c.text(2, 1, "▓▒░", Style::default().fg(t.accent_secondary));
    c.text(
        6,
        1,
        "ZY-ROM 52X",
        face.add_modifier(Modifier::BOLD | Modifier::ITALIC),
    );
    let rule = "─".repeat(SLOT_W);
    c.text(2, 2, &format!("┌{rule}┐"), dim);
    c.text(2, 4, &format!("└{rule}┘"), dim);
    c.put(2, 3, '│', dim);
    c.put(3 + SLOT_W, 3, '│', dim);
    c.put(DRIVE_W - 3, 3, '▲', dim);

    // Slot contents.
    let ripping = app.cd.rip.is_some();
    let ejected_since = disc.ejected_at.map(|f| frame.wrapping_sub(f));
    let loaded = since_intro >= INTRO_FRAMES && ejected_since.is_none();
    for i in 0..SLOT_W {
        let (ch, style) = if !loaded {
            (' ', dim)
        } else if let Some(pct) = ripping.then(|| current_rip_percent(disc, app)).flatten() {
            if i * 100 < usize::from(pct) * SLOT_W {
                ('█', Style::default().fg(t.progress_bar))
            } else {
                ('░', dim)
            }
        } else if disc.phase == DiscPhase::Reading {
            // A read head sweeping back and forth.
            let period = 2 * (SLOT_W - 1);
            let pos = frame % period;
            let head = if pos < SLOT_W { pos } else { period - pos };
            if i == head {
                ('█', Style::default().fg(LED_AMBER))
            } else {
                ('░', dim)
            }
        } else {
            ('═', dim)
        };
        c.put(3 + i, 3, ch, style);
    }

    // LED and rip spinner.
    let led = if ejected_since.is_some() {
        Led::Off
    } else {
        led_state(disc.shown_phase(), ripping, since_intro)
    };
    let (glyph, color) = match led {
        Led::Off => ('○', t.dim_text),
        Led::Amber => ('●', LED_AMBER),
        Led::Green => ('●', LED_GREEN),
        Led::Red => ('●', LED_RED),
    };
    c.put(DRIVE_W - 8, 1, glyph, Style::default().fg(color));
    if ripping {
        c.put(
            DRIVE_W - 5,
            1,
            SPINNER[(frame / 3) % SPINNER.len()],
            Style::default().fg(t.accent_secondary),
        );
    }

    // The disc, clipped where it has gone behind the drive's wall.
    if let Some(x0) = disc_sprite_x(since_intro, ejected_since) {
        for (dy, row) in DISC.iter().enumerate() {
            for (dx, ch) in row.chars().enumerate() {
                let x = x0 + dx;
                if ch == '.' || x < DRIVE_W {
                    continue;
                }
                // A rainbow sheen sweeping across the disc's face.
                let color = if ch == '◉' {
                    t.dim_text
                } else if (dx + frame / 2).is_multiple_of(3) {
                    t.progress_bar
                } else {
                    t.accent_secondary
                };
                c.put(x, 2 + dy, ch, Style::default().fg(color));
            }
        }
    }
    c.into_lines()
}

/// Percent of the track being ripped, from its row.
fn current_rip_percent(disc: &DiscSession, app: &App) -> Option<u8> {
    let position = app.cd.rip.as_ref()?.position;
    disc.rows
        .iter()
        .find(|r| u32::from(r.position) == position)?
        .rip_percent()
}

/// The banner, album, artist, and the arcade-style counters.
fn draw_hud(
    f: &mut Frame,
    t: &Theme,
    disc: &DiscSession,
    app: &App,
    since_intro: usize,
    frame: usize,
    area: Rect,
) {
    let flash_on = (frame / 10).is_multiple_of(2);
    let accent = Style::default()
        .fg(t.accent_secondary)
        .add_modifier(Modifier::BOLD);
    let done = disc
        .rows
        .iter()
        .filter(|r| r.status == RowStatus::Done)
        .count();

    // The rip finished with every track it was asked for: none failed,
    // and tracks left out of it don't count against it.
    let rip_complete = app.cd.rip.is_none()
        && done > 0
        && !disc
            .rows
            .iter()
            .any(|r| matches!(r.status, RowStatus::Failed(_)));
    let banner: Span<'static> = if disc.ejected_at.is_some() {
        Span::styled(
            if rip_complete {
                "⏏ DISC EJECTED  ★ RIP COMPLETE ★"
            } else {
                "⏏ DISC EJECTED"
            },
            t.success().add_modifier(Modifier::BOLD),
        )
    } else if since_intro < INTRO_FRAMES {
        Span::styled("▶ LOADING DISC…", accent)
    } else if let Some(rip) = &app.cd.rip {
        Span::styled(
            format!(
                "◐ RIPPING {:02}/{:02} — C TO CANCEL",
                rip.current, rip.total
            ),
            accent,
        )
    } else {
        match disc.shown_phase() {
            DiscPhase::Reading => Span::styled(
                "▶ QUERYING MUSICBRAINZ…",
                if flash_on {
                    accent
                } else {
                    Style::default().fg(t.dim_text)
                },
            ),
            DiscPhase::Identified if rip_complete => {
                Span::styled("★ RIP COMPLETE ★", t.success().add_modifier(Modifier::BOLD))
            }
            DiscPhase::Identified => Span::styled(
                "★ DISC IDENTIFIED ★  PRESS I TO IMPORT",
                if flash_on {
                    accent
                } else {
                    Style::default().fg(t.header_text)
                },
            ),
            DiscPhase::Unknown { .. } => Span::styled(
                "✗ UNKNOWN DISC — R ASKS AGAIN · / SEARCHES",
                t.error().add_modifier(Modifier::BOLD),
            ),
        }
    };

    let total_ms: u64 = disc.rows.iter().filter_map(|r| r.length_ms).sum();
    let counters = Line::from(vec![
        Span::styled("TRACKS ", Style::default().fg(t.dim_text)),
        Span::styled(format!("{:02}", disc.rows.len()), accent),
        Span::styled("   TIME ", Style::default().fg(t.dim_text)),
        Span::styled(format_ms(total_ms), accent),
        Span::styled("   RIPPED ", Style::default().fg(t.dim_text)),
        Span::styled(format!("{done:02}/{:02}", disc.rows.len()), accent),
    ]);

    let album = disc.album.as_deref().unwrap_or(match disc.phase {
        DiscPhase::Reading => "…",
        _ => "Unknown album",
    });
    let artist = disc.artist.as_deref().unwrap_or("");
    // What happens to the disc after a rip: the running rip's own choice,
    // else the default the import overlay will start from.
    let dim = Style::default().fg(t.dim_text);
    let eject_line = if disc.ejected_at.is_some() {
        Line::raw("")
    } else if app.cd.rip.is_some() {
        if disc.eject_after_rip {
            Line::from(Span::styled("⏏ EJECTS WHEN DONE", accent))
        } else {
            Line::from(Span::styled("⏏ STAYS IN WHEN DONE", dim))
        }
    } else {
        Line::from(vec![
            Span::styled("⏏ AUTO-EJECT ", dim),
            if app.auto_eject_default {
                Span::styled("ON", accent)
            } else {
                Span::styled("OFF", dim)
            },
        ])
    };
    let lines = vec![
        Line::from(banner),
        eject_line,
        Line::from(Span::styled(
            album.to_owned(),
            t.header().add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::raw(artist.to_owned())),
        counters,
        Line::from(Span::styled(format!("DISC ID {}", disc.mb_disc_id), dim)),
    ];
    f.render_widget(Paragraph::new(lines), area);
}

/// The track table: number, title, length, rip status.
fn draw_disc_table(
    f: &mut Frame,
    t: &Theme,
    disc: &DiscSession,
    playing_row: Option<usize>,
    ripping: bool,
    frame: usize,
    area: Rect,
) {
    let header = Row::new(["   #", "TITLE", "TIME", "STATUS"]).style(
        Style::default()
            .fg(t.header_text)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
    );
    let rows: Vec<Row> = disc
        .rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let cursor = if i == disc.cursor { "►" } else { " " };
            let marker = if playing_row == Some(i) {
                format!("{cursor}♪")
            } else {
                format!("{cursor} ")
            };
            let bg = if i % 2 == 1 { t.alt_row_bg } else { t.main_bg };
            Row::new(vec![
                Cell::from(format!("{marker}{:02}", row.position)),
                Cell::from(row.title.clone()),
                Cell::from(row.length_ms.map(format_ms).unwrap_or_default()),
                status_cell(t, row, ripping, frame),
            ])
            .style(Style::default().bg(bg))
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Length(5),
            Constraint::Min(12),
            Constraint::Length(6),
            Constraint::Length(16),
        ],
    )
    .header(header)
    .column_spacing(1)
    .row_highlight_style(t.selected());
    let mut state = TableState::default().with_selected(Some(disc.cursor));
    f.render_stateful_widget(table, area, &mut state);
}

/// Width of the per-row rip progress bar.
const ROW_BAR_W: usize = 8;

fn status_cell(t: &Theme, row: &DiscRow, ripping: bool, frame: usize) -> Cell<'static> {
    match &row.status {
        RowStatus::Idle => Cell::from(Span::styled("·", Style::default().fg(t.dim_text))),
        RowStatus::Queued if ripping => {
            Cell::from(Span::styled("QUEUED", Style::default().fg(t.dim_text)))
        }
        RowStatus::Queued => Cell::from(""),
        RowStatus::Ripping { .. } => match row.rip_percent() {
            Some(pct) => {
                let filled = usize::from(pct) * ROW_BAR_W / 100;
                Cell::from(Line::from(vec![
                    Span::styled("▓".repeat(filled), Style::default().fg(t.progress_bar)),
                    Span::styled(
                        "░".repeat(ROW_BAR_W - filled),
                        Style::default().fg(t.progress_bg),
                    ),
                    Span::styled(
                        format!(" {pct:>2}%"),
                        Style::default()
                            .fg(t.accent_secondary)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]))
            }
            None => Cell::from(Span::styled(
                format!("{} RIPPING", SPINNER[(frame / 3) % SPINNER.len()]),
                Style::default().fg(t.accent_secondary),
            )),
        },
        RowStatus::Done => Cell::from(Span::styled(
            "★ DONE",
            t.success().add_modifier(Modifier::BOLD),
        )),
        RowStatus::Failed(_) => Cell::from(Span::styled(
            "✗ FAILED",
            t.error().add_modifier(Modifier::BOLD),
        )),
    }
}

/// `M:SS`.
fn format_ms(ms: u64) -> String {
    let secs = ms / 1000;
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// The CD view's MusicBrainz search (`/`): the artist / album fields, then
/// the hits, releases with a disc as long as this one first (`✓`).
pub(super) fn draw_disc_search(f: &mut Frame, app: &App) {
    use crate::app::{hit_label, DiscSearchPhase, SearchInputField};
    use ratatui::widgets::Clear;

    let Some(search) = app.disc_search.as_ref() else {
        return;
    };
    let t = app.theme();
    let area = f.area();
    let width = (area.width * 70 / 100)
        .clamp(44, 96)
        .min(area.width.saturating_sub(2));
    let height = match search.phase {
        DiscSearchPhase::Results => (search.hits.len() as u16 + 4).clamp(6, 18),
        _ => 7,
    }
    .min(area.height.saturating_sub(2));
    let rect = Rect::new(
        area.width.saturating_sub(width) / 2,
        area.height.saturating_sub(height) / 3,
        width,
        height,
    );
    f.render_widget(Clear, rect);
    let block = t
        .block()
        .style(t.modal())
        .border_style(Style::default().fg(t.selection_bg))
        .title(" Search MusicBrainz for this disc ");
    let inner = block.inner(rect);
    f.render_widget(block, rect);

    let dim = t.modal_dim();
    let key = Style::default()
        .fg(t.header_text)
        .add_modifier(Modifier::BOLD);
    let mut lines: Vec<Line<'static>> = Vec::new();
    match search.phase {
        DiscSearchPhase::Input => {
            for (field, label, value) in [
                (SearchInputField::Artist, "Artist", &search.artist),
                (SearchInputField::Album, "Album ", &search.album),
            ] {
                let focused = search.field == field;
                let cursor = if focused { "█" } else { "" };
                lines.push(Line::from(vec![
                    Span::styled(
                        if focused { "▶ " } else { "  " },
                        Style::default().fg(t.accent_secondary),
                    ),
                    Span::styled(format!("{label}: "), key),
                    Span::raw(format!("{value}{cursor}")),
                ]));
            }
            lines.push(match &search.error {
                Some(e) => Line::from(Span::styled(
                    format!("  ✗ {}", e.lines().next().unwrap_or_default()),
                    t.error(),
                )),
                None => Line::raw(""),
            });
            lines.push(Line::from(Span::styled(
                "  Tab: other field · Enter: search · Esc: close",
                dim,
            )));
        }
        DiscSearchPhase::Searching => {
            lines.push(Line::raw("  Searching MusicBrainz…"));
            lines.push(Line::from(Span::styled("  Esc: back to the search", dim)));
        }
        DiscSearchPhase::Loading => {
            lines.push(Line::raw("  Loading the release's track list…"));
            lines.push(Line::from(Span::styled("  Esc: back to the search", dim)));
        }
        DiscSearchPhase::Results if search.hits.is_empty() => {
            lines.push(Line::raw("  No releases found."));
            lines.push(Line::from(Span::styled("  Esc: change the search", dim)));
        }
        DiscSearchPhase::Results => {
            let visible = (inner.height as usize).saturating_sub(2).max(1);
            let scroll = search.hit_idx.saturating_sub(visible - 1);
            for (i, hit) in search.hits.iter().enumerate().skip(scroll).take(visible) {
                let mark = if search.fits(hit) { "✓ " } else { "  " };
                let text = format!("{mark}{}", hit_label(hit));
                let style = if i == search.hit_idx {
                    Style::default()
                        .bg(t.selection_bg)
                        .fg(t.selection_text)
                        .add_modifier(Modifier::BOLD)
                } else {
                    t.modal()
                };
                lines.push(Line::from(Span::styled(text, style)));
            }
            if let Some(e) = &search.error {
                lines.push(Line::from(Span::styled(
                    format!("✗ {}", e.lines().next().unwrap_or_default()),
                    t.error(),
                )));
            }
            lines.push(Line::from(Span::styled(
                format!(
                    "✓ has a {}-track disc · ↑↓ choose · Enter: use it · Esc: change the search",
                    search.toc_tracks
                ),
                dim,
            )));
        }
    }
    f.render_widget(Paragraph::new(lines).style(t.modal()), inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn led_is_dark_until_the_disc_is_in() {
        for phase in [
            DiscPhase::Reading,
            DiscPhase::Identified,
            DiscPhase::Unknown { reason: "x".into() },
        ] {
            assert_eq!(led_state(&phase, false, INTRO_FRAMES - 1), Led::Off);
        }
    }

    #[test]
    fn led_blinks_amber_while_reading_and_settles_by_phase() {
        let reading: Vec<_> = (0..16)
            .map(|i| led_state(&DiscPhase::Reading, false, INTRO_FRAMES + i))
            .collect();
        assert!(reading.contains(&Led::Amber) && reading.contains(&Led::Off));
        assert!(reading.iter().all(|l| matches!(l, Led::Amber | Led::Off)));

        assert_eq!(
            led_state(&DiscPhase::Identified, false, INTRO_FRAMES + 5),
            Led::Green
        );
        assert_eq!(
            led_state(&DiscPhase::Unknown { reason: "x".into() }, false, 999),
            Led::Red
        );
        let ripping: Vec<_> = (0..6)
            .map(|i| led_state(&DiscPhase::Identified, true, INTRO_FRAMES + i))
            .collect();
        assert!(ripping.contains(&Led::Green) && ripping.contains(&Led::Off));
    }

    #[test]
    fn disc_hovers_then_slides_monotonically_into_the_drive() {
        assert_eq!(disc_x(0), Some(DRIVE_W + 2));
        assert_eq!(disc_x(HOVER_FRAMES - 1), Some(DRIVE_W + 2));
        let xs: Vec<usize> = (HOVER_FRAMES..INTRO_FRAMES)
            .map(|t| disc_x(t).unwrap())
            .collect();
        assert!(xs.windows(2).all(|w| w[1] <= w[0]), "never moves back out");
        assert!(*xs.last().unwrap() < DRIVE_W, "ends inside the drive");
        assert_eq!(disc_x(INTRO_FRAMES), None);
    }

    #[test]
    fn an_ejected_disc_slides_back_out_and_rests_beside_the_drive() {
        let path: Vec<_> = (0..=INTRO_FRAMES)
            .map(|t| disc_sprite_x(INTRO_FRAMES, Some(t)))
            .collect();
        assert_eq!(
            path[0], None,
            "still inside the drive at the moment of eject"
        );
        let xs: Vec<usize> = path.iter().flatten().copied().collect();
        assert!(xs.windows(2).all(|w| w[1] >= w[0]), "only moves outward");
        assert_eq!(disc_sprite_x(INTRO_FRAMES, Some(500)), Some(DRIVE_W + 2));
    }

    #[test]
    fn drive_rows_are_canvas_wide() {
        // The art is hand-laid: every sprite row must be the width the
        // geometry constants claim.
        for row in DISC {
            assert_eq!(row.chars().count(), DISC_W);
        }
    }
}
