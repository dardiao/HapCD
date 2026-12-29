//! Iced canvas renderer for `TermState` + keyboard mapping.
//!
//! [`TermCanvas`] is a canvas [`Program`](canvas::Program) that draws the
//! grid and, since 0.9.5, captures terminal keyboard / IME-commit events in
//! the widget tree itself (see [`TermCanvasEvent`]). That keeps keystrokes
//! off the bounded `keyboard::listen()` subscription channel, whose
//! `try_send` silently dropped keys under load. The GUI owns the
//! `TermState`, feeds it on the fast terminal drain, and calls
//! [`TermState::scroll_lines`](crate::term::state::TermState::scroll_lines)
//! from the mouse-wheel handler.
//!
//! Redraw is cached: the canvas keeps the last painted `TermState::version`
//! in its state; when `draw` sees a different version it clears the
//! [`Cache`] (forcing a repaint) and records the new version. No output
//! means no repaint, no matter how often Iced asks for a frame.
//!
//! [`key_to_bytes`] translates Iced keyboard input into the byte sequences
//! a shell expects (Enter, arrows, Ctrl-C, ...).

use std::cell::Cell;

use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::CursorShape;
use iced::font::{Style, Weight};
use iced::keyboard::{Key, Modifiers, key::Named};
use iced::mouse;
use iced::widget::canvas::{Action, Cache, Canvas, Event, Frame, Geometry, Program, Text};
use iced::{Color, Element, Font, Length, Pixels, Point, Rectangle, Size};

use crate::term::state::{DEFAULT_LINE_HEIGHT, TERM_PAD_X, TERM_PAD_Y, TermState, cell_size_with};

fn rgb_color(rgb: [u8; 3]) -> Color {
    Color::from_rgb8(rgb[0], rgb[1], rgb[2])
}

/// Resolve the terminal font for a family name from settings.
/// Empty = system monospace. `iced::Font::with_name` needs a
/// `&'static str`, so each distinct name is leaked exactly once and
/// cached (bounded by the handful of names a user ever types; the
/// alternative — matching only a built-in list — would silently
/// ignore any other installed font). Bold keeps the same family.
pub(crate) fn term_font(family: &str, bold: bool) -> Font {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static NAMES: OnceLock<Mutex<HashMap<String, &'static str>>> = OnceLock::new();
    let name = family.trim();
    let mut font = if name.is_empty() {
        Font::MONOSPACE
    } else {
        let cache = NAMES.get_or_init(|| Mutex::new(HashMap::new()));
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        let leaked = *cache
            .entry(name.to_string())
            .or_insert_with(|| &*Box::leak(name.to_string().into_boxed_str()));
        Font::with_name(leaked)
    };
    if bold {
        font.weight = Weight::Bold;
    }
    font
}

/// Embedded icon font family name (assets/fonts, loaded in
/// `run_gui` via Settings.fonts). Nerd Font PUA glyphs live here.
/// Renamed family (1.0.2): a unique name so fontdb can never match a
/// user-installed "Symbols Nerd Font Mono" (possibly an older subset
/// missing glyphs -> tofu on Mac ls --icons) instead of the embedded
/// font. The name table inside the TTF carries this same family.
pub const ICON_FONT_NAME: &str = "HapCD Symbols Nerd Font Mono";

/// Which font a cell glyph should be drawn with (0.10.6 tofu fix).
/// iced/cosmic-text fallback follows script + a platform common list
/// that contains no Nerd Font, so PUA icon glyphs (eza/ls --icons,
/// powerline, devicons) rendered as .notdef boxes even when the user
/// had a Nerd Font installed. Per-cell font choice fixes it without
/// an architecture change: PUA -> embedded Symbols Nerd Font,
/// CJK -> platform CJK families, other symbols -> platform symbol
/// families, everything else -> the configured terminal font.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlyphFont {
    Main,
    Icon,
    Cjk,
}

pub fn glyph_font(ch: char) -> GlyphFont {
    let cp = ch as u32;
    match cp {
        // ASCII + Latin-1/Latin Extended: the configured terminal
        // font always covers these.
        0x00..=0x24F => GlyphFont::Main,
        // CJK unified + extensions, kana, hangul, fullwidth forms.
        0x2E80..=0x9FFF | 0xA000..=0xAFFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F | 0xFF00..=0xFF60 | 0x20000..=0x2FA1F => GlyphFont::Cjk,
        // Everything else (1.0.3 general missing-glyph fallback):
        // all PUA planes, symbols, dingbats, emoji ranges, and any
        // other script the monospace main font lacks. The embedded
        // icon font is tried first; cosmic-text script fallback
        // still finds a platform font for glyphs it does not carry
        // (verified by the shaping regression test), so this can
        // only turn .notdef boxes into real glyphs. ls/eza icons
        // tofu'd on Mac while printf of BMP PUA worked, i.e. the
        // failing codepoints were outside the old range list.
        _ => GlyphFont::Icon,
    }
}

/// Resolve the concrete iced Font for a glyph class. `family` is the
/// configured terminal font (empty = system monospace); when the user
/// configured a Nerd Font themselves it already covers PUA, but the
/// embedded icon font is still preferred for PUA so alignment stays
/// monospace. CJK/symbol family names are platform lists tried in
/// order by cosmic-text fallback when the first is absent.
pub fn font_for(ch: char, family: &str, bold: bool, italic: bool) -> Font {
    let mut font = match glyph_font(ch) {
        GlyphFont::Main => return term_font_styled(family, bold, italic),
        GlyphFont::Icon => Font::with_name(ICON_FONT_NAME),
        GlyphFont::Cjk => {
            #[cfg(target_os = "macos")]
            { Font::with_name("PingFang SC") }
            #[cfg(target_os = "windows")]
            { Font::with_name("Microsoft YaHei") }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            { Font::with_name("Noto Sans CJK SC") }
        }
    };
    // 1.0.2 tofu regression: fallback fonts must stay Regular/Normal.
    // The embedded icon font ships only Regular; asking cosmic-text
    // for Bold/Italic in that family can fail the match and fall back
    // to a font without PUA glyphs, drawing .notdef boxes for ls/eza
    // icons (bold directory entries). CJK/symbol fallbacks likewise
    // keep their plain face; emphasis is carried by color.
    let _ = (bold, italic);
    font.weight = Weight::Normal;
    font.style = Style::Normal;
    font
}

/// `term_font` plus italic style.
pub(crate) fn term_font_styled(family: &str, bold: bool, italic: bool) -> Font {
    let mut font = term_font(family, bold);
    if italic {
        font.style = Style::Italic;
    }
    font
}

/// What the terminal canvas reports to the GUI (0.9.5).
///
/// `Key` / `Commit` are published from inside the widget tree and the
/// originating event is captured, so a keystroke never travels the bounded
/// `keyboard::listen()` subscription channel (capacity 100, `try_send`
/// drops silently) and never reaches the subscription handler a second
/// time. `Focus` is the explicit focus semantics: clicking inside the
/// canvas focuses the terminal, clicking anywhere else (while no overlay
/// is up) unfocuses it.
#[derive(Debug, Clone)]
pub enum TermCanvasEvent {
    Key {
        key: Key,
        modifiers: Modifiers,
        /// Text produced by the key press, if any (layout / dead-key /
        /// composed result). Preferred over the logical key for printable
        /// input in [`key_to_bytes`].
        text: Option<String>,
    },
    /// IME commit text. Note: iced 0.14's canvas `Program` cannot request
    /// an input method (`Action` has no such variant; only widgets that
    /// call `Shell::request_input_method` can), so whether a commit ever
    /// arrives depends on the platform IME state. When it does arrive it
    /// is forwarded verbatim instead of being dropped, and the GUI also
    /// keeps an `Ignored`-only subscription fallback for it.
    Commit(String),
    Focus(bool),
    /// Mouse press/drag/release/move inside the canvas, in cell
    /// coordinates (0-based col/row, clamped by the GUI). The GUI
    /// decides report-to-program vs local selection from the
    /// terminal mode + Shift. `clicks` is 1/2/3 for press
    /// (word/line selection), 0 otherwise.
    Mouse {
        kind: MouseKind,
        col: usize,
        row: usize,
        button: MouseButton,
        modifiers: Modifiers,
        clicks: u8,
        /// Auto-copy-on-selection setting at event time: on
        /// `Release` ending a local selection the GUI copies the
        /// selected text only when this is true.
        auto_copy: bool,
    },
    /// Middle-click press while the program is NOT mouse-reporting
    /// (or Shift is held): GUI pastes the clipboard. When reporting,
    /// the press goes out as a normal `Mouse` event instead.
    MiddlePaste,
    /// Right-click press while not mouse-reporting: GUI opens the
    /// terminal context menu at canvas-relative pixel (`x`, `y`).
    /// When reporting, a normal `Mouse` event is emitted instead.
    ContextMenu {
        x: f32,
        y: f32,
    },
    /// Wheel in alt-screen without mouse reporting (wheel-arrows
    /// setting on): ready-to-send arrow-key bytes from
    /// [`wheel_arrow_bytes`]; GUI forwards verbatim to session
    /// input. No `Wheel` event is emitted for the same scroll.
    WheelArrows(Vec<u8>),
    /// Wheel over the canvas: signed line delta (fractional for
    /// pixel wheels / trackpads) + cell position for reporting.
    Wheel {
        lines: f32,
        col: usize,
        row: usize,
        modifiers: Modifiers,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    Press,
    Drag,
    Release,
    Move,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    None,
}

/// Whether a key belongs to the application shell (⌘K / ⌘N /
/// ⌘V / ⌘T / ⌘B / ⌘1–4, with Ctrl as the command modifier off macOS) rather
/// than the terminal. The canvas must NOT capture these: they are handled
/// by the GUI's subscription path, and capturing them would starve it.
/// Every other key — including other Ctrl combinations on Windows/Linux,
/// where Ctrl is also the command modifier — is terminal input.
fn is_app_shortcut_key(
    modifiers: Modifiers,
    physical_key: iced::keyboard::key::Physical,
) -> bool {
    is_app_shortcut_key_for(modifiers, physical_key, cfg!(target_os = "macos"))
}

/// Platform-parameterised core so tests cover the macOS branch on any
/// host (0.10.8: the cfg-gated ⌘C arm made the Linux VM test assert the
/// non-macOS expectation, which then failed on the user's Mac).
fn is_app_shortcut_key_for(
    modifiers: Modifiers,
    physical_key: iced::keyboard::key::Physical,
    macos: bool,
) -> bool {
    use iced::keyboard::key::{Code, Physical};
    if !modifiers.command() || modifiers.alt() {
        return false;
    }
    // ⌘C is copy on macOS (never SIGINT there; GUI copies selection,
    // no selection = no-op); off macOS Ctrl+C must reach the shell,
    // so it is not an app shortcut. ⌘S (save note, 0.11.0) is the
    // same shape: macOS app shortcut, off macOS Ctrl+S is XOFF
    // flow control and must reach the shell.
    if macos
        && matches!(
            physical_key,
            Physical::Code(Code::KeyC | Code::KeyS | Code::KeyF | Code::KeyE)
        )
    {
        return true;
    }
    matches!(
        physical_key,
        Physical::Code(
            Code::KeyK
                | Code::KeyN
                | Code::KeyV
                | Code::KeyT
                | Code::KeyB
                | Code::Digit1
                | Code::Digit2
                | Code::Digit3
                | Code::Digit4
                | Code::Digit5
                | Code::Digit6
        )
    )
}

/// Wheel-to-arrow-keys translation for alt-screen programs without
/// mouse reporting (less/vim without `mouse=a`, …): positive
/// `delta_lines` (wheel up) yields ArrowUp, negative ArrowDown,
/// repeated `|delta_lines|` times capped at 10. Application-cursor
/// mode (DECCKM) uses the SS3 form `ESC O A/B`, otherwise CSI
/// `ESC [ A/B`. `None` when not alt-screen, when the program is
/// mouse-reporting (any MOUSE_MODE bit), or delta is 0 — the caller
/// then scrolls history / reports the wheel as usual. Note this
/// deliberately does not require ALTERNATE_SCROLL (DECSET 1007):
/// the wheel-arrows setting is the user's opt-in.
pub fn wheel_arrow_bytes(delta_lines: i32, mode: TermMode) -> Option<Vec<u8>> {
    if delta_lines == 0
        || !mode.contains(TermMode::ALT_SCREEN)
        || mode.intersects(TermMode::MOUSE_MODE)
    {
        return None;
    }
    let key: &[u8] = match (delta_lines > 0, mode.contains(TermMode::APP_CURSOR)) {
        (true, true) => b"\x1bOA",
        (true, false) => b"\x1b[A",
        (false, true) => b"\x1bOB",
        (false, false) => b"\x1b[B",
    };
    let count = delta_lines.unsigned_abs().min(10) as usize;
    let mut out = Vec::with_capacity(key.len() * count);
    for _ in 0..count {
        out.extend_from_slice(key);
    }
    Some(out)
}

/// Per-canvas display/input options from settings, passed to
/// [`term_canvas`] and mirrored onto the public `TermCanvas` fields.
#[derive(Debug, Clone, PartialEq)]
pub struct TermCanvasOpts {
    /// Alt-screen wheel sends arrow keys (see [`wheel_arrow_bytes`]).
    pub wheel_arrows: bool,
    /// Copy selection to clipboard on mouse release.
    pub auto_copy: bool,
    /// Ghost suggestion text drawn after the cursor (normal screen
    /// only); `None`/empty draws nothing.
    pub suggestion: Option<String>,
    /// Ghost text opacity, clamped 0.0..=1.0 at draw time.
    pub suggestion_opacity: f32,
    /// Line-height multiple (cell height = font_size * this).
    pub line_height: f32,
}

impl Default for TermCanvasOpts {
    fn default() -> Self {
        Self {
            wheel_arrows: true,
            // Pre-setting behaviour copied on release; keep it.
            auto_copy: true,
            suggestion: None,
            suggestion_opacity: 0.5,
            line_height: DEFAULT_LINE_HEIGHT,
        }
    }
}

/// Canvas program that paints a `TermState` grid and captures terminal
/// input events while focused.
///
/// `focused` is owned by the GUI (explicit focus state) and gates
/// keyboard/IME capture; `accept_input` is false while an overlay
/// (palette / shortcuts / any modal) is up or the terminal page is
/// not showing, in which case the canvas is inert. Mouse presses are
/// accepted even while unfocused (0.14.2) so clicking the canvas or
/// right-clicking always refocuses — gating mouse on `focused` made
/// focus loss unrecoverable by clicking.
pub struct TermCanvas<'a> {
    term: &'a TermState,
    focused: bool,
    accept_input: bool,
    /// Effective terminal font size from settings (px).
    font_size: f32,
    /// Terminal font family from settings (empty = system monospace).
    font_family: &'a str,
    /// Cursor blink phase from the GUI (true = cursor visible).
    blink_on: bool,
    /// Alt-screen wheel sends arrow keys instead of a Wheel event.
    pub wheel_arrows: bool,
    /// Selection release copies (carried on Mouse events).
    pub auto_copy: bool,
    /// Ghost suggestion text after the cursor.
    pub suggestion: Option<String>,
    /// Ghost text opacity 0.0..=1.0.
    pub suggestion_opacity: f32,
    /// Line-height multiple for cell height.
    pub line_height: f32,
}

/// Per-widget canvas state: the geometry cache + what it was painted
/// from (grid version + font size/family, so a font setting change
/// repaints even when no new output arrived).
pub struct TermCanvasState {
    cache: Cache,
    version: Cell<u64>,
    font_size_bits: Cell<u32>,
    font_family: std::cell::RefCell<String>,
    /// Last painted blink/focus state (cache invalidation).
    blink_on: Cell<bool>,
    focused: Cell<bool>,
    /// Live modifier state for mouse reporting (mouse events carry
    /// no modifiers in iced).
    modifiers: Cell<Modifiers>,
    /// Button currently held inside the canvas, if any.
    held: Cell<Option<MouseButton>>,
    /// Multi-click detection: (instant, col, row, count).
    last_click: std::cell::RefCell<Option<(std::time::Instant, usize, usize, u8)>>,
    /// Fractional wheel lines carried between events on the
    /// wheel-arrows path (trackpads emit sub-line deltas).
    wheel_remainder: Cell<f32>,
    /// Last painted line height / suggestion (cache invalidation).
    line_height_bits: Cell<u32>,
    suggestion: std::cell::RefCell<Option<String>>,
    suggestion_opacity_bits: Cell<u32>,
    /// Last painted canvas size + grid dims (cache invalidation:
    /// layout churn — sidebar/compose toggles, session switch —
    /// must repaint at the new geometry, never reuse a frame
    /// painted for another size/session).
    painted_size_bits: Cell<(u32, u32, u32, u32)>,
    painted_grid: Cell<(u16, u16)>,
}

impl Default for TermCanvasState {
    fn default() -> Self {
        Self {
            cache: Cache::new(),
            version: Cell::new(u64::MAX),
            font_size_bits: Cell::new(0),
            font_family: std::cell::RefCell::new(String::new()),
            blink_on: Cell::new(true),
            focused: Cell::new(false),
            modifiers: Cell::new(Modifiers::empty()),
            held: Cell::new(None),
            last_click: std::cell::RefCell::new(None),
            wheel_remainder: Cell::new(0.0),
            line_height_bits: Cell::new(0),
            suggestion: std::cell::RefCell::new(None),
            suggestion_opacity_bits: Cell::new(0),
            painted_size_bits: Cell::new((0, 0, 0, 0)),
            painted_grid: Cell::new((0, 0)),
        }
    }
}

impl<'a> Program<TermCanvasEvent> for TermCanvas<'a> {
    type State = TermCanvasState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<TermCanvasEvent>> {
        let cell_at = |pos: Point| -> (usize, usize) {
            let (cw, ch) = cell_size_with(self.font_size, self.line_height);
            let col = ((pos.x - bounds.x - TERM_PAD_X) / cw).floor().max(0.0) as usize;
            let row = ((pos.y - bounds.y - TERM_PAD_Y) / ch).floor().max(0.0) as usize;
            (
                col.min(self.term.cols().saturating_sub(1) as usize),
                row.min(self.term.rows().saturating_sub(1) as usize),
            )
        };
        match event {
            Event::Keyboard(iced::keyboard::Event::ModifiersChanged(m)) => {
                state.modifiers.set(*m);
                None
            }
            Event::Mouse(mouse::Event::ButtonPressed(button)) => {
                if !self.accept_input {
                    return None;
                }
                let inside = cursor.is_over(bounds);
                if !inside {
                    if self.focused && *button == mouse::Button::Left {
                        return Some(Action::publish(TermCanvasEvent::Focus(false)));
                    }
                    return None;
                }
                let pos = cursor.position()?;
                let (col, row) = cell_at(pos);
                let btn = match button {
                    mouse::Button::Left => MouseButton::Left,
                    mouse::Button::Middle => MouseButton::Middle,
                    mouse::Button::Right => MouseButton::Right,
                    _ => return None,
                };
                // Middle/right press outside mouse reporting (Shift
                // forces local handling, same rule as the GUI's
                // reporting check): paste / context menu, not a
                // Mouse event. Not marked held, so the matching
                // release is ignored.
                let reporting = self.term.mode().intersects(TermMode::MOUSE_MODE)
                    && !state.modifiers.get().shift();
                if !reporting && btn == MouseButton::Middle {
                    return Some(Action::publish(TermCanvasEvent::MiddlePaste).and_capture());
                }
                if !reporting && btn == MouseButton::Right {
                    return Some(
                        Action::publish(TermCanvasEvent::ContextMenu {
                            x: pos.x - bounds.x,
                            y: pos.y - bounds.y,
                        })
                        .and_capture(),
                    );
                }
                state.held.set(Some(btn));
                // Multi-click counting for word/line selection.
                let now = std::time::Instant::now();
                let clicks = {
                    let mut last = state.last_click.borrow_mut();
                    let count = match *last {
                        Some((t, c, r, n))
                            if now.duration_since(t)
                                < std::time::Duration::from_millis(400)
                                && c == col
                                && r == row =>
                        {
                            (n % 3) + 1
                        }
                        _ => 1,
                    };
                    *last = Some((now, col, row, count));
                    count
                };
                let mouse_ev = TermCanvasEvent::Mouse {
                    kind: MouseKind::Press,
                    col,
                    row,
                    button: btn,
                    modifiers: state.modifiers.get(),
                    clicks,
                    auto_copy: self.auto_copy,
                };
                // A press inside implies focus: the GUI sets its
                // explicit focused flag on Mouse Press / ContextMenu
                // / MiddlePaste (0.14.2), so the next keystroke lands.
                Some(Action::publish(mouse_ev).and_capture())
            }
            Event::Mouse(mouse::Event::ButtonReleased(button)) => {
                let btn = match button {
                    mouse::Button::Left => MouseButton::Left,
                    mouse::Button::Middle => MouseButton::Middle,
                    mouse::Button::Right => MouseButton::Right,
                    _ => return None,
                };
                if state.held.get() != Some(btn) {
                    return None;
                }
                state.held.set(None);
                let pos = cursor.position().unwrap_or(Point::new(bounds.x, bounds.y));
                let (col, row) = cell_at(pos);
                Some(
                    Action::publish(TermCanvasEvent::Mouse {
                        kind: MouseKind::Release,
                        col,
                        row,
                        button: btn,
                        modifiers: state.modifiers.get(),
                        clicks: 0,
                        auto_copy: self.auto_copy,
                    })
                    .and_capture(),
                )
            }
            Event::Mouse(mouse::Event::CursorMoved { position }) => {
                // Dragging may leave the canvas: keep reporting with
                // clamped coordinates so selection/reporting track to
                // the edge instead of freezing mid-drag.
                if !self.accept_input
                    || (!cursor.is_over(bounds) && state.held.get().is_none())
                    // Unfocused hover moves are not reported (mouse
                    // reporting / selection belong to the focused
                    // terminal); a held drag keeps reporting.
                    || (!self.focused && state.held.get().is_none())
                {
                    return None;
                }
                let (col, row) = cell_at(*position);
                let (kind, button) = match state.held.get() {
                    Some(btn) => (MouseKind::Drag, btn),
                    None => (MouseKind::Move, MouseButton::None),
                };
                Some(Action::publish(TermCanvasEvent::Mouse {
                    kind,
                    col,
                    row,
                    button,
                    modifiers: state.modifiers.get(),
                    clicks: 0,
                    auto_copy: self.auto_copy,
                }))
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                if !self.accept_input || !cursor.is_over(bounds) {
                    return None;
                }
                let pos = cursor.position()?;
                let (col, row) = cell_at(pos);
                let (_, ch) = cell_size_with(self.font_size, self.line_height);
                let lines = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => *y,
                    mouse::ScrollDelta::Pixels { y, .. } => *y / ch,
                };
                if lines == 0.0 {
                    return None;
                }
                // Alt-screen + no mouse reporting + setting on:
                // arrows straight to the program (fractional lines
                // accumulate; 1 arrow per whole line, cap in
                // wheel_arrow_bytes). Shift keeps the Wheel event
                // so the GUI can scroll history instead.
                if self.wheel_arrows && !state.modifiers.get().shift() {
                    let mode = self.term.mode();
                    if mode.contains(TermMode::ALT_SCREEN)
                        && !mode.intersects(TermMode::MOUSE_MODE)
                    {
                        let total = state.wheel_remainder.get() + lines;
                        let whole = total.trunc() as i32;
                        state.wheel_remainder.set(total - whole as f32);
                        return wheel_arrow_bytes(whole, mode).map(|bytes| {
                            Action::publish(TermCanvasEvent::WheelArrows(bytes))
                                .and_capture()
                        });
                    }
                }
                Some(
                    Action::publish(TermCanvasEvent::Wheel {
                        lines,
                        col,
                        row,
                        modifiers: state.modifiers.get(),
                    })
                    .and_capture(),
                )
            }
            Event::Keyboard(iced::keyboard::Event::KeyPressed {
                key,
                modifiers,
                physical_key,
                text,
                ..
            }) => {
                state.modifiers.set(*modifiers);
                if !self.focused
                    || !self.accept_input
                    || is_app_shortcut_key(*modifiers, *physical_key)
                {
                    return None;
                }
                Some(
                    Action::publish(TermCanvasEvent::Key {
                        key: key.clone(),
                        modifiers: *modifiers,
                        text: text.as_ref().map(|t| t.to_string()),
                    })
                    .and_capture(),
                )
            }
            Event::InputMethod(iced::advanced::input_method::Event::Commit(content)) => {
                if !self.focused || !self.accept_input || content.is_empty() {
                    return None;
                }
                Some(
                    Action::publish(TermCanvasEvent::Commit(content.clone()))
                        .and_capture(),
                )
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &iced::Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        // Cache invalidation: repaint only when the terminal state changed
        // since the last paint (or the widget was just created).
        if state.version.get() != self.term.version()
            || state.font_size_bits.get() != self.font_size.to_bits()
            || state.font_family.borrow().as_str() != self.font_family
            || state.blink_on.get() != self.blink_on
            || state.focused.get() != self.focused
            || state.line_height_bits.get() != self.line_height.to_bits()
            || state.suggestion.borrow().as_deref() != self.suggestion.as_deref()
            || state.suggestion_opacity_bits.get() != self.suggestion_opacity.to_bits()
            || state.painted_size_bits.get()
                != (
                    bounds.x.to_bits(),
                    bounds.y.to_bits(),
                    bounds.width.to_bits(),
                    bounds.height.to_bits(),
                )
            || state.painted_grid.get() != (self.term.cols(), self.term.rows())
        {
            state.cache.clear();
            state.version.set(self.term.version());
            state.font_size_bits.set(self.font_size.to_bits());
            state.blink_on.set(self.blink_on);
            state.focused.set(self.focused);
            state.line_height_bits.set(self.line_height.to_bits());
            state
                .suggestion_opacity_bits
                .set(self.suggestion_opacity.to_bits());
            *state.suggestion.borrow_mut() = self.suggestion.clone();
            *state.font_family.borrow_mut() = self.font_family.to_string();
            state.painted_size_bits.set((
                bounds.x.to_bits(),
                bounds.y.to_bits(),
                bounds.width.to_bits(),
                bounds.height.to_bits(),
            ));
            state
                .painted_grid
                .set((self.term.cols(), self.term.rows()));
        }
        let size = bounds.size();
        let geometry = state.cache.draw(renderer, size, |frame| {
            self.draw_frame(frame, size);
        });
        vec![geometry]
    }
}

impl<'a> TermCanvas<'a> {
    /// Paint the whole grid into one frame (called only on cache miss).
    ///
    /// 0.10.6: same-style runs are merged into one `fill_text` per run
    /// (run key = fg/bg/bold/italic/underline/strikeout/font-class),
    /// backgrounds merge into horizontal spans, selected cells invert,
    /// PUA/CJK/symbol glyphs use their fallback fonts, the cursor
    /// blinks (GUI phase) and goes hollow when unfocused, and a thin
    /// scrollbar thumb shows the scrollback position.
    fn draw_frame(&self, frame: &mut Frame, size: Size) {
        let term = self.term;
        let font_size = self.font_size;
        let (cw, ch) = cell_size_with(font_size, self.line_height);
        let cols = term.cols() as usize;
        let rows = term.rows() as usize;
        let palette = term.palette();
        let bg_color = rgb_color(palette.bg);
        let cursor_color = rgb_color(palette.cursor);

        frame.fill_rectangle(Point::ORIGIN, size, bg_color);
        let cells = term.visible_cells();

        // Effective colors per cell (selection inverts).
        let eff = |cell: &crate::term::state::RenderCell| {
            if cell.selected {
                (cell.bg, cell.fg)
            } else {
                (cell.fg, cell.bg)
            }
        };

        for row in 0..rows {
            let y = TERM_PAD_Y + row as f32 * ch;
            // Background spans.
            let mut col = 0;
            while col < cols {
                let cell = &cells[row * cols + col];
                let (_, bg) = eff(cell);
                if bg == bg_color && !cell.selected {
                    col += 1;
                    continue;
                }
                let start = col;
                while col < cols && eff(&cells[row * cols + col]).1 == bg {
                    col += 1;
                }
                frame.fill_rectangle(
                    Point::new(TERM_PAD_X + start as f32 * cw, y),
                    Size::new((col - start) as f32 * cw, ch),
                    bg,
                );
            }
            // Same-text highlight: translucent wash behind matched
            // cells (selected cells keep the inverted selection).
            let same_bg = Color { a: 0.28, ..rgb_color(palette.ansi[3]) };
            for col in 0..cols {
                if cells[row * cols + col].same_text {
                    frame.fill_rectangle(
                        Point::new(TERM_PAD_X + col as f32 * cw, y),
                        Size::new(cw, ch),
                        same_bg,
                    );
                }
            }
            // Text: one fill_text per cell, positioned on the grid.
            // Run-merging (0.10.7) set max_width = run width; Menlo's
            // advance (0.602em) exceeds cell width (0.6em), so long
            // runs wrapped inside fill_text and overlapped rows below
            // (Mac screenshot 2026-12-24). Per-cell draw can never
            // wrap or drift; the frame cache absorbs the cost.
            for col in 0..cols {
                let cell = &cells[row * cols + col];
                if ((cell.ch == ' ' || cell.ch.is_control()) && cell.zerowidth_len == 0) || cell.spacer {
                    continue;
                }
                let (fg, _) = eff(cell);
                let class = glyph_font(cell.ch);
                let cell_w = if cell.wide { cw * 2.0 } else { cw };
                let (x_off, max_w) = if class == GlyphFont::Icon {
                    (-cw * 0.25, cell_w + cw * 0.5)
                } else {
                    (0.0, cell_w * 2.0)
                };
                frame.fill_text(Text {
                    content: cell.ch.to_string(),
                    position: Point::new(TERM_PAD_X + col as f32 * cw + x_off, y),
                    max_width: max_w,
                    color: fg,
                    size: Pixels(font_size),
                    font: font_for(cell.ch, self.font_family, cell.bold, cell.italic),
                    ..Default::default()
                });
                // Zero-width attachments (1.0.3): draw over the cell
                // with the same per-glyph font routing; skip joiners
                // and variation selectors (no glyph of their own).
                for zw in &cell.zerowidth[..cell.zerowidth_len] {
                    if zw.is_control() || matches!(zw, '\u{200d}' | '\u{fe0e}' | '\u{fe0f}') {
                        continue;
                    }
                    frame.fill_text(Text {
                        content: zw.to_string(),
                        position: Point::new(TERM_PAD_X + col as f32 * cw - cw * 0.25, y),
                        max_width: cell_w + cw * 0.5,
                        color: fg,
                        size: Pixels(font_size),
                        font: font_for(*zw, self.font_family, cell.bold, cell.italic),
                        ..Default::default()
                    });
                }
            }
            // Underline / strikethrough spans.
            for (flag, y_off) in [(0u8, ch - 2.0), (1u8, ch * 0.55)] {
                let mut col = 0;
                while col < cols {
                    let cell = &cells[row * cols + col];
                    let on = if flag == 0 { cell.underline } else { cell.strikeout };
                    if !on {
                        col += 1;
                        continue;
                    }
                    let (fg, _) = eff(cell);
                    let start = col;
                    while col < cols {
                        let c = &cells[row * cols + col];
                        let on = if flag == 0 { c.underline } else { c.strikeout };
                        if !on || eff(c).0 != fg {
                            break;
                        }
                        col += 1;
                    }
                    frame.fill_rectangle(
                        Point::new(TERM_PAD_X + start as f32 * cw, y + y_off),
                        Size::new((col - start) as f32 * cw, 1.0),
                        fg,
                    );
                }
            }
        }

        // Cursor: blink phase from GUI; hollow when unfocused.
        if let Some(cursor) = term.cursor() {
            if self.focused && !self.blink_on {
                // blink off phase: draw nothing
            } else {
                let x = TERM_PAD_X + cursor.col as f32 * cw;
                let y = TERM_PAD_Y + cursor.row as f32 * ch;
                let idx = cursor.row * cols + cursor.col;
                let wide = cells.get(idx).map(|c| c.wide).unwrap_or(false);
                let w = if wide { cw * 2.0 } else { cw };
                let shape = if self.focused {
                    cursor.shape
                } else {
                    CursorShape::HollowBlock
                };
                match shape {
                    CursorShape::Block => {
                        frame.fill_rectangle(Point::new(x, y), Size::new(w, ch), cursor_color);
                        if let Some(cell) = cells.get(idx) {
                            if cell.ch != ' ' && !cell.ch.is_control() && !cell.spacer {
                                frame.fill_text(Text {
                                    content: cell.ch.to_string(),
                                    position: Point::new(x, y),
                                    max_width: w * 2.0,
                                    color: cell.bg,
                                    size: Pixels(font_size),
                                    font: font_for(
                                        cell.ch,
                                        self.font_family,
                                        cell.bold,
                                        cell.italic,
                                    ),
                                    ..Default::default()
                                });
                            }
                        }
                    }
                    CursorShape::Underline => {
                        frame.fill_rectangle(
                            Point::new(x, y + ch - 2.0),
                            Size::new(w, 2.0),
                            cursor_color,
                        );
                    }
                    CursorShape::Beam => {
                        frame.fill_rectangle(Point::new(x, y), Size::new(2.0, ch), cursor_color);
                    }
                    CursorShape::HollowBlock => {
                        frame.fill_rectangle(Point::new(x, y), Size::new(w, 1.0), cursor_color);
                        frame.fill_rectangle(
                            Point::new(x, y + ch - 1.0),
                            Size::new(w, 1.0),
                            cursor_color,
                        );
                        frame.fill_rectangle(Point::new(x, y), Size::new(1.0, ch), cursor_color);
                        frame.fill_rectangle(
                            Point::new(x + w - 1.0, y),
                            Size::new(1.0, ch),
                            cursor_color,
                        );
                    }
                    CursorShape::Hidden => {}
                }
            }
        }

        // Ghost suggestion after the cursor: normal screen only,
        // cursor visible (same blink/focus rule as the cursor
        // itself), muted color at the configured opacity, drawn
        // per char on the cell grid and clipped at the right edge.
        if let Some(ghost) = self.suggestion.as_deref().filter(|g| !g.is_empty()) {
            let normal_screen = !term.mode().contains(TermMode::ALT_SCREEN);
            if normal_screen && !(self.focused && !self.blink_on) {
                if let Some(cursor) = term.cursor() {
                    let alpha = self.suggestion_opacity.clamp(0.0, 1.0);
                    let color = Color { a: alpha, ..rgb_color(palette.ansi[8]) };
                    let mut col = cursor.col;
                    for ch_ghost in ghost.chars() {
                        if col >= cols {
                            break;
                        }
                        let wide = glyph_font(ch_ghost) == GlyphFont::Cjk;
                        frame.fill_text(Text {
                            content: ch_ghost.to_string(),
                            position: Point::new(TERM_PAD_X + col as f32 * cw, TERM_PAD_Y + cursor.row as f32 * ch),
                            max_width: cw * 2.0,
                            color,
                            size: Pixels(font_size),
                            font: font_for(ch_ghost, self.font_family, false, false),
                            ..Default::default()
                        });
                        col += if wide { 2 } else { 1 };
                    }
                }
            }
        }

        // Scrollbar thumb (visual): history + viewport proportion.
        let history = term.history_size();
        if history > 0 {
            let total = (history + rows) as f32;
            let track_h = rows as f32 * ch;
            let thumb_h = (track_h * rows as f32 / total).max(24.0);
            let offset = term.display_offset() as f32;
            let frac = 1.0 - offset / history as f32;
            let thumb_y = TERM_PAD_Y + (track_h - thumb_h) * frac;
            let thumb_color = Color { a: 0.35, ..cursor_color };
            frame.fill_rectangle(
                Point::new(size.width - 4.0, thumb_y),
                Size::new(3.0, thumb_h),
                thumb_color,
            );
        }
    }
}

/// Build the terminal canvas element for a `TermState`.
///
/// The element fills its container; the GUI sizes the PTY from the same
/// area with [`cols_rows_for`](crate::term::state::cols_rows_for), so the
/// grid and the canvas can never drift apart.
pub fn term_canvas<'a>(
    term: &'a TermState,
    focused: bool,
    accept_input: bool,
    font_size: f32,
    font_family: &'a str,
    blink_on: bool,
    opts: TermCanvasOpts,
) -> Element<'a, TermCanvasEvent> {
    Canvas::new(TermCanvas {
        term,
        focused,
        accept_input,
        font_size,
        font_family,
        blink_on,
        wheel_arrows: opts.wheel_arrows,
        auto_copy: opts.auto_copy,
        suggestion: opts.suggestion,
        suggestion_opacity: opts.suggestion_opacity,
        line_height: opts.line_height,
    })
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// Translate an Iced key press into the bytes a shell expects.
///
/// Returns `None` for keys the terminal does not consume (Cmd/Logo
/// shortcuts, unidentified keys, ...).
///
/// `mode` is the terminal's current [`TermMode`]: in application-cursor
/// mode (`APP_CURSOR`, set by vim/less/…) arrows and Home/End use the SS3
/// form the terminfo entry promises; modified keys always use the CSI
/// form with the xterm modifier parameter (1 + Shift 1 + Alt 2 + Ctrl 4),
/// including F1–F4. `text` is the text the key press produced, when the
/// platform reported it: for printable input without Ctrl/Alt it wins
/// over the logical key (shifted symbols, dead-key composition and
/// non-US layouts produce the right characters), while Ctrl/Alt combos
/// keep their control/meta encoding. Ctrl+symbol keys map to the classic
/// control bytes (Ctrl+[ = ESC, Ctrl+\ = FS, Ctrl+] = GS, Ctrl+^ = RS,
/// Ctrl+_ = US, Ctrl+? = DEL, Ctrl+@ = NUL).
pub fn key_to_bytes(
    key: &Key,
    modifiers: Modifiers,
    text: Option<&str>,
    mode: TermMode,
) -> Option<Vec<u8>> {
    // Cmd/Logo shortcuts belong to the app, not the shell.
    if modifiers.logo() {
        return None;
    }
    // Kitty keyboard protocol, first tier (DISAMBIGUATE_ESC_CODES):
    // Esc / Enter / Tab / Backspace / Space and modified character
    // keys go as CSI code;mod u so programs can tell Esc from Alt+key,
    // Ctrl+I from Tab, Shift+Enter from Enter. Only when the program
    // asked for it; unmodified printable text stays plain bytes.
    if mode.contains(TermMode::DISAMBIGUATE_ESC_CODES) {
        if let Some(bytes) = kitty_key_bytes(key, modifiers) {
            return Some(bytes);
        }
    }
    let ctrl = modifiers.control();
    let alt = modifiers.alt();
    let shift = modifiers.shift();

    // Printable text wins for plain / Shift-only input. Named keys other
    // than Space keep their sequences below even if the platform also
    // reported text for them (Enter reporting "\r", etc.).
    if !ctrl && !alt {
        if let Some(text) = text {
            let printable = !text.is_empty()
                && text.chars().all(|c| !c.is_control());
            let character_key = matches!(key, Key::Character(_) | Key::Named(Named::Space));
            if printable && character_key {
                return Some(text.as_bytes().to_vec());
            }
        }
    }

    match key {
        Key::Named(named) => {
            // CSI sequences with an xterm modifier parameter
            // (1 + Shift 1 + Alt 2 + Ctrl 4).
            let param = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
            let csi = |final_byte: &str| -> Vec<u8> {
                if param == 1 {
                    format!("\x1b[{final_byte}").into_bytes()
                } else {
                    format!("\x1b[1;{param}{final_byte}").into_bytes()
                }
            };
            let csi_tilde = |n: u8| -> Vec<u8> {
                if param == 1 {
                    format!("\x1b[{n}~").into_bytes()
                } else {
                    format!("\x1b[{n};{param}~").into_bytes()
                }
            };
            // Cursor keys: SS3 in application-cursor mode, CSI otherwise;
            // any modifier forces the CSI form with its parameter.
            let cursor_key = |final_byte: &str| -> Vec<u8> {
                if param == 1 && mode.contains(TermMode::APP_CURSOR) {
                    format!("\x1bO{final_byte}").into_bytes()
                } else {
                    csi(final_byte)
                }
            };
            // F1–F4: SS3 when unmodified, CSI 1;param when modified.
            let f1_f4 = |final_byte: &str| -> Vec<u8> {
                if param == 1 {
                    format!("\x1bO{final_byte}").into_bytes()
                } else {
                    format!("\x1b[1;{param}{final_byte}").into_bytes()
                }
            };
            match named {
                Named::Enter => Some(if ctrl {
                    b"\n".to_vec()
                } else if alt {
                    b"\x1b\r".to_vec()
                } else {
                    b"\r".to_vec()
                }),
                Named::Backspace => Some(if ctrl {
                    // 1.0.40: Ctrl+Backspace = delete word. BS (0x08)
                    // only deletes one char in ZLE/readline and echoes
                    // ^H in canonical programs. ^W (0x17) is
                    // backward-kill-word in ZLE/readline AND the tty
                    // WERASE char, so canonical-mode programs get word
                    // erase from the line discipline itself. (Kitty
                    // protocol programs still get CSI 127;5u above.)
                    vec![0x17]
                } else if alt {
                    b"\x1b\x7f".to_vec()
                } else {
                    b"\x7f".to_vec()
                }),
                Named::Tab => Some(if shift {
                    b"\x1b[Z".to_vec()
                } else {
                    b"\t".to_vec()
                }),
                Named::Escape => Some(b"\x1b".to_vec()),
                // Space arrives as Named::Space (not Character) on X11/winit —
                // without this arm every space is silently dropped.
                Named::Space => Some(if ctrl {
                    vec![0]
                } else if alt {
                    b"\x1b ".to_vec()
                } else {
                    b" ".to_vec()
                }),
                Named::ArrowUp => Some(cursor_key("A")),
                Named::ArrowDown => Some(cursor_key("B")),
                Named::ArrowRight => Some(cursor_key("C")),
                Named::ArrowLeft => Some(cursor_key("D")),
                Named::Home => Some(cursor_key("H")),
                Named::End => Some(cursor_key("F")),
                Named::Insert => Some(csi_tilde(2)),
                Named::Delete => Some(csi_tilde(3)),
                Named::PageUp => Some(csi_tilde(5)),
                Named::PageDown => Some(csi_tilde(6)),
                Named::F1 => Some(f1_f4("P")),
                Named::F2 => Some(f1_f4("Q")),
                Named::F3 => Some(f1_f4("R")),
                Named::F4 => Some(f1_f4("S")),
                Named::F5 => Some(csi_tilde(15)),
                Named::F6 => Some(csi_tilde(17)),
                Named::F7 => Some(csi_tilde(18)),
                Named::F8 => Some(csi_tilde(19)),
                Named::F9 => Some(csi_tilde(20)),
                Named::F10 => Some(csi_tilde(21)),
                Named::F11 => Some(csi_tilde(23)),
                Named::F12 => Some(csi_tilde(24)),
                Named::F13 => Some(csi_tilde(25)),
                Named::F14 => Some(csi_tilde(26)),
                Named::F15 => Some(csi_tilde(28)),
                Named::F16 => Some(csi_tilde(29)),
                Named::F17 => Some(csi_tilde(31)),
                Named::F18 => Some(csi_tilde(32)),
                Named::F19 => Some(csi_tilde(33)),
                _ => None,
            }
        }
        Key::Character(text_key) => {
            let mut chars = text_key.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                // Multi-char input (IME composition etc.): send as-is.
                return Some(text_key.as_str().as_bytes().to_vec());
            }
            // Some platforms deliver the control character itself.
            if c.is_control() {
                return Some(vec![c as u8]);
            }
            if ctrl {
                return ctrl_byte(c).map(|b| vec![b]);
            }
            let mut bytes = Vec::with_capacity(c.len_utf8() + 1);
            if alt {
                bytes.push(0x1b);
            }
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            Some(bytes)
        }
        Key::Unidentified => None,
    }
}

/// The control byte for Ctrl+`c`: letters map to 1–26, and the symbol
/// keys follow the classic ASCII control range (the byte is the symbol's
/// code with the top bits masked off). `None` for keys with no control
/// meaning.
fn ctrl_byte(c: char) -> Option<u8> {
    match c {
        ' ' | '@' => Some(0),
        'a'..='z' => Some(c as u8 - b'a' + 1),
        'A'..='Z' => Some(c as u8 - b'A' + 1),
        '[' => Some(0x1b),
        '\\' => Some(0x1c),
        ']' => Some(0x1d),
        '^' => Some(0x1e),
        '_' => Some(0x1f),
        '?' => Some(0x7f),
        // Ctrl+2..7 are the same keys as Ctrl+@ / [ / \ / ] / ^ / _ on
        // many layouts; xterm sends the control bytes for them too.
        '2' => Some(0),
        '3' => Some(0x1b),
        '4' => Some(0x1c),
        '5' => Some(0x1d),
        '6' => Some(0x1e),
        '7' => Some(0x1f),
        '8' => Some(0x7f),
        '-' => Some(0x1f),
        '/' => Some(0x1f),
        _ => None,
    }
}

/// Encode clipboard text for pasting into a terminal in `mode` (0.9.5).
///
/// When the program enabled bracketed paste (`BRACKETED_PASTE`), the text
/// is wrapped in the `ESC[200~` … `ESC[201~` markers so the shell inserts
/// it as one edit instead of executing it line by line; ESC bytes inside
/// are filtered so pasted content cannot forge the end marker or smuggle
/// control sequences, and newlines are normalised to LF. Without
/// bracketed paste the historical behaviour is kept (newlines become CR)
/// except that ESC and other C0 controls except CR/LF/TAB are filtered —
/// pasted escape sequences must never be interpreted by the program.
pub fn paste_bytes(text: &str, mode: TermMode) -> Vec<u8> {
    if mode.contains(TermMode::BRACKETED_PASTE) {
        let mut out = Vec::with_capacity(text.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    out.push(b'\n');
                }
                '\x1b' => {}
                c if c.is_control() && c != '\n' && c != '\t' => {}
                c => {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
            }
        }
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        let mut out = Vec::with_capacity(text.len());
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    out.push(b'\r');
                }
                '\n' => out.push(b'\r'),
                '\x1b' => {}
                c if c.is_control() && c != '\t' => {}
                c => {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
            }
        }
        out
    }
}


/// Kitty CSI u encoding for the disambiguation tier; `None` = fall
/// through to legacy encoding (arrows/F-keys/plain text).
fn kitty_key_bytes(key: &Key, modifiers: Modifiers) -> Option<Vec<u8>> {
    let shift = modifiers.shift();
    let alt = modifiers.alt();
    let ctrl = modifiers.control();
    let param = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
    let csi_u = |code: u32| -> Vec<u8> {
        if param == 1 {
            format!("\x1b[{code}u").into_bytes()
        } else {
            format!("\x1b[{code};{param}u").into_bytes()
        }
    };
    match key {
        Key::Named(Named::Escape) => Some(csi_u(27)),
        Key::Named(Named::Enter) if shift || alt || ctrl => Some(csi_u(13)),
        Key::Named(Named::Tab) if ctrl || alt => Some(csi_u(9)),
        Key::Named(Named::Backspace) if ctrl || alt => Some(csi_u(127)),
        Key::Named(Named::Space) if ctrl || alt => Some(csi_u(32)),
        Key::Character(text) if ctrl || alt => {
            let c = text.chars().next()?;
            if text.chars().count() != 1 {
                return None;
            }
            // Codepoint of the unshifted key (lowercase for letters).
            let code = c.to_lowercase().next().unwrap_or(c) as u32;
            Some(csi_u(code))
        }
        _ => None,
    }
}

/// Encode one mouse event for a program that enabled mouse reporting.
/// SGR (1006) when `mode` has SGR_MOUSE, else legacy X10 bytes with
/// the 223 coordinate cap. Button codes: left 0, middle 1, right 2,
/// release 3 (legacy) / final 'm' (SGR), wheel up 64 / down 65,
/// drag adds 32, motion (no button) 35+32=67 base handled by caller
/// passing button=None. Modifiers: Shift +4, Alt +8, Ctrl +16.
pub fn mouse_report_bytes(
    mode: TermMode,
    kind: MouseKind,
    button: MouseButton,
    col: usize,
    row: usize,
    modifiers: Modifiers,
) -> Option<Vec<u8>> {
    let mut code: u32 = match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
        MouseButton::None => 3,
    };
    match kind {
        MouseKind::Drag => code += 32,
        MouseKind::Move => code = 35,
        _ => {}
    }
    if modifiers.shift() {
        code += 4;
    }
    if modifiers.alt() {
        code += 8;
    }
    if modifiers.control() {
        code += 16;
    }
    let (x, y) = (col as u32 + 1, row as u32 + 1);
    if mode.contains(TermMode::SGR_MOUSE) {
        let final_byte = if kind == MouseKind::Release { 'm' } else { 'M' };
        Some(format!("\x1b[<{code};{x};{y}{final_byte}").into_bytes())
    } else {
        if x > 223 || y > 223 {
            return None;
        }
        let legacy_code = if kind == MouseKind::Release {
            (code & !0b11) | 3
        } else {
            code
        };
        Some(vec![
            0x1b,
            b'[',
            b'M',
            (32 + legacy_code) as u8,
            (32 + x) as u8,
            (32 + y) as u8,
        ])
    }
}

/// Wheel report bytes (button 64 up / 65 down), `count` events.
pub fn wheel_report_bytes(
    mode: TermMode,
    up: bool,
    col: usize,
    row: usize,
    modifiers: Modifiers,
) -> Vec<u8> {
    let mut code: u32 = if up { 64 } else { 65 };
    if modifiers.shift() {
        code += 4;
    }
    if modifiers.alt() {
        code += 8;
    }
    if modifiers.control() {
        code += 16;
    }
    let (x, y) = (col as u32 + 1, row as u32 + 1);
    if mode.contains(TermMode::SGR_MOUSE) {
        format!("\x1b[<{code};{x};{y}M").into_bytes()
    } else if x <= 223 && y <= 223 {
        vec![0x1b, b'[', b'M', (32 + code) as u8, (32 + x) as u8, (32 + y) as u8]
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::keyboard::Modifiers;

    #[test]
    fn key_enter_backspace_tab_escape() {
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Enter), Modifiers::empty(), None, TermMode::empty()),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Backspace), Modifiers::empty(), None, TermMode::empty()),
            Some(b"\x7f".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Tab), Modifiers::empty(), None, TermMode::empty()),
            Some(b"\t".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Escape), Modifiers::empty(), None, TermMode::empty()),
            Some(b"\x1b".to_vec())
        );
    }

    #[test]
    fn key_ctrl_backspace_deletes_word_and_ctrl_arrows() {
        // 1.0.40: Ctrl+Backspace -> ^W (word erase everywhere),
        // Alt+Backspace -> ESC DEL, Ctrl+arrows/Home/End/Delete
        // carry xterm modifier param 5. Local and SSH share this
        // encoder, so both surfaces get the same bytes.
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Backspace), Modifiers::CTRL, None, TermMode::empty()),
            Some(vec![0x17])
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Backspace), Modifiers::ALT, None, TermMode::empty()),
            Some(b"\x1b\x7f".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::ArrowLeft), Modifiers::CTRL, None, TermMode::empty()),
            Some(b"\x1b[1;5D".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::ArrowRight), Modifiers::CTRL, None, TermMode::empty()),
            Some(b"\x1b[1;5C".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Home), Modifiers::CTRL, None, TermMode::empty()),
            Some(b"\x1b[1;5H".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::End), Modifiers::CTRL, None, TermMode::empty()),
            Some(b"\x1b[1;5F".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Delete), Modifiers::CTRL, None, TermMode::empty()),
            Some(b"\x1b[3;5~".to_vec())
        );
    }

    #[test]
    fn key_arrows_home_end_delete_page() {
        assert_eq!(
            key_to_bytes(&Key::Named(Named::ArrowUp), Modifiers::empty(), None, TermMode::empty()),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::ArrowDown), Modifiers::empty(), None, TermMode::empty()),
            Some(b"\x1b[B".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::ArrowLeft), Modifiers::empty(), None, TermMode::empty()),
            Some(b"\x1b[D".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::ArrowRight), Modifiers::empty(), None, TermMode::empty()),
            Some(b"\x1b[C".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Home), Modifiers::empty(), None, TermMode::empty()),
            Some(b"\x1b[H".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::End), Modifiers::empty(), None, TermMode::empty()),
            Some(b"\x1b[F".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Delete), Modifiers::empty(), None, TermMode::empty()),
            Some(b"\x1b[3~".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::PageUp), Modifiers::empty(), None, TermMode::empty()),
            Some(b"\x1b[5~".to_vec())
        );
        // Shift+Up carries the xterm modifier parameter 2.
        assert_eq!(
            key_to_bytes(&Key::Named(Named::ArrowUp), Modifiers::SHIFT, None, TermMode::empty()),
            Some(b"\x1b[1;2A".to_vec())
        );
    }

    #[test]
    fn key_ctrl_letters_and_printable() {
        assert_eq!(
            key_to_bytes(&Key::Character("c".into()), Modifiers::CTRL, None, TermMode::empty()),
            Some(vec![3])
        );
        assert_eq!(
            key_to_bytes(&Key::Character("d".into()), Modifiers::CTRL, None, TermMode::empty()),
            Some(vec![4])
        );
        assert_eq!(
            key_to_bytes(&Key::Character("C".into()), Modifiers::CTRL, None, TermMode::empty()),
            Some(vec![3])
        );
        assert_eq!(
            key_to_bytes(&Key::Character("a".into()), Modifiers::empty(), None, TermMode::empty()),
            Some(b"a".to_vec())
        );
        // CJK character passes through as UTF-8.
        assert_eq!(
            key_to_bytes(&Key::Character("中".into()), Modifiers::empty(), None, TermMode::empty()),
            Some("中".as_bytes().to_vec())
        );
        // Alt+letter is ESC-prefixed.
        assert_eq!(
            key_to_bytes(&Key::Character("b".into()), Modifiers::ALT, None, TermMode::empty()),
            Some(b"\x1bb".to_vec())
        );
        // Cmd/Logo shortcuts are not terminal input.
        assert_eq!(
            key_to_bytes(&Key::Character("c".into()), Modifiers::LOGO, None, TermMode::empty()),
            None
        );
        assert_eq!(key_to_bytes(&Key::Unidentified, Modifiers::empty(), None, TermMode::empty()), None);
    }

    #[test]
    fn key_named_space_is_not_dropped() {
        // Space arrives as Named::Space on X11/winit; it must produce a space.
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Space), Modifiers::empty(), None, TermMode::empty()),
            Some(b" ".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Space), Modifiers::CTRL, None, TermMode::empty()),
            Some(vec![0])
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Space), Modifiers::ALT, None, TermMode::empty()),
            Some(b"\x1b ".to_vec())
        );
    }

    #[test]
    fn key_app_cursor_mode_uses_ss3() {
        // 0.9.5: APP_CURSOR (vim/less) -> SS3 arrows/Home/End; modified
        // keys keep CSI with the modifier parameter in both modes.
        let app = TermMode::APP_CURSOR;
        assert_eq!(
            key_to_bytes(&Key::Named(Named::ArrowUp), Modifiers::empty(), None, app),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Home), Modifiers::empty(), None, app),
            Some(b"\x1bOH".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::End), Modifiers::empty(), None, app),
            Some(b"\x1bOF".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::ArrowUp), Modifiers::CTRL, None, app),
            Some(b"\x1b[1;5A".to_vec())
        );
        // Back to normal mode: CSI again.
        assert_eq!(
            key_to_bytes(&Key::Named(Named::ArrowUp), Modifiers::empty(), None, TermMode::empty()),
            Some(b"\x1b[A".to_vec())
        );
    }

    #[test]
    fn key_f1_f4_modifiers_not_dropped() {
        assert_eq!(
            key_to_bytes(&Key::Named(Named::F1), Modifiers::empty(), None, TermMode::empty()),
            Some(b"\x1bOP".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::F1), Modifiers::SHIFT, None, TermMode::empty()),
            Some(b"\x1b[1;2P".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::F4), Modifiers::CTRL, None, TermMode::empty()),
            Some(b"\x1b[1;5S".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::F13), Modifiers::empty(), None, TermMode::empty()),
            Some(b"\x1b[25~".to_vec())
        );
    }

    #[test]
    fn key_ctrl_symbols_map_to_control_bytes() {
        // Ctrl+[ is the vim Esc substitute; the rest of the symbol row
        // must not be swallowed either.
        for (c, want) in [
            ("[", 0x1b),
            ("\\", 0x1c),
            ("]", 0x1d),
            ("^", 0x1e),
            ("_", 0x1f),
            ("?", 0x7f),
            ("@", 0),
        ] {
            assert_eq!(
                key_to_bytes(&Key::Character(c.into()), Modifiers::CTRL, None, TermMode::empty()),
                Some(vec![want]),
                "Ctrl+{c}"
            );
        }
        // 1.0.40: Ctrl+Backspace is ^W (delete word), plain stays DEL.
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Backspace), Modifiers::CTRL, None, TermMode::empty()),
            Some(vec![0x17])
        );
    }

    #[test]
    fn key_text_field_wins_for_printable() {
        // Shift+1: logical key "1", produced text "!".
        assert_eq!(
            key_to_bytes(&Key::Character("1".into()), Modifiers::SHIFT, Some("!"), TermMode::empty()),
            Some(b"!".to_vec())
        );
        // Composed / dead-key result arrives only in text.
        assert_eq!(
            key_to_bytes(&Key::Character("e".into()), Modifiers::empty(), Some("é"), TermMode::empty()),
            Some("é".as_bytes().to_vec())
        );
        // Ctrl combos ignore text (it would be the plain letter).
        assert_eq!(
            key_to_bytes(&Key::Character("c".into()), Modifiers::CTRL, Some("c"), TermMode::empty()),
            Some(vec![3])
        );
        // Named keys ignore text too (Enter may report "\r").
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Enter), Modifiers::empty(), Some("\r"), TermMode::empty()),
            Some(b"\r".to_vec())
        );
        // Control text is never forwarded as printable input.
        assert_eq!(
            key_to_bytes(&Key::Character("a".into()), Modifiers::empty(), Some("\u{1}"), TermMode::empty()),
            Some(b"a".to_vec())
        );
    }

    #[test]
    fn paste_bracketed_wraps_and_filters_esc() {
        let mode = TermMode::BRACKETED_PASTE;
        assert_eq!(
            paste_bytes("ls -la\n", mode),
            b"\x1b[200~ls -la\n\x1b[201~".to_vec()
        );
        // CRLF normalises to LF inside the markers.
        assert_eq!(
            paste_bytes("a\r\nb", mode),
            b"\x1b[200~a\nb\x1b[201~".to_vec()
        );
        // A forged end marker inside the paste loses its ESC.
        assert_eq!(
            paste_bytes("x\x1b[201~rm -rf /\n", mode),
            b"\x1b[200~x[201~rm -rf /\n\x1b[201~".to_vec()
        );
        // Tab survives, other C0 controls do not.
        assert_eq!(
            paste_bytes("a\tb\x07c", mode),
            b"\x1b[200~a\tbc\x1b[201~".to_vec()
        );
    }

    #[test]
    fn paste_plain_keeps_cr_and_filters_esc() {
        assert_eq!(paste_bytes("a\nb", TermMode::empty()), b"a\rb".to_vec());
        assert_eq!(paste_bytes("a\r\nb", TermMode::empty()), b"a\rb".to_vec());
        assert_eq!(
            paste_bytes("\x1b[31mred\x1b[0m", TermMode::empty()),
            b"[31mred[0m".to_vec()
        );
    }

    #[test]
    fn glyph_font_classes_route_pua_cjk_symbols() {
        assert_eq!(glyph_font('\u{e0b0}'), GlyphFont::Icon);
        assert_eq!(glyph_font('\u{f015}'), GlyphFont::Icon);
        assert_eq!(glyph_font('\u{f0001}'), GlyphFont::Icon);
        assert_eq!(glyph_font('中'), GlyphFont::Cjk);
        assert_eq!(glyph_font('あ'), GlyphFont::Cjk);
        assert_eq!(glyph_font('→'), GlyphFont::Icon);
        assert_eq!(glyph_font('a'), GlyphFont::Main);
        assert_eq!(glyph_font('é'), GlyphFont::Main);
        // PUA boundaries (BMP + supplementary planes).
        assert_eq!(glyph_font('\u{e000}'), GlyphFont::Icon);
        assert_eq!(glyph_font('\u{f8ff}'), GlyphFont::Icon);
        assert_eq!(glyph_font('\u{ffffd}'), GlyphFont::Icon);
        assert_eq!(glyph_font('\u{10fffd}'), GlyphFont::Icon);
        // General fallback: symbols/emoji/other scripts -> icon font
        // first (cosmic fallback covers glyphs it lacks).
        assert_eq!(glyph_font('\u{26a1}'), GlyphFont::Icon);
        assert_eq!(glyph_font('\u{1f4c1}'), GlyphFont::Icon);
        assert_eq!(glyph_font('\u{2500}'), GlyphFont::Icon);
    }

    #[test]
    fn embedded_icon_font_shapes_pua_and_symbols() {
        // Shaping-level regression (1.0.3): load the embedded font
        // the way iced does (fontdb Binary source) and shape BMP +
        // supplementary PUA and a symbol with the icon family;
        // every glyph must resolve to the embedded face, id != 0.
        use cosmic_text::{Attrs, Buffer, Family, FontSystem, Metrics, Shaping};
        let bytes: &[u8] =
            include_bytes!("../../assets/fonts/SymbolsNerdFontMono-Regular.ttf");
        let mut fs = FontSystem::new_with_fonts([cosmic_text::fontdb::Source::Binary(
            std::sync::Arc::new(bytes),
        )]);
        let embedded = fs
            .db()
            .faces()
            .find(|f| f.families.iter().any(|(n, _)| n == ICON_FONT_NAME))
            .map(|f| f.id)
            .expect("embedded icon font face must register under ICON_FONT_NAME");
        let mut buf = Buffer::new(&mut fs, Metrics::new(14.0, 20.0));
        buf.set_text(
            &mut fs,
            "\u{f07b}\u{f15b}\u{e7a8}\u{f024b}\u{f0001}\u{26a1}",
            &Attrs::new().family(Family::Name(ICON_FONT_NAME)),
            Shaping::Advanced,
            None,
        );
        buf.shape_until_scroll(&mut fs, false);
        let glyphs: Vec<_> = buf
            .layout_runs()
            .flat_map(|r| r.glyphs.iter().map(|g| (g.glyph_id, g.font_id)).collect::<Vec<_>>())
            .collect();
        assert_eq!(glyphs.len(), 6, "one glyph per icon char: {glyphs:?}");
        for (gid, fid) in glyphs {
            assert_ne!(gid, 0, ".notdef glyph shaped");
            assert_eq!(fid, embedded, "glyph must come from embedded font");
        }
    }

    #[test]
    fn icon_font_stays_regular_and_embedded_bytes_present() {
        // Bold/italic cells must not push the Regular-only embedded
        // icon font out of the match (tofu regression, 1.0.2).
        let f = font_for('\u{f07b}', "Menlo", true, true);
        assert_eq!(f.weight, Weight::Normal);
        assert_eq!(f.style, Style::Normal);
        // Embedded font bytes are in the binary and carry the unique
        // renamed family (UTF-16BE in the name table).
        let bytes: &[u8] =
            include_bytes!("../../assets/fonts/SymbolsNerdFontMono-Regular.ttf");
        assert!(bytes.len() > 2_000_000, "icon font truncated: {}", bytes.len());
        assert_eq!(&bytes[0..4], &[0, 1, 0, 0], "not a TrueType font");
        let needle: Vec<u8> = ICON_FONT_NAME
            .encode_utf16()
            .flat_map(|u| u.to_be_bytes())
            .collect();
        assert!(
            bytes.windows(needle.len()).any(|w| w == needle.as_slice()),
            "embedded font family name must match ICON_FONT_NAME"
        );
    }

    #[test]
    fn kitty_disambiguate_encodes_csi_u() {
        let mode = TermMode::DISAMBIGUATE_ESC_CODES;
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Escape), Modifiers::empty(), None, mode),
            Some(b"\x1b[27u".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Enter), Modifiers::SHIFT, None, mode),
            Some(b"\x1b[13;2u".to_vec())
        );
        // Plain Enter stays CR even in kitty mode.
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Enter), Modifiers::empty(), None, mode),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Character("i".into()), Modifiers::CTRL, None, mode),
            Some(b"\x1b[105;5u".to_vec())
        );
        // Without the mode, legacy bytes.
        assert_eq!(
            key_to_bytes(&Key::Character("i".into()), Modifiers::CTRL, None, TermMode::empty()),
            Some(vec![9])
        );
    }

    #[test]
    fn mouse_report_sgr_and_legacy() {
        let sgr = TermMode::SGR_MOUSE | TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(
            mouse_report_bytes(sgr, MouseKind::Press, MouseButton::Left, 9, 4, Modifiers::empty()),
            Some(b"\x1b[<0;10;5M".to_vec())
        );
        assert_eq!(
            mouse_report_bytes(sgr, MouseKind::Release, MouseButton::Left, 9, 4, Modifiers::empty()),
            Some(b"\x1b[<0;10;5m".to_vec())
        );
        assert_eq!(
            mouse_report_bytes(sgr, MouseKind::Drag, MouseButton::Left, 10, 4, Modifiers::CTRL),
            Some(b"\x1b[<48;11;5M".to_vec())
        );
        assert_eq!(
            wheel_report_bytes(sgr, true, 0, 0, Modifiers::empty()),
            b"\x1b[<64;1;1M".to_vec()
        );
        let legacy = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(
            mouse_report_bytes(legacy, MouseKind::Press, MouseButton::Left, 0, 0, Modifiers::empty()),
            Some(vec![0x1b, b'[', b'M', 32, 33, 33])
        );
        assert_eq!(
            mouse_report_bytes(legacy, MouseKind::Press, MouseButton::Left, 300, 0, Modifiers::empty()),
            None
        );
    }

    #[test]
    fn app_shortcut_keys_are_not_captured_by_canvas() {
        use iced::keyboard::key::{Code, Physical};
        // Command-modifier shell shortcuts pass through to the GUI path.
        assert!(is_app_shortcut_key(Modifiers::COMMAND, Physical::Code(Code::KeyK)));
        assert!(is_app_shortcut_key(Modifiers::COMMAND, Physical::Code(Code::KeyB)));
        assert!(is_app_shortcut_key(Modifiers::COMMAND, Physical::Code(Code::Digit2)));
        // ⌘C: app copy shortcut on macOS, terminal SIGINT elsewhere.
        assert!(is_app_shortcut_key_for(
            Modifiers::COMMAND,
            Physical::Code(Code::KeyC),
            true
        ));
        assert!(!is_app_shortcut_key_for(
            Modifiers::COMMAND,
            Physical::Code(Code::KeyC),
            false
        ));
        // ⌘J removed in 0.11.1 (bottom panel gone): not an app
        // shortcut on either platform, terminal keeps the key.
        assert!(!is_app_shortcut_key_for(
            Modifiers::COMMAND,
            Physical::Code(Code::KeyJ),
            true
        ));
        assert!(!is_app_shortcut_key_for(
            Modifiers::COMMAND,
            Physical::Code(Code::KeyJ),
            false
        ));
        // Other command combos and plain keys are terminal input.
        assert!(!is_app_shortcut_key(Modifiers::empty(), Physical::Code(Code::KeyK)));
        assert!(!is_app_shortcut_key(
            Modifiers::COMMAND | Modifiers::ALT,
            Physical::Code(Code::KeyK)
        ));
    }

    #[test]
    fn wheel_arrows_alt_screen_only() {
        let alt = TermMode::ALT_SCREEN;
        assert_eq!(wheel_arrow_bytes(1, alt), Some(b"\x1b[A".to_vec()));
        assert_eq!(wheel_arrow_bytes(-2, alt), Some(b"\x1b[B\x1b[B".to_vec()));
        // Cap 10.
        assert_eq!(wheel_arrow_bytes(99, alt).unwrap().len(), 30);
        assert_eq!(wheel_arrow_bytes(-99, alt).unwrap().len(), 30);
        // DECCKM: SS3 form.
        assert_eq!(
            wheel_arrow_bytes(1, alt | TermMode::APP_CURSOR),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            wheel_arrow_bytes(-1, alt | TermMode::APP_CURSOR),
            Some(b"\x1bOB".to_vec())
        );
        // Normal screen, mouse reporting, zero delta: no arrows.
        assert_eq!(wheel_arrow_bytes(3, TermMode::empty()), None);
        assert_eq!(wheel_arrow_bytes(3, alt | TermMode::MOUSE_REPORT_CLICK), None);
        assert_eq!(wheel_arrow_bytes(3, alt | TermMode::MOUSE_DRAG), None);
        assert_eq!(wheel_arrow_bytes(0, alt), None);
    }

    #[test]
    fn canvas_opts_defaults_preserve_behaviour() {
        let d = TermCanvasOpts::default();
        assert!(d.wheel_arrows && d.auto_copy);
        assert_eq!(d.suggestion, None);
        assert_eq!(d.suggestion_opacity, 0.5);
        assert_eq!(d.line_height, DEFAULT_LINE_HEIGHT);
    }
}
