//! TermState: wraps `alacritty_terminal::Term` (VT parsing + character grid).
//!
//! The GUI owns one `TermState` per terminal tab: session worker threads push
//! raw output bytes through `TermEvent::Output`, the GUI drains them on Tick
//! and calls [`TermState::feed`]; the canvas renderer reads the grid back
//! through [`TermState::visible_cells`] / [`TermState::cursor`].
//!
//! A monotonically increasing [`TermState::version`] bumps on every feed /
//! resize / scroll, so the canvas cache knows when to redraw.

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor};
use iced::Size;
use std::cell::Cell as StdCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::term::theme::{
    compile_keyword_rules, keyword_matches_compiled, CompiledKeywordRule, TermPalette, HAPCD_DARK,
};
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

/// Default line-height setting value. The pre-setting renderer always
/// used [`CELL_HEIGHT_RATIO`] (1.3, not 1.4), so the setting defaults
/// to exactly that and existing rendering is unchanged until the user
/// moves it.
pub const DEFAULT_LINE_HEIGHT: f32 = CELL_HEIGHT_RATIO;

/// Cursor blink half-period (ms): visible 530ms, hidden 530ms.
pub const CURSOR_BLINK_MS: u64 = 530;

/// Longest selection (chars) eligible for same-text highlighting;
/// longer / multi-line selections never highlight.
pub const SAME_TEXT_MAX_CHARS: usize = 128;

/// Display options from settings (0.11.3). `cursor_blink` is mirrored
/// into the blink state by [`TermState::set_display_opts`];
/// [`TermState::set_cursor_blink`] toggles it on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermDisplayOpts {
    pub line_numbers: bool,
    pub timestamps: bool,
    pub same_text_highlight: bool,
    pub cursor_blink: bool,
}

impl Default for TermDisplayOpts {
    fn default() -> Self {
        Self {
            line_numbers: false,
            timestamps: false,
            same_text_highlight: true,
            cursor_blink: false,
        }
    }
}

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
/// queries (OSC color, pixel size, OSC 52) are answered by the
/// listener below (0.10.6); clipboard reads are never answered.
/// Shared query-answer context: the listener needs the current palette
/// and cell pixel size to answer OSC color / text-area-size queries in
/// emission order with the PtyWrite replies. `TermState` refreshes it
/// whenever palette / font size / grid size changes.
#[derive(Clone, Copy)]
struct QueryContext {
    palette: TermPalette,
    cols: u16,
    rows: u16,
    cell_w: u16,
    cell_h: u16,
}

/// OSC 52 clipboard-store payloads larger than this are dropped
/// (a runaway program must not balloon the clipboard / memory).
pub const OSC52_MAX_BYTES: usize = 1024 * 1024;

struct ReplyListener {
    replies: Arc<Mutex<Vec<Vec<u8>>>>,
    /// OSC 52 clipboard-store payloads queued by the listener,
    /// drained by [`TermState::take_clipboard`] for the GUI to write
    /// to the system clipboard.
    clipboard: Arc<Mutex<Vec<String>>>,
    /// Query-answer context shared with the listener.
    query: Arc<Mutex<QueryContext>>,
}

impl EventListener for ReplyListener {
    fn send_event(&self, event: Event) {
        match event {
            Event::PtyWrite(text) => {
                let mut queue = self.replies.lock().unwrap_or_else(|e| e.into_inner());
                queue.push(text.into_bytes());
            }
            // OSC 52 write (Config osc52 = OnlyCopy, the default):
            // queue for the GUI to put on the system clipboard.
            // ClipboardLoad (read) is never answered — a program must
            // not be able to read the user's clipboard.
            Event::ClipboardStore(_, text) => {
                if text.len() <= OSC52_MAX_BYTES {
                    let mut queue =
                        self.clipboard.lock().unwrap_or_else(|e| e.into_inner());
                    queue.push(text);
                }
            }
            // OSC 4/10/11 color query: answer with the resolved color
            // (theme palette; OSC overrides already applied by the
            // grid are not visible here, matching what a fresh query
            // after a palette change should report). Index mapping:
            // 0-15 ANSI, 256 = foreground, 257 = background,
            // 258 = cursor (alacritty's NamedColor indices).
            Event::ColorRequest(index, formatter) => {
                let ctx = *self.query.lock().unwrap_or_else(|e| e.into_inner());
                let rgb = match index {
                    0..=15 => ctx.palette.ansi[index],
                    256 => ctx.palette.fg,
                    257 => ctx.palette.bg,
                    258 => ctx.palette.cursor,
                    _ => indexed_color(&ctx.palette, index.min(255) as u8),
                };
                let reply = formatter(alacritty_terminal::vte::ansi::Rgb {
                    r: rgb[0],
                    g: rgb[1],
                    b: rgb[2],
                });
                let mut queue = self.replies.lock().unwrap_or_else(|e| e.into_inner());
                queue.push(reply.into_bytes());
            }
            // CSI 14/18 t text-area pixel / cell size queries.
            Event::TextAreaSizeRequest(formatter) => {
                let ctx = *self.query.lock().unwrap_or_else(|e| e.into_inner());
                let reply = formatter(WindowSize {
                    num_lines: ctx.rows,
                    num_cols: ctx.cols,
                    cell_width: ctx.cell_w,
                    cell_height: ctx.cell_h,
                });
                let mut queue = self.replies.lock().unwrap_or_else(|e| e.into_inner());
                queue.push(reply.into_bytes());
            }
            _ => {}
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
    /// Italic flag (rendered with an italic font style).
    pub italic: bool,
    /// Strikethrough flag.
    pub strikeout: bool,
    /// Inside the current text selection (renderer inverts colors).
    pub selected: bool,
    /// Underline flag (rendered as a 1px line under the cell).
    pub underline: bool,
    /// Leading half of a wide (CJK) character; occupies this cell and the
    /// next one. The renderer draws it once, spanning two cells.
    pub wide: bool,
    /// Trailing spacer half of a wide character; renderer skips drawing
    /// text here (background still painted).
    pub spacer: bool,
    /// This cell's text run equals the current single-line selection
    /// (same-text highlight, when enabled; selected cells themselves
    /// are not marked).
    pub same_text: bool,
    /// Zero-width chars attached to this cell (combining marks, and
    /// any glyph alacritty classified width-0). Renderer draws them
    /// over the cell so width-0 icons never vanish / tofu (1.0.3).
    pub zerowidth: [char; 4],
    pub zerowidth_len: usize,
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
    /// OSC 52 clipboard-store payloads queued by the listener,
    /// drained by [`TermState::take_clipboard`] for the GUI to write
    /// to the system clipboard.
    clipboard: Arc<Mutex<Vec<String>>>,
    /// Query-answer context shared with the listener.
    query: Arc<Mutex<QueryContext>>,
    /// Effective font size (px) for cell-pixel answers; the GUI sets
    /// it from settings via [`TermState::set_font_size`].
    font_size: f32,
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
    /// Compiled form of `keyword_rules` (0.15.0): regexes compile
    /// once when rules change, never per frame.
    keyword_compiled: Vec<CompiledKeywordRule>,
    /// Scrollback cap (lines), mirrored into the alacritty config by
    /// [`TermState::set_scrollback`]. Default = alacritty's 10000.
    scrollback: usize,
    /// Line-height multiple from settings; cell height =
    /// font_size * line_height. Default [`DEFAULT_LINE_HEIGHT`].
    line_height: f32,
    /// Display options (line numbers / timestamps / same-text /
    /// cursor blink) from settings.
    display_opts: TermDisplayOpts,
    /// First-appeared wall-clock label ("HH:MM:SS", local) per
    /// absolute line index (0 = oldest retained history line).
    /// Only maintained while timestamps are enabled; pruned to the
    /// retained range. Approximation: a line is stamped when the
    /// cursor first reaches/passes it in a feed, so lines scrolled
    /// through inside one huge feed share that feed's time, and
    /// in-place redraws keep the original stamp.
    line_timestamps: HashMap<i64, String>,
    /// Highest absolute line already stamped (watermark).
    stamped_through: i64,
    /// Blink phase epoch; reset on feed / enabling blink so the
    /// cursor starts solid.
    blink_epoch: Instant,
    /// Last blink visibility reported by `blink_phase_changed`.
    last_blink_visible: StdCell<bool>,
}

impl TermState {
    /// Create a terminal with `cols` x `rows` visible cells.
    pub fn new(cols: u16, rows: u16) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let size = TermSize::new(cols as usize, rows as usize);
        let replies = Arc::new(Mutex::new(Vec::new()));
        let clipboard = Arc::new(Mutex::new(Vec::new()));
        let (cw, ch) = cell_size(FONT_SIZE);
        let query = Arc::new(Mutex::new(QueryContext {
            palette: HAPCD_DARK,
            cols,
            rows,
            cell_w: cw.round() as u16,
            cell_h: ch.round() as u16,
        }));
        // kitty_keyboard on (0.10.6): programs that ask for the kitty
        // protocol get DISAMBIGUATE_ESC_CODES mode and the encoder in
        // view.rs answers with CSI u forms; programs that never ask
        // see no change. osc52 stays OnlyCopy (write-only).
        let config = Config { kitty_keyboard: true, ..Config::default() };
        Self {
            term: Term::new(
                config,
                &size,
                ReplyListener {
                    replies: replies.clone(),
                    clipboard: clipboard.clone(),
                    query: query.clone(),
                },
            ),
            parser: Processor::new(),
            replies,
            clipboard,
            query,
            font_size: FONT_SIZE,
            version: 0,
            cols,
            rows,
            palette: HAPCD_DARK,
            keyword_rules: Vec::new(),
            keyword_compiled: Vec::new(),
            scrollback: Config::default().scrolling_history,
            line_height: DEFAULT_LINE_HEIGHT,
            display_opts: TermDisplayOpts::default(),
            line_timestamps: HashMap::new(),
            stamped_through: -1,
            blink_epoch: Instant::now(),
            last_blink_visible: StdCell::new(true),
        }
    }

    /// Feed raw output bytes from the PTY / SSH channel into the VT parser.
    pub fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let old_history = self.term.grid().history_size();
        self.parser.advance(&mut self.term, bytes);
        // Output keeps the cursor solid; blinking resumes from here.
        self.blink_epoch = Instant::now();
        self.stamp_new_lines(old_history, bytes);
        self.version = self.version.wrapping_add(1);
    }

    /// Stamp first-appeared times for absolute lines the cursor has
    /// newly reached (see `line_timestamps`). No-op unless the
    /// timestamps display option is on. A history shrink inside a
    /// feed (CSI 3J clear, RIS) renumbers every line, so the map
    /// restarts instead of pointing at the wrong lines.
    fn stamp_new_lines(&mut self, old_history: usize, bytes: &[u8]) {
        if !self.display_opts.timestamps {
            return;
        }
        let history = self.term.grid().history_size();
        if history < old_history {
            self.line_timestamps.clear();
            self.stamped_through = -1;
        } else if history == old_history
            && history > 0
            && history >= self.scrollback
        {
            // History is full: lines scrolled in during this feed
            // pushed the oldest out and every absolute index
            // shifted down. Without shifting the stamp keys the
            // watermark (hi <= stamped_through) would block all
            // future stamps and labels would point at wrong
            // lines. Newline count approximates lines scrolled.
            let dropped = bytes.iter().filter(|b| **b == b'\n').count() as i64;
            if dropped > 0 {
                self.line_timestamps = self
                    .line_timestamps
                    .drain()
                    .filter_map(|(abs, ts)| {
                        let abs = abs - dropped;
                        (abs >= 0).then_some((abs, ts))
                    })
                    .collect();
                self.stamped_through -= dropped;
            }
        }
        // Prune lines dropped from the top of a full history.
        let retained = (history + self.rows as usize) as i64;
        self.line_timestamps.retain(|abs, _| *abs >= 0 && *abs < retained);
        if self
            .mode()
            .contains(alacritty_terminal::term::TermMode::ALT_SCREEN)
        {
            return;
        }
        let cursor_row = self.term.renderable_content().cursor.point.line.0;
        if cursor_row < 0 {
            return;
        }
        let hi = history as i64 + cursor_row as i64;
        if hi <= self.stamped_through {
            return;
        }
        let now = chrono::Local::now().format("%H:%M:%S").to_string();
        for abs in (self.stamped_through + 1)..=hi {
            self.line_timestamps.entry(abs).or_insert_with(|| now.clone());
        }
        self.stamped_through = hi;
    }

    /// Set the scrollback cap (lines of history kept). Applies live
    /// via alacritty's `Term::set_options`, which resizes the
    /// (inactive, when in alt-screen) normal grid's history in
    /// place — shrinking drops the oldest lines, growing only
    /// raises the cap. Clamped to 0..=1_000_000.
    pub fn set_scrollback(&mut self, lines: usize) {
        let lines = lines.min(1_000_000);
        if lines == self.scrollback {
            return;
        }
        self.scrollback = lines;
        // Same config as `new` (kitty on, rest default) with the new
        // history cap; set_options preserves grid contents/mode.
        self.term.set_options(Config {
            scrolling_history: lines,
            kitty_keyboard: true,
            ..Config::default()
        });
        if !self
            .mode()
            .contains(alacritty_terminal::term::TermMode::ALT_SCREEN)
        {
            let retained = (self.term.grid().history_size() + self.rows as usize) as i64;
            self.line_timestamps.retain(|abs, _| *abs >= 0 && *abs < retained);
            self.stamped_through = self.stamped_through.min(retained - 1);
        }
        self.version = self.version.wrapping_add(1);
    }

    /// Current scrollback cap (lines).
    pub fn scrollback(&self) -> usize {
        self.scrollback
    }

    /// Set the line-height multiple (cell height = font * this).
    /// Non-finite / out-of-range values clamp to 0.8..=3.0 (invalid
    /// falls back to [`DEFAULT_LINE_HEIGHT`]). The GUI must re-derive
    /// rows with [`cols_rows_for_with`] and resize; this only stores
    /// the value (and refreshes pixel-size query answers).
    pub fn set_line_height(&mut self, line_height: f32) {
        let line_height = sanitize_line_height(line_height);
        if (self.line_height - line_height).abs() > f32::EPSILON {
            self.line_height = line_height;
            self.refresh_query();
            self.version = self.version.wrapping_add(1);
        }
    }

    /// Current line-height multiple.
    pub fn line_height(&self) -> f32 {
        self.line_height
    }

    /// Apply display options. Enabling timestamps starts stamping
    /// from the next feed (lines already on screen get stamped then
    /// if the cursor is at/past them); disabling drops the map.
    pub fn set_display_opts(&mut self, opts: TermDisplayOpts) {
        if self.display_opts == opts {
            return;
        }
        let blink_was = self.display_opts.cursor_blink;
        let timestamps_was = self.display_opts.timestamps;
        self.display_opts = opts;
        if !opts.timestamps {
            self.line_timestamps.clear();
            self.stamped_through = -1;
        } else if !timestamps_was {
            // Switching on: stamp existing lines now, don't wait
            // for the next output feed (0.16.12).
            self.stamp_visible_now();
        }
        if opts.cursor_blink && !blink_was {
            self.blink_epoch = Instant::now();
            self.last_blink_visible.set(true);
        }
        self.version = self.version.wrapping_add(1);
    }

    /// Current display options.
    pub fn display_opts(&self) -> TermDisplayOpts {
        self.display_opts
    }

    /// Toggle cursor blinking on its own (also reflected in
    /// [`TermState::display_opts`]).
    #[allow(dead_code)]
    pub fn set_cursor_blink(&mut self, blink: bool) {
        if self.display_opts.cursor_blink == blink {
            return;
        }
        self.display_opts.cursor_blink = blink;
        if blink {
            self.blink_epoch = Instant::now();
            self.last_blink_visible.set(true);
        }
        self.version = self.version.wrapping_add(1);
    }

    /// Whether the cursor is in its visible blink phase right now.
    /// Always true when blinking is disabled. The GUI polls this (or
    /// [`TermState::blink_phase_changed`]) on its tick to repaint.
    pub fn cursor_visible_now(&self) -> bool {
        if !self.display_opts.cursor_blink {
            return true;
        }
        (self.blink_epoch.elapsed().as_millis() as u64 / CURSOR_BLINK_MS) % 2 == 0
    }

    /// True once per blink phase flip (poll on the GUI tick; a true
    /// result means repaint). Consumes the flip.
    #[allow(dead_code)]
    pub fn blink_phase_changed(&self) -> bool {
        let now = self.cursor_visible_now();
        if now != self.last_blink_visible.get() {
            self.last_blink_visible.set(now);
            true
        } else {
            false
        }
    }

    /// Gutter parts per visible row: (line number, timestamp),
    /// each `None` when its option is off, the timestamp is
    /// unknown, or the row has no content. Line number =
    /// absolute line index + 1 (stable while scrolling);
    /// timestamp = first-appeared local "HH:MM:SS". The GUI
    /// draws one compact gutter (0.16.12): the old single
    /// "num HH:MM:SS" label in one 92px column wrapped at the
    /// space and the time fell below the fixed row height —
    /// numbers showed, the timestamp column looked black.
    pub fn gutter_parts(&self) -> Vec<(Option<String>, Option<String>)> {
        let history = self.term.grid().history_size() as i64;
        let offset = self.term.grid().display_offset() as i64;
        // Only lines with content get a number/timestamp; empty
        // viewport rows stay blank (0.16.12 restyle — numbering
        // every blank row made a huge labelled black column).
        let mut has_content = vec![false; self.rows as usize];
        for indexed in self.term.renderable_content().display_iter {
            let row = indexed.point.line.0 + offset as i32;
            if row >= 0
                && (row as usize) < has_content.len()
                && indexed.cell.c != ' '
                && indexed.cell.c != '\0'
            {
                has_content[row as usize] = true;
            }
        }
        (0..self.rows as i64)
            .map(|row| {
                if !has_content[row as usize] {
                    return (None, None);
                }
                let abs = history - offset + row;
                let num = self
                    .display_opts
                    .line_numbers
                    .then(|| (abs + 1).to_string());
                let ts = if self.display_opts.timestamps {
                    self.line_timestamps.get(&abs).cloned()
                } else {
                    None
                };
                (num, ts)
            })
            .collect()
    }

    /// Stamp every line up to the cursor with the current time
    /// (only lines not stamped yet). Called when timestamps are
    /// switched on and after a reflow resize cleared the map, so
    /// existing output shows times immediately instead of waiting
    /// for the next feed (0.16.12).
    fn stamp_visible_now(&mut self) {
        if !self.display_opts.timestamps
            || self
                .mode()
                .contains(alacritty_terminal::term::TermMode::ALT_SCREEN)
        {
            return;
        }
        let history = self.term.grid().history_size() as i64;
        let cursor_row = self.term.renderable_content().cursor.point.line.0;
        if cursor_row < 0 {
            return;
        }
        let hi = history + cursor_row as i64;
        let now = chrono::Local::now().format("%H:%M:%S").to_string();
        for abs in 0..=hi {
            self.line_timestamps
                .entry(abs)
                .or_insert_with(|| now.clone());
        }
        self.stamped_through = self.stamped_through.max(hi);
    }

    /// DECSET 2026 synchronized-output timeout: if a program opened a
    /// sync frame and then died / went quiet mid-frame, alacritty
    /// holds the frame back; once its sync deadline passes, flush it
    /// so the screen never freezes on a half frame. Called from the
    /// GUI's fast terminal drain; returns true when it flushed.
    pub fn flush_expired_sync(&mut self) -> bool {
        match self.parser.sync_timeout().sync_timeout() {
            Some(deadline) if std::time::Instant::now() >= deadline => {
                self.parser.stop_sync(&mut self.term);
                self.version = self.version.wrapping_add(1);
                true
            }
            _ => false,
        }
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

    /// Drain OSC 52 clipboard-store payloads queued since the last
    /// drain. The GUI writes the last one to the system clipboard.
    pub fn take_clipboard(&mut self) -> Vec<String> {
        let mut queue = self.clipboard.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *queue)
    }

    /// Record the effective font size so pixel-size query answers
    /// match what is actually drawn.
    pub fn set_font_size(&mut self, font_size: f32) {
        if (self.font_size - font_size).abs() > f32::EPSILON {
            self.font_size = font_size;
            self.refresh_query();
        }
    }

    fn refresh_query(&self) {
        let (cw, ch) = cell_size_with(self.font_size, self.line_height);
        let mut ctx = self.query.lock().unwrap_or_else(|e| e.into_inner());
        *ctx = QueryContext {
            palette: self.palette,
            cols: self.cols,
            rows: self.rows,
            cell_w: cw.round().max(1.0) as u16,
            cell_h: ch.round().max(1.0) as u16,
        };
    }

    /// Resize the grid to `cols` x `rows` cells.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if cols == self.cols && rows == self.rows {
            return;
        }
        if cols != self.cols {
            // Reflow renumbers absolute lines; old stamps would
            // point at the wrong lines. Restamp from the next feed.
            self.line_timestamps.clear();
            self.stamped_through = -1;
        }
        let cleared_stamps = cols != self.cols;
        // 1.0.8: a resize while parked at the live bottom must stay
        // at the bottom. Reflow (cols shrink wraps the prompt, rows
        // shrink pushes lines up) could leave the viewport showing
        // only the wrapped tail of the prompt line at the top with
        // its head in history (Windows: 'ams\HapCD>' for the full
        // PS prompt). Scrolled-back reading position is untouched.
        let was_at_bottom = self.term.grid().display_offset() == 0;
        self.cols = cols;
        self.rows = rows;
        self.term.resize(TermSize::new(cols as usize, rows as usize));
        if was_at_bottom {
            self.term.scroll_display(Scroll::Bottom);
        }
        if cleared_stamps {
            // Restamp visible lines immediately (0.16.12): a
            // resize (e.g. toggling the gutter itself) must not
            // blank the timestamp column until new output.
            self.stamp_visible_now();
        }
        self.refresh_query();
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

    /// Force the canvas to repaint from the current grid (1.0.42):
    /// window focus regain / DPI rescale on Windows can invalidate
    /// the cached GPU geometry while grid, size and version are all
    /// unchanged, leaving a blank canvas with a truncated prompt and
    /// a stray cursor. Bumping the version clears the canvas cache
    /// on the next draw; grid and scrollback are untouched.
    pub fn force_redraw(&mut self) {
        self.version = self.version.wrapping_add(1);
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
        self.refresh_query();
        self.version = self.version.wrapping_add(1);
    }

    /// Replace the keyword highlight rules. Bumps the version on a
    /// real change so already-visible text recolors immediately.
    pub fn set_keyword_rules(&mut self, rules: Vec<KeywordRule>) {
        if self.keyword_rules == rules {
            return;
        }
        self.keyword_compiled = compile_keyword_rules(&rules);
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
        if self.is_scrolled_back() || !self.cursor_visible_now() {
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

    /// Total scrollback lines currently held (for the scrollbar).
    pub fn history_size(&self) -> usize {
        self.term.grid().history_size()
    }

    /// Start a text selection at visible-grid (`col`, `row`).
    /// `kind`: 0 = simple drag, 1 = word (double click),
    /// 2 = line (triple click). Coordinates are clamped to the grid;
    /// the display offset is folded in so selecting while scrolled
    /// back selects the history text actually shown.
    pub fn selection_start(&mut self, col: usize, row: usize, kind: u8) {
        let point = self.grid_point(col, row);
        let ty = match kind {
            1 => SelectionType::Semantic,
            2 => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        self.term.selection = Some(Selection::new(ty, point, Side::Left));
        self.version = self.version.wrapping_add(1);
    }

    /// Extend the running selection to visible-grid (`col`, `row`).
    /// Sides are re-derived from drag direction (`include_all`,
    /// 1.0.43): with fixed Left/Right sides a right-to-left /
    /// bottom-to-top drag lost the anchor-end cell (alacritty
    /// trims a cell whose outer side faces the selection), so the
    /// last character never highlighted or copied. Both end cells
    /// are inclusive in either direction now.
    pub fn selection_update(&mut self, col: usize, row: usize) {
        let point = self.grid_point(col, row);
        if let Some(selection) = self.term.selection.as_mut() {
            selection.update(point, Side::Right);
            selection.include_all();
            self.version = self.version.wrapping_add(1);
        }
    }

    /// Clear any selection (plain click, typing, program output
    /// rotation is handled by alacritty itself).
    pub fn selection_clear(&mut self) {
        if self.term.selection.take().is_some() {
            self.version = self.version.wrapping_add(1);
        }
    }

    /// The selected text, if the selection covers anything.
    pub fn selection_text(&self) -> Option<String> {
        self.term.selection_to_string().filter(|t| !t.is_empty())
    }

    /// All retained lines as text, oldest first: scrollback history
    /// followed by the visible rows (0.14.0 find). Wide-char spacer
    /// cells are skipped so columns count characters, matching the
    /// find logic in `term_panel`. Trailing blanks are trimmed.
    pub fn all_lines(&self) -> Vec<String> {
        let grid = self.term.grid();
        let history = grid.history_size() as i32;
        let mut lines = Vec::with_capacity((history + self.rows as i32) as usize);
        for line in -history..self.rows as i32 {
            let row = &grid[Line(line)];
            let mut text = String::new();
            for col in 0..self.cols as usize {
                let cell = &row[Column(col)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                text.push(cell.c);
            }
            lines.push(text.trim_end().to_string());
        }
        lines
    }

    /// Scroll so absolute line `abs` (0 = oldest retained, as in
    /// [`Self::all_lines`]) is visible, preferring it near the
    /// bottom of the viewport (0.14.0 find next/prev).
    pub fn scroll_to_abs_line(&mut self, abs: usize) {
        let history = self.history_size();
        let total = history + self.rows as usize;
        if total == 0 {
            return;
        }
        let abs = abs.min(total - 1);
        // display_offset d shows abs lines [history-d, history-d+rows).
        // Smallest d that includes abs: d >= history+rows-1-abs... wait
        // abs <= history-d+rows-1  =>  d <= history+rows-1-abs, and
        // abs >= history-d  =>  d >= history-abs. Prefer the largest
        // valid d (line near bottom), clamped to [0, history].
        let target = (history + self.rows as usize - 1)
            .saturating_sub(abs)
            .min(history);
        let current = self.display_offset();
        if target != current {
            self.scroll_lines(target as i32 - current as i32);
        }
    }

    /// Select `len` characters starting at (`abs_line`, `col`) in
    /// absolute coordinates (0.14.0 find highlight). The caller
    /// scrolls the line into view first; selection itself is
    /// offset-independent.
    pub fn select_abs_range(&mut self, abs_line: usize, col: usize, len: usize) {
        if len == 0 {
            return;
        }
        let history = self.history_size() as i32;
        let line = abs_line as i32 - history;
        let start = GridPoint::new(Line(line), Column(col));
        let end = GridPoint::new(Line(line), Column(col + len - 1));
        let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
        selection.update(end, Side::Right);
        self.term.selection = Some(selection);
        self.version = self.version.wrapping_add(1);
    }

    fn grid_point(&self, col: usize, row: usize) -> GridPoint {
        let col = col.min(self.cols.saturating_sub(1) as usize);
        let row = row.min(self.rows.saturating_sub(1) as usize);
        let line = row as i32 - self.term.grid().display_offset() as i32;
        GridPoint::new(Line(line), Column(col))
    }

    /// The visible grid, row-major, `cols * rows` cells, colors resolved.
    /// Wide-character spacer cells carry `spacer == true` and `ch == ' '`.
    pub fn visible_cells(&self) -> Vec<RenderCell> {
        let content = self.term.renderable_content();
        let colors = content.colors;
        let selection = content.selection;
        let mut cells = Vec::with_capacity(self.cols as usize * self.rows as usize);
        for indexed in content.display_iter {
            let cell: &Cell = indexed.cell;
            let flags = cell.flags;
            let bold = flags.contains(Flags::BOLD);
            let underline = flags.contains(Flags::ALL_UNDERLINES);
            let inverse = flags.contains(Flags::INVERSE);
            let mut fg = resolve_color(colors, &self.palette, cell.fg, bold);
            let mut bg = resolve_color(colors, &self.palette, cell.bg, false);
            if flags.contains(Flags::DIM) {
                fg = dim(fg);
            }
            if inverse {
                std::mem::swap(&mut fg, &mut bg);
            }
            let selected = selection
                .map(|range| range.contains(indexed.point))
                .unwrap_or(false);
            cells.push(RenderCell {
                // alacritty stores '\t' in the cell it tabs from
                // (put_tab); drawing it renders .notdef tofu boxes in
                // ls column padding (Mac 2026-12-26). Control chars
                // are never printable glyphs: blank them.
                ch: if flags.contains(Flags::HIDDEN) || cell.c.is_control() {
                    ' '
                } else {
                    cell.c
                },
                fg: rgb_to_iced(fg),
                bg: rgb_to_iced(bg),
                bold,
                italic: flags.contains(Flags::ITALIC),
                strikeout: flags.contains(Flags::STRIKEOUT),
                selected,
                underline,
                wide: flags.contains(Flags::WIDE_CHAR),
                spacer: flags.contains(Flags::WIDE_CHAR_SPACER),
                same_text: false,
                zerowidth: {
                    let mut zw = ['\0'; 4];
                    if let Some(z) = cell.zerowidth() {
                        for (i, c) in z.iter().filter(|c| !c.is_control()).take(4).enumerate() {
                            zw[i] = *c;
                        }
                    }
                    zw
                },
                zerowidth_len: cell
                    .zerowidth()
                    .map_or(0, |z| z.iter().filter(|c| !c.is_control()).count().min(4)),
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
                italic: false,
                strikeout: false,
                selected: false,
                underline: false,
                wide: false,
                spacer: false,
                same_text: false,
                zerowidth: ['\0'; 4],
                zerowidth_len: 0,
            });
        }
        self.apply_keyword_rules(&mut cells);
        self.apply_same_text(&mut cells);
        cells
    }

    /// Same-text highlight post-process: when enabled and the
    /// selection is a single line of 2..=[`SAME_TEXT_MAX_CHARS`]
    /// chars, mark every other occurrence of that exact text in the
    /// visible rows (`same_text = true`; the selected cells
    /// themselves stay unmarked). Matching is per row over
    /// non-spacer cells, so wide chars match as single chars; the
    /// spacer half of a matched wide char is marked too.
    fn apply_same_text(&self, cells: &mut [RenderCell]) {
        if !self.display_opts.same_text_highlight {
            return;
        }
        let Some(selected) = self.selection_text() else {
            return;
        };
        let needle: Vec<char> = selected.chars().collect();
        if needle.len() < 2
            || needle.len() > SAME_TEXT_MAX_CHARS
            || needle.contains(&'\n')
            || needle.iter().all(|c| *c == ' ')
        {
            return;
        }
        let cols = self.cols as usize;
        if cols == 0 {
            return;
        }
        for row in cells.chunks_mut(cols) {
            let positions: Vec<usize> = row
                .iter()
                .enumerate()
                .filter(|(_, c)| !c.spacer)
                .map(|(i, _)| i)
                .collect();
            if positions.len() < needle.len() {
                continue;
            }
            let hay: Vec<char> = positions.iter().map(|&i| row[i].ch).collect();
            let mut start = 0;
            while start + needle.len() <= hay.len() {
                if hay[start..start + needle.len()] == needle[..] {
                    for &pos in &positions[start..start + needle.len()] {
                        if !row[pos].selected {
                            row[pos].same_text = true;
                            if row[pos].wide && pos + 1 < row.len() {
                                row[pos + 1].same_text = true;
                            }
                        }
                    }
                    start += needle.len();
                } else {
                    start += 1;
                }
            }
        }
    }

    /// Keyword highlight post-process (0.10.0): per visible row, build
    /// the row text from non-spacer cells (wide chars count once, so
    /// CJK keywords line up), find rule matches, and recolor the
    /// foreground of hit cells. Backgrounds are left untouched.
    fn apply_keyword_rules(&self, cells: &mut [RenderCell]) {
        if self.keyword_compiled.is_empty() {
            return;
        }
        // 全屏程序（vim/less/tmux 等 alt-screen）里不高亮（0.15.0）。
        if self.term.mode().contains(alacritty_terminal::term::TermMode::ALT_SCREEN) {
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
            let matches = keyword_matches_compiled(&line, &self.keyword_compiled);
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
    cell_size_with(font_size, DEFAULT_LINE_HEIGHT)
}

/// Cell size (width, height) in px at `font_size` with an explicit
/// line-height multiple (height = font_size * line_height; width is
/// line-height independent). Invalid line heights sanitize to
/// [`DEFAULT_LINE_HEIGHT`] / clamp 0.8..=3.0, same as
/// [`TermState::set_line_height`].
pub fn cell_size_with(font_size: f32, line_height: f32) -> (f32, f32) {
    (
        font_size * CELL_WIDTH_RATIO,
        font_size * sanitize_line_height(line_height),
    )
}

/// Sanitize a line-height setting value.
pub fn sanitize_line_height(line_height: f32) -> f32 {
    if line_height.is_finite() && line_height > 0.0 {
        line_height.clamp(0.8, 3.0)
    } else {
        DEFAULT_LINE_HEIGHT
    }
}

/// Terminal canvas inner padding (1.0.7, user: first character sat
/// flush against the left border). Rendering, mouse->cell mapping
/// and cols/rows math all share these, so the grid can never drift
/// from the drawing.
pub const TERM_PAD_X: f32 = 8.0;
pub const TERM_PAD_Y: f32 = 6.0;

/// How many whole cells fit in a pixel area at `font_size` (at least 1x1).
/// The GUI uses this to size the PTY when the canvas area changes.
#[cfg(test)]
pub fn cols_rows_for(area: Size, font_size: f32) -> (u16, u16) {
    cols_rows_for_with(area, font_size, DEFAULT_LINE_HEIGHT)
}

/// [`cols_rows_for`] with an explicit line-height multiple.
pub fn cols_rows_for_with(area: Size, font_size: f32, line_height: f32) -> (u16, u16) {
    let (cw, ch) = cell_size_with(font_size, line_height);
    let cols = ((area.width - TERM_PAD_X * 2.0).max(0.0) / cw).floor() as u16;
    let rows = ((area.height - TERM_PAD_Y * 2.0).max(0.0) / ch).floor() as u16;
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
    fn tab_cells_render_blank_not_tofu() {
        // BSD ls pads columns with tabs; alacritty stores '\t' in
        // the cell it tabs from. visible_cells must blank it (and
        // any control char) so the renderer never draws .notdef.
        let mut term = TermState::new(20, 5);
        term.feed(b"assets\tbuild.rs\r\n");
        let cells = term.visible_cells();
        assert!(cells.iter().all(|c| !c.ch.is_control()));
        let row: String = cells[..20].iter().map(|c| c.ch).collect();
        assert!(row.starts_with("assets"), "row: {row:?}");
        assert!(row.contains("build.rs"), "row: {row:?}");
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
    fn force_redraw_bumps_version_without_touching_grid() {
        // 1.0.42: focus regain on Windows invalidates the cached
        // canvas geometry while grid/size stay put; force_redraw
        // must bump the paint version and keep content + cursor.
        let mut term = TermState::new(20, 5);
        term.feed(b"PS C:\\HapCD> ");
        let v = term.version();
        term.force_redraw();
        assert_eq!(term.version(), v + 1);
        let text: String = term.visible_cells().iter().map(|c| c.ch).collect();
        assert!(text.contains("PS C:"), "grid lost: {text:?}");
        assert!(term.cursor().is_some());
    }

    #[test]
    fn resize_at_bottom_keeps_prompt_head_visible() {
        // Windows 1.0.7: full prompt, then cols+rows shrink (compose
        // pane / sidebar) wrapped it and only the tail showed.
        let mut term = TermState::new(88, 24);
        term.feed(b"PS C:\\Users\\7\\AppData\\Local\\Programs\\HapCD> ");
        term.resize(40, 16);
        term.resize(88, 24);
        let text: String = term
            .visible_cells()
            .iter()
            .map(|c| c.ch)
            .collect();
        assert!(text.contains("PS C:"), "prompt head lost: {text:?}");
        assert_eq!(term.display_offset(), 0);
    }

    #[test]
    fn cols_rows_for_uses_same_cell_size() {
        let (cw, ch) = cell_size(FONT_SIZE);
        let (cols, rows) = cols_rows_for(
            Size::new(cw * 80.0 + TERM_PAD_X * 2.0, ch * 24.0 + TERM_PAD_Y * 2.0),
            FONT_SIZE,
        );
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
            KeywordRule { keyword: "ERROR".into(), color: "#FF8800".into(), enabled: true, note: String::new(), notify: false },
            KeywordRule { keyword: "失败".into(), color: "#FF0000".into(), enabled: true, note: String::new(), notify: false },
            KeywordRule { keyword: "done".into(), color: "#00FF00".into(), enabled: false, note: String::new(), notify: false },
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
    fn keyword_rules_skipped_in_alt_screen() {
        // 全屏程序（alt-screen）里不高亮，退出后恢复。
        let mut term = TermState::new(30, 5);
        term.set_keyword_rules(vec![KeywordRule {
            keyword: "ERROR".into(),
            color: "#FF0000".into(),
            enabled: true,
            note: String::new(),
            notify: false,
        }]);
        term.feed(b"ERROR normal");
        assert_eq!(term.visible_cells()[0].fg, iced::Color::from_rgb8(0xff, 0, 0));
        term.feed(b"\x1b[?1049hERROR alt");
        let cells = term.visible_cells();
        let e = cells.iter().find(|c| c.ch == 'E').unwrap();
        assert_eq!(e.fg, rgb_to_iced(HAPCD_DARK.fg), "alt-screen 不上色");
        term.feed(b"\x1b[?1049l");
        assert_eq!(term.visible_cells()[0].fg, iced::Color::from_rgb8(0xff, 0, 0));
    }

    #[test]
    fn selection_simple_word_line_and_clear() {
        let mut term = TermState::new(30, 5);
        term.feed(b"hello world\r\nsecond line");
        term.selection_start(0, 0, 0);
        term.selection_update(4, 0);
        assert_eq!(term.selection_text().as_deref(), Some("hello"));
        assert!(term.visible_cells()[0].selected);
        assert!(!term.visible_cells()[6].selected);
        // Double-click word selection expands to the whole word.
        term.selection_start(7, 0, 1);
        assert_eq!(term.selection_text().as_deref(), Some("world"));
        // Triple-click line selection takes the line text.
        term.selection_start(1, 1, 2);
        assert_eq!(term.selection_text().as_deref(), Some("second line\n"));
        term.selection_clear();
        assert_eq!(term.selection_text(), None);
    }

    #[test]
    fn selection_reverse_drag_includes_both_end_cells() {
        // 1.0.43: right-to-left / bottom-to-top drag used to drop
        // the anchor-end character (screenshot: first `M` of the
        // banner never selected when dragging up-left).
        let mut term = TermState::new(30, 5);
        term.feed(b"hello world\r\nsecond line");
        // Same line, right -> left.
        term.selection_start(4, 0, 0);
        term.selection_update(0, 0);
        assert_eq!(term.selection_text().as_deref(), Some("hello"));
        let cells = term.visible_cells();
        assert!(cells[0].selected && cells[4].selected);
        assert!(!cells[5].selected);
        // Multi-line, bottom-right -> top-left: both end cells in.
        term.selection_start(5, 1, 0);
        term.selection_update(6, 0);
        assert_eq!(term.selection_text().as_deref(), Some("world\nsecond"));
        // Forward drag unchanged.
        term.selection_start(0, 0, 0);
        term.selection_update(4, 0);
        assert_eq!(term.selection_text().as_deref(), Some("hello"));
    }

    #[test]
    fn osc52_store_queues_clipboard_and_caps_size() {
        let mut term = TermState::new(20, 5);
        // OSC 52 write: base64("hello").
        term.feed(b"\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(term.take_clipboard(), vec!["hello".to_string()]);
        assert!(term.take_clipboard().is_empty());
        // A payload over the cap is dropped, not queued.
        let big = "A".repeat((OSC52_MAX_BYTES + 3) / 3 * 4);
        term.feed(format!("\x1b]52;c;{big}\x07").as_bytes());
        assert!(term.take_clipboard().is_empty());
    }

    #[test]
    fn osc_color_and_pixel_size_queries_are_answered() {
        let mut term = TermState::new(80, 24);
        term.feed(b"\x1b]10;?\x07");
        let replies = term.take_replies();
        assert_eq!(replies.len(), 1);
        let reply = String::from_utf8_lossy(&replies[0]).into_owned();
        assert!(reply.starts_with("\x1b]10;rgb:"), "reply: {reply:?}");
        term.feed(b"\x1b]4;1;?\x07\x1b]11;?\x07");
        let replies = term.take_replies();
        assert_eq!(replies.len(), 2, "replies: {replies:?}");
        assert!(String::from_utf8_lossy(&replies[0]).starts_with("\x1b]4;1;rgb:"));
        assert!(String::from_utf8_lossy(&replies[1]).starts_with("\x1b]11;rgb:"));
        // CSI 18 t: text area size in cells; CSI 14 t: size in pixels.
        // (CSI 16 t cell-size is not dispatched by vte/alacritty.)
        term.feed(b"\x1b[18t\x1b[14t");
        let replies = term.take_replies();
        assert_eq!(replies.len(), 2, "replies: {replies:?}");
        assert_eq!(replies[0], b"\x1b[8;24;80t".to_vec());
        let (cw, ch) = cell_size(FONT_SIZE);
        assert_eq!(
            replies[1],
            format!(
                "\x1b[4;{};{}t",
                24 * ch.round() as u16,
                80 * cw.round() as u16
            )
            .into_bytes()
        );
    }

    #[test]
    fn kitty_keyboard_push_sets_disambiguate_mode() {
        use alacritty_terminal::term::TermMode;
        let mut term = TermState::new(20, 5);
        assert!(!term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
        // Kitty progressive enhancement: push flags (1 = disambiguate).
        term.feed(b"\x1b[>1u");
        assert!(term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
        // Pop restores legacy encoding.
        term.feed(b"\x1b[<u");
        assert!(!term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
    }

    #[test]
    fn dim_italic_hidden_strikeout_flags_render() {
        let mut term = TermState::new(20, 5);
        // dim + italic + hidden + strikeout on X, plain Y after reset.
        term.feed(b"\x1b[2;3;8;9mX\x1b[0mY");
        let cells = term.visible_cells();
        assert_eq!(cells[0].ch, ' ', "hidden text must not show");
        assert!(cells[0].italic);
        assert!(cells[0].strikeout);
        assert_eq!(cells[1].ch, 'Y');
        assert!(!cells[1].italic && !cells[1].strikeout);
    }

    #[test]
    fn plain_text_produces_no_replies() {
        let mut term = TermState::new(20, 5);
        term.feed(b"hello\r\nworld");
        assert!(term.take_replies().is_empty());
    }

    #[test]
    fn scrollback_resize_applies_live() {
        let mut term = TermState::new(10, 2);
        assert_eq!(term.scrollback(), 10000);
        term.set_scrollback(3);
        assert_eq!(term.scrollback(), 3);
        for i in 0..10 {
            term.feed(format!("l{i}\r\n").as_bytes());
        }
        assert!(term.history_size() <= 3, "history {}", term.history_size());
        // Shrink further drops oldest immediately; grow raises cap.
        term.set_scrollback(1);
        assert!(term.history_size() <= 1);
        term.set_scrollback(100);
        for i in 0..10 {
            term.feed(format!("m{i}\r\n").as_bytes());
        }
        assert!(term.history_size() > 3);
        // Clamp absurd values.
        term.set_scrollback(usize::MAX);
        assert_eq!(term.scrollback(), 1_000_000);
    }

    #[test]
    fn line_height_math_preserves_default() {
        // Default rendering unchanged: 1.3 ratio, not 1.4.
        assert_eq!(DEFAULT_LINE_HEIGHT, 1.3);
        assert_eq!(cell_size(13.0), cell_size_with(13.0, DEFAULT_LINE_HEIGHT));
        assert_eq!(cell_size_with(10.0, 2.0), (6.0, 20.0));
        assert_eq!(cell_size_with(10.0, f32::NAN).1, 13.0);
        assert_eq!(
            cols_rows_for_with(
                Size::new(60.0 + TERM_PAD_X * 2.0, 200.0 + TERM_PAD_Y * 2.0),
                10.0,
                2.0
            ),
            (10, 10)
        );
        let mut term = TermState::new(20, 5);
        assert_eq!(term.line_height(), DEFAULT_LINE_HEIGHT);
        term.set_line_height(1.6);
        assert_eq!(term.line_height(), 1.6);
        term.set_line_height(-1.0);
        assert_eq!(term.line_height(), DEFAULT_LINE_HEIGHT);
    }

    #[test]
    fn gutter_parts_numbers_and_timestamps() {
        let mut term = TermState::new(10, 3);
        term.feed(b"a\r\nb\r\nc\r\nd\r\n");
        // Options off: all blank, one per row.
        assert_eq!(
            term.gutter_parts(),
            vec![(None, None), (None, None), (None, None)]
        );
        term.set_display_opts(TermDisplayOpts {
            line_numbers: true,
            timestamps: true,
            ..TermDisplayOpts::default()
        });
        term.feed(b"e");
        let parts = term.gutter_parts();
        assert_eq!(parts.len(), 3);
        // Absolute numbers increase downwards; stamped rows carry HH:MM:SS.
        let nums: Vec<i64> = parts
            .iter()
            .map(|(n, _)| n.as_ref().unwrap().parse().unwrap())
            .collect();
        assert_eq!(nums, vec![nums[0], nums[0] + 1, nums[0] + 2]);
        assert!(
            parts.iter().any(|(_, t)| t.as_ref().is_some_and(|t| t.len() == 8)),
            "{parts:?}"
        );
        // Scrolled back: numbers shift down by the offset.
        term.scroll_lines(1);
        let back = term.gutter_parts();
        let back0: i64 = back[0].0.as_ref().unwrap().parse().unwrap();
        assert_eq!(back0, nums[0] - 1);
    }

    #[test]
    fn timestamps_stamp_existing_lines_on_enable_and_resize() {
        // 0.16.12: enabling timestamps must stamp lines already
        // on screen immediately (no waiting for next output),
        // gutter_parts splits number/time for the two-column
        // render, and a reflow resize restamps instead of
        // blanking the column.
        let mut term = TermState::new(20, 4);
        term.feed(b"one\r\ntwo\r\nthree\r\n");
        term.set_display_opts(TermDisplayOpts {
            line_numbers: true,
            timestamps: true,
            ..TermDisplayOpts::default()
        });
        let parts = term.gutter_parts();
        assert_eq!(parts.len(), 4);
        for (num, ts) in &parts[..3] {
            assert!(num.is_some(), "{parts:?}");
            let ts = ts.as_ref().expect("existing line stamped on enable");
            assert_eq!(ts.len(), 8, "HH:MM:SS: {ts}");
            assert_eq!(&ts[2..3], ":");
            assert_eq!(&ts[5..6], ":");
        }
        // Resize (cols change clears stamps) restamps at once.
        term.resize(30, 4);
        let parts = term.gutter_parts();
        assert!(
            parts[..3].iter().all(|(_, ts)| ts.is_some()),
            "resize must not blank timestamps: {parts:?}"
        );
        // Scrollback lines keep their stamps when scrolled back.
        for i in 0..10 {
            term.feed(format!("line{i}\r\n").as_bytes());
        }
        term.scroll_lines(5);
        let parts = term.gutter_parts();
        assert!(
            parts.iter().any(|(_, ts)| ts.is_some()),
            "scrollback timestamps: {parts:?}"
        );
        // Empty viewport rows get neither number nor timestamp.
        let mut sparse = TermState::new(20, 6);
        sparse.set_display_opts(TermDisplayOpts {
            line_numbers: true,
            timestamps: true,
            ..TermDisplayOpts::default()
        });
        sparse.feed(b"only\r\n");
        let parts = sparse.gutter_parts();
        assert!(parts[0].0.is_some() && parts[0].1.is_some(), "{parts:?}");
        assert!(
            parts[2..].iter().all(|(n, t)| n.is_none() && t.is_none()),
            "empty rows blank: {parts:?}"
        );
        // Timestamps off: time part gone, numbers remain.
        term.set_display_opts(TermDisplayOpts {
            line_numbers: true,
            timestamps: false,
            ..TermDisplayOpts::default()
        });
        assert!(term
            .gutter_parts()
            .iter()
            .all(|(num, ts)| num.is_some() && ts.is_none()));
    }

    #[test]
    fn same_text_highlight_marks_other_occurrences() {
        let mut term = TermState::new(30, 3);
        term.feed(b"foo bar foo\r\nbaz foo qux");
        term.selection_start(0, 0, 1); // word "foo"
        assert_eq!(term.selection_text().as_deref(), Some("foo"));
        let cells = term.visible_cells();
        let at = |r: usize, c: usize| cells[r * 30 + c];
        assert!(!at(0, 0).same_text, "selected cells unmarked");
        assert!(at(0, 8).same_text && at(0, 10).same_text);
        assert!(at(1, 4).same_text && at(1, 6).same_text);
        assert!(!at(0, 4).same_text);
        // Option off: no marks.
        term.set_display_opts(TermDisplayOpts {
            same_text_highlight: false,
            ..TermDisplayOpts::default()
        });
        assert!(term.visible_cells().iter().all(|c| !c.same_text));
        // Multi-line selection never highlights.
        term.set_display_opts(TermDisplayOpts::default());
        term.selection_start(0, 0, 0);
        term.selection_update(5, 1);
        assert!(term.visible_cells().iter().all(|c| !c.same_text));
    }

    #[test]
    fn cursor_blink_gates_cursor() {
        let mut term = TermState::new(20, 5);
        term.feed(b"x");
        assert!(term.cursor_visible_now());
        assert!(term.cursor().is_some());
        term.set_cursor_blink(true);
        assert!(term.display_opts().cursor_blink);
        // Fresh epoch: solid phase first.
        assert!(term.cursor_visible_now());
        assert!(term.cursor().is_some());
        assert!(!term.blink_phase_changed());
        // Simulate elapsed phase by rewinding the epoch.
        term.blink_epoch = Instant::now() - std::time::Duration::from_millis(CURSOR_BLINK_MS + 10);
        assert!(!term.cursor_visible_now());
        assert!(term.cursor().is_none());
        assert!(term.blink_phase_changed());
        assert!(!term.blink_phase_changed(), "flip consumed once");
        term.set_cursor_blink(false);
        assert!(term.cursor_visible_now());
        assert!(term.cursor().is_some());
    }

    #[test]
    fn display_opts_defaults() {
        let d = TermDisplayOpts::default();
        assert!(!d.line_numbers && !d.timestamps && d.same_text_highlight && !d.cursor_blink);
    }
}
