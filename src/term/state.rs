//! TermState: wraps `alacritty_terminal::Term` (VT parsing + character grid).
//!
//! The GUI owns one `TermState` per terminal tab: session worker threads push
//! raw output bytes through `TermEvent::Output`, the GUI drains them on Tick
//! and calls [`TermState::feed`]; the canvas renderer reads the grid back
//! through [`TermState::visible_cells`] / [`TermState::cursor`].
//!
//! A monotonically increasing [`TermState::version`] bumps on every feed /
//! resize / scroll, so the canvas cache knows when to redraw.

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Scroll;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor};
use iced::Size;
use std::sync::{Arc, Mutex};

use crate::term::theme::{keyword_matches, TermPalette, HAPCD_DARK};
use crate::yt::KeywordRule;

/// Default terminal font size (px): the `term_font_size` setting's
/// default and the fallback when a stored value is unusable. The GUI
/// reads the setting and passes the effective size to both the canvas
/// and the cell-size math, so grid and drawing can never drift apart.
pub const FONT_SIZE: f32 = 13.0;

/// Monospace advance width as a fraction of the font size (0.6em, the usual
/// advance of Menlo / DejaVu Sans Mono / Consolas at this size).
pub const CELL_WIDTH_RATIO: f32 = 0.6;

/// Line height as a multiple of the font size.
pub const CELL_HEIGHT_RATIO: f32 = 1.3;

// Since 0.10.0 each `TermState` carries its own [`TermPalette`]
// (see `term::theme`), starting from HAPCD_DARK — the pre-0.10.0
// hardcoded fg/bg/palette, so upgrading does not change colors.

/// Event sink for the alacritty `Term`.
///
/// `Event::PtyWrite` payloads are the terminal's replies to queries in
/// the output stream (DSR cursor position `ESC[6n` → `ESC[row;colR`,
/// device attributes, mode reports, …). A real terminal writes them
/// back to the PTY input; discarding them breaks query/response
/// protocols — on Windows, conhost (created with
/// `PSEUDOCONSOLE_INHERIT_CURSOR`) waits for the DSR cursor reply at
/// startup while holding a lock the close path needs, so a terminal
/// that never replies makes `ClosePseudoConsole` wait forever. The
/// replies are queued here in emission order; [`TermState::take_replies`]
/// drains them for forwarding to the session input. All other events
/// are ignored for now, as before — including the reply-shaped
/// `ColorRequest` / `TextAreaSizeRequest` / `ClipboardLoad`, whose
/// queries (OSC color, pixel size, OSC 52) stay unanswered; nothing
/// in the close path depends on those.
struct ReplyListener {
    replies: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl EventListener for ReplyListener {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(text) = event {
            let mut queue = self.replies.lock().unwrap_or_else(|e| e.into_inner());
            queue.push(text.into_bytes());
        }
    }
}

/// One renderable cell of the visible grid, with colors already resolved to
/// concrete RGB values (palette + OSC overrides + bold/inverse applied).
#[derive(Debug, Clone, Copy)]
pub struct RenderCell {
    /// Character to draw (`' '` for an empty cell).
    pub ch: char,
    /// Resolved foreground color.
    pub fg: iced::Color,
    /// Resolved background color.
    pub bg: iced::Color,
    /// Bold flag (rendered with a bold font weight).
    pub bold: bool,
    /// Underline flag (rendered as a 1px line under the cell).
    pub underline: bool,
    /// Leading half of a wide (CJK) character; occupies this cell and the
    /// next one. The renderer draws it once, spanning two cells.
    pub wide: bool,
    /// Trailing spacer half of a wide character; renderer skips drawing
    /// text here (background still painted).
    pub spacer: bool,
}

/// Cursor position + shape, in visible-grid coordinates (0-based).
#[derive(Debug, Clone, Copy)]
pub struct CursorInfo {
    pub col: usize,
    pub row: usize,
    pub shape: CursorShape,
}

/// VT parser + grid + redraw version counter.
pub struct TermState {
    term: Term<ReplyListener>,
    parser: Processor,
    /// PtyWrite replies queued by the listener during `feed`, drained
    /// by [`TermState::take_replies`] for forwarding to the session
    /// input. Shared with the listener inside `term`.
    replies: Arc<Mutex<Vec<Vec<u8>>>>,
    version: u64,
    cols: u16,
    rows: u16,
    /// Current color palette (0.10.0): chosen by the GUI from the
    /// light/dark terminal theme settings; OSC overrides still win
    /// over it at resolve time.
    palette: TermPalette,
    /// Keyword highlight rules (0.10.0), applied as a post-process
    /// over each visible row in `visible_cells`.
    keyword_rules: Vec<KeywordRule>,
}

impl TermState {
    /// Create a terminal with `cols` x `rows` visible cells.
    pub fn new(cols: u16, rows: u16) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let size = TermSize::new(cols as usize, rows as usize);
        let replies = Arc::new(Mutex::new(Vec::new()));
        Self {
            term: Term::new(
                Config::default(),
                &size,
                ReplyListener { replies: replies.clone() },
            ),
            parser: Processor::new(),
            replies,
            version: 0,
            cols,
            rows,
            palette: HAPCD_DARK,
            keyword_rules: Vec::new(),
        }
    }

    /// Feed raw output bytes from the PTY / SSH channel into the VT parser.
    pub fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.parser.advance(&mut self.term, bytes);
        self.version = self.version.wrapping_add(1);
    }

    /// Drain the terminal replies (`Event::PtyWrite` payloads) queued
    /// by the feeds since the last drain, in emission order. The
    /// caller forwards each payload verbatim to the session input —
    /// the same path keystrokes take — promptly after feeding, so a
    /// query in the output stream (e.g. conhost's startup DSR) is
    /// answered before anything waits on it. Replies are input to
    /// the PTY, never re-fed as output.
    pub fn take_replies(&mut self) -> Vec<Vec<u8>> {
        let mut queue = self.replies.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *queue)
    }

    /// Resize the grid to `cols` x `rows` cells.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.term.resize(TermSize::new(cols as usize, rows as usize));
        self.version = self.version.wrapping_add(1);
    }

    /// Scroll the viewport into history. Positive `delta` scrolls up (back
    /// in history, like a mouse wheel up); negative scrolls back down.
    /// Clamped by the grid; scrolling to the bottom clears the offset.
    pub fn scroll_lines(&mut self, delta: i32) {
        if delta == 0 {
            return;
        }
        self.term.scroll_display(Scroll::Delta(delta));
        self.version = self.version.wrapping_add(1);
    }

    /// Jump back to the live bottom (clears any scrollback offset).
    pub fn scroll_to_bottom(&mut self) {
        if self.term.grid().display_offset() == 0 {
            return;
        }
        self.term.scroll_display(Scroll::Bottom);
        self.version = self.version.wrapping_add(1);
    }

    /// Redraw counter: bumps on every feed / resize / scroll. The canvas
    /// cache compares it with the version it last painted.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Current palette (canvas background / cursor color read this).
    pub fn palette(&self) -> TermPalette {
        self.palette
    }

    /// Swap the color palette (theme setting / light-dark switch).
    /// Bumps the version so the canvas cache repaints even without
    /// new output; a no-op swap does not bump.
    pub fn set_palette(&mut self, palette: TermPalette) {
        if self.palette == palette {
            return;
        }
        self.palette = palette;
        self.version = self.version.wrapping_add(1);
    }

    /// Replace the keyword highlight rules. Bumps the version on a
    /// real change so already-visible text recolors immediately.
    pub fn set_keyword_rules(&mut self, rules: Vec<KeywordRule>) {
        if self.keyword_rules == rules {
            return;
        }
        self.keyword_rules = rules;
        self.version = self.version.wrapping_add(1);
    }

    /// Current terminal modes (application cursor, bracketed paste, …).
    /// Key encoding and paste wrapping read this at send time (0.9.5) so
    /// they follow the program running in the session, not a stale guess.
    pub fn mode(&self) -> alacritty_terminal::term::TermMode {
        *self.term.mode()
    }

    /// Visible grid width in cells.
    pub fn cols(&self) -> u16 {
        self.cols
    }

    /// Visible grid height in cells.
    pub fn rows(&self) -> u16 {
        self.rows
    }

    /// Whether the viewport is scrolled back into history.
    pub fn is_scrolled_back(&self) -> bool {
        self.term.grid().display_offset() > 0
    }

    /// How many lines the viewport is scrolled back into history.
    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    /// Cursor position + shape, or `None` when the cursor is hidden or the
    /// viewport is scrolled back (cursor is off-screen then).
    pub fn cursor(&self) -> Option<CursorInfo> {
        if self.is_scrolled_back() {
            return None;
        }
        let content = self.term.renderable_content();
        if content.cursor.shape == CursorShape::Hidden {
            return None;
        }
        let col = content.cursor.point.column.0;
        let row = content.cursor.point.line.0;
        if row < 0 || col >= self.cols as usize || row as usize >= self.rows as usize {
            return None;
        }
        Some(CursorInfo { col, row: row as usize, shape: content.cursor.shape })
    }

    /// The visible grid, row-major, `cols * rows` cells, colors resolved.
    /// Wide-character spacer cells carry `spacer == true` and `ch == ' '`.
    pub fn visible_cells(&self) -> Vec<RenderCell> {
        let content = self.term.renderable_content();
        let colors = content.colors;
        let mut cells = Vec::with_capacity(self.cols as usize * self.rows as usize);
        for indexed in content.display_iter {
            let cell: &Cell = indexed.cell;
            let flags = cell.flags;
            let bold = flags.contains(Flags::BOLD);
            let underline = flags.contains(Flags::ALL_UNDERLINES);
            let inverse = flags.contains(Flags::INVERSE);
            let mut fg = resolve_color(colors, &self.palette, cell.fg, bold);
            let mut bg = resolve_color(colors, &self.palette, cell.bg, false);
            if inverse {
                std::mem::swap(&mut fg, &mut bg);
            }
            cells.push(RenderCell {
                ch: cell.c,
                fg: rgb_to_iced(fg),
                bg: rgb_to_iced(bg),
                bold,
                underline,
                wide: flags.contains(Flags::WIDE_CHAR),
                spacer: flags.contains(Flags::WIDE_CHAR_SPACER),
            });
        }
        // The display iterator yields exactly cols*rows cells; pad defensively
        // so the renderer never indexes out of range if that ever changes.
        while cells.len() < self.cols as usize * self.rows as usize {
            cells.push(RenderCell {
                ch: ' ',
                fg: rgb_to_iced(self.palette.fg),
                bg: rgb_to_iced(self.palette.bg),
                bold: false,
                underline: false,
                wide: false,
                spacer: false,
            });
        }
        self.apply_keyword_rules(&mut cells);
        cells
    }

    /// Keyword highlight post-process (0.10.0): per visible row, build
    /// the row text from non-spacer cells (wide chars count once, so
    /// CJK keywords line up), find rule matches, and recolor the
    /// foreground of hit cells. Backgrounds are left untouched.
    fn apply_keyword_rules(&self, cells: &mut [RenderCell]) {
        if self.keyword_rules.is_empty() {
            return;
        }
        let cols = self.cols as usize;
        if cols == 0 {
            return;
        }
        for row in cells.chunks_mut(cols) {
            // (index within row, char) for every real character cell.
            let positions: Vec<usize> = row
                .iter()
                .enumerate()
                .filter(|(_, c)| !c.spacer)
                .map(|(i, _)| i)
                .collect();
            let line: String = positions.iter().map(|&i| row[i].ch).collect();
            let matches = keyword_matches(&line, &self.keyword_rules);
            for (pos, color) in positions.iter().zip(matches.iter()) {
                if let Some(rgb) = color {
                    row[*pos].fg = rgb_to_iced(*rgb);
                }
            }
        }
    }
}

/// Cell size (width, height) in px for a monospace font at `font_size`.
/// The renderer and the resize math share this, so grid and drawing can
/// never drift apart.
pub fn cell_size(font_size: f32) -> (f32, f32) {
    (font_size * CELL_WIDTH_RATIO, font_size * CELL_HEIGHT_RATIO)
}

/// How many whole cells fit in a pixel area at `font_size` (at least 1x1).
/// The GUI uses this to size the PTY when the canvas area changes.
pub fn cols_rows_for(area: Size, font_size: f32) -> (u16, u16) {
    let (cw, ch) = cell_size(font_size);
    let cols = (area.width / cw).floor() as u16;
    let rows = (area.height / ch).floor() as u16;
    (cols.max(1), rows.max(1))
}

/// Resolve an alacritty `Color` to concrete RGB. OSC palette overrides
/// stored in `colors` win first (unchanged from before 0.10.0);
/// otherwise the current theme `palette` supplies fg/bg/cursor and
/// ANSI 0-15, and the 256-color cube/grayscale stay standard xterm.
fn resolve_color(
    colors: &alacritty_terminal::term::color::Colors,
    palette: &TermPalette,
    color: Color,
    bold: bool,
) -> [u8; 3] {
    match color {
        Color::Spec(rgb) => [rgb.r, rgb.g, rgb.b],
        Color::Indexed(idx) => {
            if let Some(rgb) = colors[idx as usize] {
                return [rgb.r, rgb.g, rgb.b];
            }
            indexed_color(palette, idx)
        }
        Color::Named(named) => {
            // Bold + a standard color renders as its bright variant
            // (classic xterm behaviour), unless an override exists.
            let named = if bold {
                match named {
                    NamedColor::Black => NamedColor::BrightBlack,
                    NamedColor::Red => NamedColor::BrightRed,
                    NamedColor::Green => NamedColor::BrightGreen,
                    NamedColor::Yellow => NamedColor::BrightYellow,
                    NamedColor::Blue => NamedColor::BrightBlue,
                    NamedColor::Magenta => NamedColor::BrightMagenta,
                    NamedColor::Cyan => NamedColor::BrightCyan,
                    NamedColor::White => NamedColor::BrightWhite,
                    other => other,
                }
            } else {
                named
            };
            if let Some(rgb) = colors[named] {
                return [rgb.r, rgb.g, rgb.b];
            }
            named_color_default(palette, named)
        }
    }
}

/// Theme default for a named color when no OSC override was set.
fn named_color_default(palette: &TermPalette, named: NamedColor) -> [u8; 3] {
    let ansi = &palette.ansi;
    match named {
        NamedColor::Foreground => palette.fg,
        NamedColor::Background => palette.bg,
        NamedColor::Cursor => palette.cursor,
        NamedColor::Black => ansi[0],
        NamedColor::Red => ansi[1],
        NamedColor::Green => ansi[2],
        NamedColor::Yellow => ansi[3],
        NamedColor::Blue => ansi[4],
        NamedColor::Magenta => ansi[5],
        NamedColor::Cyan => ansi[6],
        NamedColor::White => ansi[7],
        NamedColor::BrightBlack => ansi[8],
        NamedColor::BrightRed => ansi[9],
        NamedColor::BrightGreen => ansi[10],
        NamedColor::BrightYellow => ansi[11],
        NamedColor::BrightBlue => ansi[12],
        NamedColor::BrightMagenta => ansi[13],
        NamedColor::BrightCyan => ansi[14],
        NamedColor::BrightWhite => ansi[15],
        // Dim variants: base color darkened.
        NamedColor::DimBlack => dim(ansi[0]),
        NamedColor::DimRed => dim(ansi[1]),
        NamedColor::DimGreen => dim(ansi[2]),
        NamedColor::DimYellow => dim(ansi[3]),
        NamedColor::DimBlue => dim(ansi[4]),
        NamedColor::DimMagenta => dim(ansi[5]),
        NamedColor::DimCyan => dim(ansi[6]),
        NamedColor::DimWhite => dim(ansi[7]),
        // Bright foreground / dim foreground: fall back to the plain ones.
        NamedColor::BrightForeground => palette.fg,
        NamedColor::DimForeground => dim(palette.fg),
    }
}

/// xterm 256-color palette entry; 0-15 come from the theme, the cube
/// (16-231) and grayscale ramp (232-255) are theme-independent.
fn indexed_color(palette: &TermPalette, idx: u8) -> [u8; 3] {
    match idx {
        0..=15 => palette.ansi[idx as usize],
        16..=231 => {
            let n = idx - 16;
            let r = (n / 36) % 6;
            let g = (n / 6) % 6;
            let b = n % 6;
            [cube_component(r), cube_component(g), cube_component(b)]
        }
        _ => {
            let v = 8 + (idx - 232) * 10;
            [v, v, v]
        }
    }
}

fn cube_component(v: u8) -> u8 {
    if v == 0 {
        0
    } else {
        55 + 40 * v
    }
}

fn dim(rgb: [u8; 3]) -> [u8; 3] {
    [rgb[0] / 2, rgb[1] / 2, rgb[2] / 2]
}

fn rgb_to_iced(rgb: [u8; 3]) -> iced::Color {
    iced::Color::from_rgb8(rgb[0], rgb[1], rgb[2])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_plain_text_lands_in_grid() {
        let mut term = TermState::new(20, 5);
        term.feed(b"ab\r\ncd");
        let cells = term.visible_cells();
        let at = |row: usize, col: usize| cells[row * 20 + col];
        assert_eq!(at(0, 0).ch, 'a');
        assert_eq!(at(0, 1).ch, 'b');
        assert_eq!(at(1, 0).ch, 'c');
        assert_eq!(at(1, 1).ch, 'd');
        assert_eq!(at(0, 2).ch, ' ');
    }

    #[test]
    fn feed_colored_text_resolves_fg() {
        let mut term = TermState::new(20, 5);
        // Red foreground (ANSI 31), then reset.
        term.feed(b"\x1b[31mR\x1b[0m");
        let cells = term.visible_cells();
        let red = cells[0];
        assert_eq!(red.ch, 'R');
        // Palette red is (205, 0, 0); bold is off so no brightening.
        assert_eq!((red.fg.r, red.fg.g, red.fg.b), (205.0 / 255.0, 0.0, 0.0));
        assert!(red.bg == iced::Color::from_rgb8(0x1e, 0x1e, 0x1e));
    }

    #[test]
    fn version_bumps_on_feed_resize_and_scroll() {
        let mut term = TermState::new(20, 5);
        assert_eq!(term.version(), 0);
        term.feed(b"x");
        assert_eq!(term.version(), 1);
        term.resize(30, 10);
        assert_eq!(term.version(), 2);
        // No-op resize must not bump.
        term.resize(30, 10);
        assert_eq!(term.version(), 2);
        term.scroll_lines(1);
        assert_eq!(term.version(), 3);
    }

    #[test]
    fn cols_rows_for_uses_same_cell_size() {
        let (cw, ch) = cell_size(FONT_SIZE);
        let (cols, rows) = cols_rows_for(Size::new(cw * 80.0, ch * 24.0), FONT_SIZE);
        assert_eq!((cols, rows), (80, 24));
        // Degenerate area still yields at least 1x1.
        assert_eq!(cols_rows_for(Size::new(1.0, 1.0), FONT_SIZE), (1, 1));
    }

    #[test]
    fn scrollback_flag_and_cursor_visibility() {
        let mut term = TermState::new(10, 2);
        // Fill more than two lines so history exists.
        term.feed(b"l1\r\nl2\r\nl3\r\n");
        assert!(!term.is_scrolled_back());
        assert!(term.cursor().is_some());
        term.scroll_lines(1);
        assert!(term.is_scrolled_back());
        // Cursor is off-screen while scrolled back.
        assert!(term.cursor().is_none());
        term.scroll_to_bottom();
        assert!(!term.is_scrolled_back());
    }

    #[test]
    fn dsr_cursor_query_produces_position_reply() {
        let mut term = TermState::new(20, 5);
        // Fresh terminal: cursor at row 1, col 1 (1-based in the reply).
        term.feed(b"\x1b[6n");
        assert_eq!(term.take_replies(), vec![b"\x1b[1;1R".to_vec()]);
        // Drained: a second take yields nothing.
        assert!(term.take_replies().is_empty());
        // After printing two chars the cursor sits at column 3.
        term.feed(b"ab\x1b[6n");
        assert_eq!(term.take_replies(), vec![b"\x1b[1;3R".to_vec()]);
    }

    #[test]
    fn device_status_and_attributes_replies() {
        let mut term = TermState::new(20, 5);
        // DSR 5 (device status) -> "terminal OK".
        term.feed(b"\x1b[5n");
        assert_eq!(term.take_replies(), vec![b"\x1b[0n".to_vec()]);
        // Primary DA -> VT102 with advanced video option (alacritty's
        // fixed reply).
        term.feed(b"\x1b[c");
        assert_eq!(term.take_replies(), vec![b"\x1b[?6c".to_vec()]);
    }

    #[test]
    fn replies_keep_emission_order() {
        let mut term = TermState::new(20, 5);
        term.feed(b"\x1b[6n\x1b[c\x1b[5n");
        assert_eq!(
            term.take_replies(),
            vec![
                b"\x1b[1;1R".to_vec(),
                b"\x1b[?6c".to_vec(),
                b"\x1b[0n".to_vec(),
            ]
        );
    }

    #[test]
    fn set_palette_recolors_visible_cells_and_bumps_version() {
        use crate::term::theme::{palette_for, theme_by_id};
        let mut term = TermState::new(20, 5);
        term.feed(b"\x1b[31mR\x1b[0m plain");
        let before = term.visible_cells();
        assert_eq!(before[0].fg, iced::Color::from_rgb8(0xcd, 0x00, 0x00));
        assert_eq!(before[2].bg, iced::Color::from_rgb8(0x1e, 0x1e, 0x1e));
        let v = term.version();
        // 换 Solarized Light：红、默认前景、背景全跟主题走。
        term.set_palette(palette_for("solarized-light", false));
        assert_eq!(term.version(), v + 1);
        let light = theme_by_id("solarized-light").unwrap().palette;
        let after = term.visible_cells();
        assert_eq!(after[0].fg, rgb_to_iced(light.ansi[1]));
        assert_eq!(after[2].fg, rgb_to_iced(light.fg));
        assert_eq!(after[2].bg, rgb_to_iced(light.bg));
        // 同一套再设一次不 bump（画布不用白重画）。
        term.set_palette(light);
        assert_eq!(term.version(), v + 1);
    }

    #[test]
    fn indexed_0_15_follow_palette_cube_stays_standard() {
        use crate::term::theme::palette_for;
        let mut term = TermState::new(20, 5);
        // 38;5;1 = 索引红（走主题），38;5;196 = 色立方红（标准 xterm）。
        term.feed(b"\x1b[38;5;1mA\x1b[38;5;196mB\x1b[0m");
        term.set_palette(palette_for("tokyo-night", true));
        let cells = term.visible_cells();
        assert_eq!(cells[0].fg, iced::Color::from_rgb8(0xf7, 0x76, 0x8e));
        assert_eq!(cells[1].fg, iced::Color::from_rgb8(255, 0, 0));
    }

    #[test]
    fn osc_override_still_wins_over_palette() {
        use crate::term::theme::palette_for;
        let mut term = TermState::new(20, 5);
        // OSC 4 把索引 1 改成纯绿，OSC 10 把默认前景改成纯蓝。
        term.feed(b"\x1b]4;1;rgb:00/ff/00\x07\x1b]10;rgb:00/00/ff\x07\x1b[31mR\x1b[0mP");
        term.set_palette(palette_for("solarized-dark", true));
        let cells = term.visible_cells();
        assert_eq!(cells[0].fg, iced::Color::from_rgb8(0, 255, 0), "OSC 4 覆盖优先于主题");
        assert_eq!(cells[1].fg, iced::Color::from_rgb8(0, 0, 255), "OSC 10 覆盖优先于主题");
    }

    #[test]
    fn keyword_rules_recolor_fg_only() {
        let mut term = TermState::new(30, 5);
        term.feed("build ERROR and 失败 done\r\nnext ERROR".as_bytes());
        let v = term.version();
        term.set_keyword_rules(vec![
            KeywordRule { keyword: "ERROR".into(), color: "#FF8800".into(), enabled: true },
            KeywordRule { keyword: "失败".into(), color: "#FF0000".into(), enabled: true },
            KeywordRule { keyword: "done".into(), color: "#00FF00".into(), enabled: false },
        ]);
        assert_eq!(term.version(), v + 1);
        let cells = term.visible_cells();
        let at = |row: usize, col: usize| cells[row * 30 + col];
        // "build ERROR..."：E 在第 6 列，整词橙、背景不动。
        assert_eq!(at(0, 6).fg, iced::Color::from_rgb8(0xff, 0x88, 0x00));
        assert_eq!(at(0, 10).fg, iced::Color::from_rgb8(0xff, 0x88, 0x00));
        assert_eq!(at(0, 6).bg, iced::Color::from_rgb8(0x1e, 0x1e, 0x1e));
        assert_eq!(at(0, 0).fg, rgb_to_iced(HAPCD_DARK.fg), "没命中的格子不变");
        // CJK 宽字：失败占 4 列（2 字 + 2 spacer），两字都红。
        // "build ERROR and " 共 16 列，失在 16、败在 18。
        assert_eq!(at(0, 16).ch, '失');
        assert_eq!(at(0, 16).fg, iced::Color::from_rgb8(0xff, 0, 0));
        assert_eq!(at(0, 18).ch, '败');
        assert_eq!(at(0, 18).fg, iced::Color::from_rgb8(0xff, 0, 0));
        // 未启用规则不生效；第二行同样命中。
        assert_eq!(at(0, 21).fg, rgb_to_iced(HAPCD_DARK.fg));
        assert_eq!(at(1, 5).fg, iced::Color::from_rgb8(0xff, 0x88, 0x00));
        // 清空规则恢复原色。
        term.set_keyword_rules(Vec::new());
        assert_eq!(term.visible_cells()[6].fg, rgb_to_iced(HAPCD_DARK.fg));
    }

    #[test]
    fn plain_text_produces_no_replies() {
        let mut term = TermState::new(20, 5);
        term.feed(b"hello\r\nworld");
        assert!(term.take_replies().is_empty());
    }
}
