//! Iced canvas renderer for `TermState` + keyboard mapping.
//!
//! [`TermCanvas`] is a canvas [`Program`](canvas::Program) that only draws:
//! it never produces messages. The GUI owns the `TermState`, feeds it on
//! Tick, and calls [`TermState::scroll_lines`](crate::term::state::TermState::scroll_lines)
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

use alacritty_terminal::vte::ansi::CursorShape;
use iced::font::Weight;
use iced::keyboard::{Key, Modifiers, key::Named};
use iced::mouse;
use iced::widget::canvas::{Cache, Canvas, Frame, Geometry, Program, Text};
use iced::{Color, Element, Font, Length, Pixels, Point, Rectangle, Size};

use crate::term::state::{DEFAULT_BG, DEFAULT_FG, FONT_SIZE, TermState, cell_size};

/// Cursor color (default foreground).
const CURSOR_COLOR: Color = Color::from_rgb8(DEFAULT_FG[0], DEFAULT_FG[1], DEFAULT_FG[2]);
const BG_COLOR: Color = Color::from_rgb8(DEFAULT_BG[0], DEFAULT_BG[1], DEFAULT_BG[2]);

/// Canvas program that paints a `TermState` grid.
///
/// Generic over the application's `Message` type but never emits one.
pub struct TermCanvas<'a> {
    term: &'a TermState,
}

/// Per-widget canvas state: the geometry cache + the `TermState` version it
/// was painted from.
pub struct TermCanvasState {
    cache: Cache,
    version: Cell<u64>,
}

impl Default for TermCanvasState {
    fn default() -> Self {
        Self { cache: Cache::new(), version: Cell::new(u64::MAX) }
    }
}

impl<'a, Message> Program<Message> for TermCanvas<'a> {
    type State = TermCanvasState;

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
        if state.version.get() != self.term.version() {
            state.cache.clear();
            state.version.set(self.term.version());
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
        let (cw, ch) = cell_size(FONT_SIZE);
        let cols = term.cols() as usize;
        let rows = term.rows() as usize;

        // Full-bleed background (canvas may be larger than the grid).
        frame.fill_rectangle(Point::ORIGIN, size, BG_COLOR);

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
            if cell.bg != BG_COLOR {
                frame.fill_rectangle(Point::new(x, y), Size::new(cw, ch), cell.bg);
            }

            // Glyph (skip empty cells and wide-char spacer halves).
            if cell.ch != ' ' && !cell.spacer {
                let width = if cell.wide { cw * 2.0 } else { cw };
                let font = if cell.bold {
                    Font { weight: Weight::Bold, ..Font::MONOSPACE }
                } else {
                    Font::MONOSPACE
                };
                frame.fill_text(Text {
                    content: cell.ch.to_string(),
                    position: Point::new(x, y),
                    max_width: width,
                    color: cell.fg,
                    size: Pixels(FONT_SIZE),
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
                    frame.fill_rectangle(Point::new(x, y), Size::new(cw, ch), CURSOR_COLOR);
                    // Reverse-video glyph under the block cursor.
                    let idx = cursor.row * cols + cursor.col;
                    if let Some(cell) = cells.get(idx) {
                        if cell.ch != ' ' && !cell.spacer {
                            frame.fill_text(Text {
                                content: cell.ch.to_string(),
                                position: Point::new(x, y),
                                max_width: if cell.wide { cw * 2.0 } else { cw },
                                color: cell.bg,
                                size: Pixels(FONT_SIZE),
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
                        CURSOR_COLOR,
                    );
                }
                CursorShape::Beam => {
                    frame.fill_rectangle(Point::new(x, y), Size::new(2.0, ch), CURSOR_COLOR);
                }
                CursorShape::HollowBlock => {
                    // 1px outline.
                    frame.fill_rectangle(Point::new(x, y), Size::new(cw, 1.0), CURSOR_COLOR);
                    frame.fill_rectangle(
                        Point::new(x, y + ch - 1.0),
                        Size::new(cw, 1.0),
                        CURSOR_COLOR,
                    );
                    frame.fill_rectangle(Point::new(x, y), Size::new(1.0, ch), CURSOR_COLOR);
                    frame.fill_rectangle(
                        Point::new(x + cw - 1.0, y),
                        Size::new(1.0, ch),
                        CURSOR_COLOR,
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
pub fn term_canvas<'a, Message: 'a>(term: &'a TermState) -> Element<'a, Message> {
    Canvas::new(TermCanvas { term }).width(Length::Fill).height(Length::Fill).into()
}

/// Translate an Iced key press into the bytes a shell expects.
///
/// Returns `None` for keys the terminal does not consume (function keys the
/// app handles itself, Cmd/Logo shortcuts, unidentified keys, ...).
///
/// Mapping: Enter `\r`, Backspace `\x7f`, Tab `\t`, Escape `\x1b`,
/// arrows/Home/End/Delete/PgUp/PgDn/Insert/F1-F12 to their xterm CSI/SS3
/// sequences (with the standard modifier parameter: Shift=2, Alt=3,
/// Ctrl=5, ...), Ctrl+letter to the control character (`Ctrl-C` = `\x03`),
/// printable characters to their UTF-8 bytes (Alt-prefixed with `\x1b`).
pub fn key_to_bytes(key: &Key, modifiers: Modifiers) -> Option<Vec<u8>> {
    // Cmd/Logo shortcuts belong to the app, not the shell.
    if modifiers.logo() {
        return None;
    }
    let ctrl = modifiers.control();
    let alt = modifiers.alt();
    let shift = modifiers.shift();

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
            match named {
                Named::Enter => Some(if ctrl {
                    b"\n".to_vec()
                } else if alt {
                    b"\x1b\r".to_vec()
                } else {
                    b"\r".to_vec()
                }),
                Named::Backspace => Some(if alt {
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
                Named::ArrowUp => Some(csi("A")),
                Named::ArrowDown => Some(csi("B")),
                Named::ArrowRight => Some(csi("C")),
                Named::ArrowLeft => Some(csi("D")),
                Named::Home => Some(csi("H")),
                Named::End => Some(csi("F")),
                Named::Insert => Some(csi_tilde(2)),
                Named::Delete => Some(csi_tilde(3)),
                Named::PageUp => Some(csi_tilde(5)),
                Named::PageDown => Some(csi_tilde(6)),
                Named::F1 => Some(b"\x1bOP".to_vec()),
                Named::F2 => Some(b"\x1bOQ".to_vec()),
                Named::F3 => Some(b"\x1bOR".to_vec()),
                Named::F4 => Some(b"\x1bOS".to_vec()),
                Named::F5 => Some(csi_tilde(15)),
                Named::F6 => Some(csi_tilde(17)),
                Named::F7 => Some(csi_tilde(18)),
                Named::F8 => Some(csi_tilde(19)),
                Named::F9 => Some(csi_tilde(20)),
                Named::F10 => Some(csi_tilde(21)),
                Named::F11 => Some(csi_tilde(23)),
                Named::F12 => Some(csi_tilde(24)),
                _ => None,
            }
        }
        Key::Character(text) => {
            let mut chars = text.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                // Multi-char input (IME composition etc.): send as-is.
                return Some(text.as_str().as_bytes().to_vec());
            }
            // Some platforms deliver the control character itself.
            if c.is_control() {
                return Some(vec![c as u8]);
            }
            if ctrl {
                // Ctrl+letter -> control character; Ctrl+Space -> NUL.
                if c == ' ' {
                    return Some(vec![0]);
                }
                let lower = c.to_ascii_lowercase();
                if ('a'..='z').contains(&lower) {
                    return Some(vec![lower as u8 - b'a' + 1]);
                }
                return None;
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

#[cfg(test)]
mod tests {
    use super::*;
    use iced::keyboard::Modifiers;

    #[test]
    fn key_enter_backspace_tab_escape() {
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Enter), Modifiers::empty()),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Backspace), Modifiers::empty()),
            Some(b"\x7f".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Tab), Modifiers::empty()),
            Some(b"\t".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Escape), Modifiers::empty()),
            Some(b"\x1b".to_vec())
        );
    }

    #[test]
    fn key_arrows_home_end_delete_page() {
        assert_eq!(
            key_to_bytes(&Key::Named(Named::ArrowUp), Modifiers::empty()),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::ArrowDown), Modifiers::empty()),
            Some(b"\x1b[B".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::ArrowLeft), Modifiers::empty()),
            Some(b"\x1b[D".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::ArrowRight), Modifiers::empty()),
            Some(b"\x1b[C".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Home), Modifiers::empty()),
            Some(b"\x1b[H".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::End), Modifiers::empty()),
            Some(b"\x1b[F".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Delete), Modifiers::empty()),
            Some(b"\x1b[3~".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::PageUp), Modifiers::empty()),
            Some(b"\x1b[5~".to_vec())
        );
        // Shift+Up carries the xterm modifier parameter 2.
        assert_eq!(
            key_to_bytes(&Key::Named(Named::ArrowUp), Modifiers::SHIFT),
            Some(b"\x1b[1;2A".to_vec())
        );
    }

    #[test]
    fn key_ctrl_letters_and_printable() {
        assert_eq!(
            key_to_bytes(&Key::Character("c".into()), Modifiers::CTRL),
            Some(vec![3])
        );
        assert_eq!(
            key_to_bytes(&Key::Character("d".into()), Modifiers::CTRL),
            Some(vec![4])
        );
        assert_eq!(
            key_to_bytes(&Key::Character("C".into()), Modifiers::CTRL),
            Some(vec![3])
        );
        assert_eq!(
            key_to_bytes(&Key::Character("a".into()), Modifiers::empty()),
            Some(b"a".to_vec())
        );
        // CJK character passes through as UTF-8.
        assert_eq!(
            key_to_bytes(&Key::Character("中".into()), Modifiers::empty()),
            Some("中".as_bytes().to_vec())
        );
        // Alt+letter is ESC-prefixed.
        assert_eq!(
            key_to_bytes(&Key::Character("b".into()), Modifiers::ALT),
            Some(b"\x1bb".to_vec())
        );
        // Cmd/Logo shortcuts are not terminal input.
        assert_eq!(
            key_to_bytes(&Key::Character("c".into()), Modifiers::LOGO),
            None
        );
        assert_eq!(key_to_bytes(&Key::Unidentified, Modifiers::empty()), None);
    }

    #[test]
    fn key_named_space_is_not_dropped() {
        // Space arrives as Named::Space on X11/winit; it must produce a space.
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Space), Modifiers::empty()),
            Some(b" ".to_vec())
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Space), Modifiers::CTRL),
            Some(vec![0])
        );
        assert_eq!(
            key_to_bytes(&Key::Named(Named::Space), Modifiers::ALT),
            Some(b"\x1b ".to_vec())
        );
    }
}
