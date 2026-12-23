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
use iced::font::Weight;
use iced::keyboard::{Key, Modifiers, key::Named};
use iced::mouse;
use iced::widget::canvas::{Action, Cache, Canvas, Event, Frame, Geometry, Program, Text};
use iced::{Color, Element, Font, Length, Pixels, Point, Rectangle, Size};

use crate::term::state::{TermState, cell_size};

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
}

/// Whether a key belongs to the application shell (⌘K / ⌘J / ⌘N /
/// ⌘V / ⌘T / ⌘B / ⌘1–4, with Ctrl as the command modifier off macOS) rather
/// than the terminal. The canvas must NOT capture these: they are handled
/// by the GUI's subscription path, and capturing them would starve it.
/// Every other key — including other Ctrl combinations on Windows/Linux,
/// where Ctrl is also the command modifier — is terminal input.
fn is_app_shortcut_key(
    modifiers: Modifiers,
    physical_key: iced::keyboard::key::Physical,
) -> bool {
    use iced::keyboard::key::{Code, Physical};
    if !modifiers.command() || modifiers.alt() {
        return false;
    }
    matches!(
        physical_key,
        Physical::Code(
            Code::KeyK
                | Code::KeyJ
                | Code::KeyN
                | Code::KeyV
                | Code::KeyT
                | Code::KeyB
                | Code::Digit1
                | Code::Digit2
                | Code::Digit3
                | Code::Digit4
        )
    )
}

/// Canvas program that paints a `TermState` grid and captures terminal
/// input events while focused.
///
/// `focused` is owned by the GUI (explicit focus state); `accept_input`
/// is false while an overlay (palette / shortcuts / any modal) is up or
/// the SFTP tab is showing, in which case the canvas neither captures
/// keys nor changes focus — keys belong to the overlay, and the focus
/// state from before the overlay is still there when it closes.
pub struct TermCanvas<'a> {
    term: &'a TermState,
    focused: bool,
    accept_input: bool,
    /// Effective terminal font size from settings (px).
    font_size: f32,
    /// Terminal font family from settings (empty = system monospace).
    font_family: &'a str,
}

/// Per-widget canvas state: the geometry cache + what it was painted
/// from (grid version + font size/family, so a font setting change
/// repaints even when no new output arrived).
pub struct TermCanvasState {
    cache: Cache,
    version: Cell<u64>,
    font_size_bits: Cell<u32>,
    font_family: std::cell::RefCell<String>,
}

impl Default for TermCanvasState {
    fn default() -> Self {
        Self {
            cache: Cache::new(),
            version: Cell::new(u64::MAX),
            font_size_bits: Cell::new(0),
            font_family: std::cell::RefCell::new(String::new()),
        }
    }
}

impl<'a> Program<TermCanvasEvent> for TermCanvas<'a> {
    type State = TermCanvasState;

    fn update(
        &self,
        _state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<TermCanvasEvent>> {
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                if !self.accept_input {
                    return None;
                }
                let inside = cursor.is_over(bounds);
                if inside && !self.focused {
                    // Click-to-focus: publish and capture so the click is
                    // not also treated as a click on something underneath.
                    Some(Action::publish(TermCanvasEvent::Focus(true)).and_capture())
                } else if !inside && self.focused {
                    // Clicked elsewhere (sidebar search box, toolbar, …):
                    // drop terminal focus but do NOT capture — the widget
                    // that was clicked must still get its press.
                    Some(Action::publish(TermCanvasEvent::Focus(false)))
                } else {
                    None
                }
            }
            Event::Keyboard(iced::keyboard::Event::KeyPressed {
                key,
                modifiers,
                physical_key,
                text,
                ..
            }) => {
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
        {
            state.cache.clear();
            state.version.set(self.term.version());
            state.font_size_bits.set(self.font_size.to_bits());
            *state.font_family.borrow_mut() = self.font_family.to_string();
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
    fn draw_frame(&self, frame: &mut Frame, size: Size) {
        let term = self.term;
        let font_size = self.font_size;
        let (cw, ch) = cell_size(font_size);
        let cols = term.cols() as usize;
        let rows = term.rows() as usize;
        let palette = term.palette();
        let bg_color = rgb_color(palette.bg);
        let cursor_color = rgb_color(palette.cursor);

        // Full-bleed background (canvas may be larger than the grid).
        frame.fill_rectangle(Point::ORIGIN, size, bg_color);

        let cells = term.visible_cells();
        for (i, cell) in cells.iter().enumerate() {
            let row = i / cols;
            let col = i % cols;
            if row >= rows {
                break;
            }
            let x = col as f32 * cw;
            let y = row as f32 * ch;

            // Non-default background block.
            if cell.bg != bg_color {
                frame.fill_rectangle(Point::new(x, y), Size::new(cw, ch), cell.bg);
            }

            // Glyph (skip empty cells and wide-char spacer halves).
            if cell.ch != ' ' && !cell.spacer {
                let width = if cell.wide { cw * 2.0 } else { cw };
                let font = term_font(self.font_family, cell.bold);
                frame.fill_text(Text {
                    content: cell.ch.to_string(),
                    position: Point::new(x, y),
                    max_width: width,
                    color: cell.fg,
                    size: Pixels(font_size),
                    font,
                    ..Default::default()
                });
            }

            // Underline: 1px line at the bottom of the cell.
            if cell.underline {
                frame.fill_rectangle(
                    Point::new(x, y + ch - 2.0),
                    Size::new(cw, 1.0),
                    cell.fg,
                );
            }
        }

        // Cursor (already hidden when scrolled back / shape is Hidden).
        if let Some(cursor) = term.cursor() {
            let x = cursor.col as f32 * cw;
            let y = cursor.row as f32 * ch;
            match cursor.shape {
                CursorShape::Block => {
                    frame.fill_rectangle(Point::new(x, y), Size::new(cw, ch), cursor_color);
                    // Reverse-video glyph under the block cursor.
                    let idx = cursor.row * cols + cursor.col;
                    if let Some(cell) = cells.get(idx) {
                        if cell.ch != ' ' && !cell.spacer {
                            frame.fill_text(Text {
                                content: cell.ch.to_string(),
                                position: Point::new(x, y),
                                max_width: if cell.wide { cw * 2.0 } else { cw },
                                color: cell.bg,
                                size: Pixels(font_size),
                                font: Font::MONOSPACE,
                                ..Default::default()
                            });
                        }
                    }
                }
                CursorShape::Underline => {
                    frame.fill_rectangle(
                        Point::new(x, y + ch - 2.0),
                        Size::new(cw, 2.0),
                        cursor_color,
                    );
                }
                CursorShape::Beam => {
                    frame.fill_rectangle(Point::new(x, y), Size::new(2.0, ch), cursor_color);
                }
                CursorShape::HollowBlock => {
                    // 1px outline.
                    frame.fill_rectangle(Point::new(x, y), Size::new(cw, 1.0), cursor_color);
                    frame.fill_rectangle(
                        Point::new(x, y + ch - 1.0),
                        Size::new(cw, 1.0),
                        cursor_color,
                    );
                    frame.fill_rectangle(Point::new(x, y), Size::new(1.0, ch), cursor_color);
                    frame.fill_rectangle(
                        Point::new(x + cw - 1.0, y),
                        Size::new(1.0, ch),
                        cursor_color,
                    );
                }
                CursorShape::Hidden => {}
            }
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
) -> Element<'a, TermCanvasEvent> {
    Canvas::new(TermCanvas { term, focused, accept_input, font_size, font_family })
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
                    // Ctrl+Backspace is BS, distinct from plain DEL.
                    vec![0x08]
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
        // Ctrl+Backspace is BS, plain Backspace stays DEL.
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Backspace), Modifiers::CTRL, None, TermMode::empty()),
            Some(vec![0x08])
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
    fn app_shortcut_keys_are_not_captured_by_canvas() {
        use iced::keyboard::key::{Code, Physical};
        // Command-modifier shell shortcuts pass through to the GUI path.
        assert!(is_app_shortcut_key(Modifiers::COMMAND, Physical::Code(Code::KeyK)));
        assert!(is_app_shortcut_key(Modifiers::COMMAND, Physical::Code(Code::KeyB)));
        assert!(is_app_shortcut_key(Modifiers::COMMAND, Physical::Code(Code::Digit2)));
        // Other command combos and plain keys are terminal input.
        assert!(!is_app_shortcut_key(Modifiers::COMMAND, Physical::Code(Code::KeyC)));
        assert!(!is_app_shortcut_key(Modifiers::empty(), Physical::Code(Code::KeyK)));
        assert!(!is_app_shortcut_key(
            Modifiers::COMMAND | Modifiers::ALT,
            Physical::Code(Code::KeyK)
        ));
    }
}
