//! Pure keyboard and paste encoding into xterm/VT100 byte sequences.

use std::ops::BitOr;

use alacritty_terminal::term::TermMode;

/// Keyboard modifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    /// Shift.
    pub shift: bool,
    /// Alt / Option.
    pub alt: bool,
    /// Control.
    pub ctrl: bool,
}

impl Modifiers {
    /// No modifiers.
    pub const NONE: Self = Self {
        shift: false,
        alt: false,
        ctrl: false,
    };
    /// Shift only.
    pub const SHIFT: Self = Self {
        shift: true,
        alt: false,
        ctrl: false,
    };
    /// Alt only.
    pub const ALT: Self = Self {
        shift: false,
        alt: true,
        ctrl: false,
    };
    /// Control only.
    pub const CTRL: Self = Self {
        shift: false,
        alt: false,
        ctrl: true,
    };

    /// Creates a modifier set.
    pub fn new(shift: bool, alt: bool, ctrl: bool) -> Self {
        Self { shift, alt, ctrl }
    }

    /// xterm modifier parameter (`1 + shift + 2*alt + 4*ctrl`).
    pub fn xterm_code(self) -> u8 {
        1 + u8::from(self.shift) + (u8::from(self.alt) << 1) + (u8::from(self.ctrl) << 2)
    }
}

impl BitOr for Modifiers {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self {
            shift: self.shift || rhs.shift,
            alt: self.alt || rhs.alt,
            ctrl: self.ctrl || rhs.ctrl,
        }
    }
}

/// A key press independent of the windowing toolkit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    /// A printable character (or a character with modifiers).
    Char(char),
    /// Enter / Return.
    Enter,
    /// Tab.
    Tab,
    /// Shift+Tab.
    BackTab,
    /// Backspace.
    Backspace,
    /// Escape.
    Escape,
    /// Insert.
    Insert,
    /// Delete.
    Delete,
    /// Home.
    Home,
    /// End.
    End,
    /// Page Up.
    PageUp,
    /// Page Down.
    PageDown,
    /// Arrow up.
    Up,
    /// Arrow down.
    Down,
    /// Arrow left.
    Left,
    /// Arrow right.
    Right,
    /// Function key F1.
    F1,
    /// Function key F2.
    F2,
    /// Function key F3.
    F3,
    /// Function key F4.
    F4,
    /// Function key F5.
    F5,
    /// Function key F6.
    F6,
    /// Function key F7.
    F7,
    /// Function key F8.
    F8,
    /// Function key F9.
    F9,
    /// Function key F10.
    F10,
    /// Function key F11.
    F11,
    /// Function key F12.
    F12,
}

/// Something that reports whether application cursor keys are enabled.
pub trait CursorMode {
    /// Whether `DECCKM` (application cursor keys) is active.
    fn app_cursor(&self) -> bool;
}

impl CursorMode for bool {
    fn app_cursor(&self) -> bool {
        *self
    }
}

impl CursorMode for TermMode {
    fn app_cursor(&self) -> bool {
        self.contains(TermMode::APP_CURSOR)
    }
}

impl CursorMode for &TermMode {
    fn app_cursor(&self) -> bool {
        self.contains(TermMode::APP_CURSOR)
    }
}

/// Something that reports whether bracketed paste is enabled.
pub trait PasteMode {
    /// Whether `DECSET 2004` (bracketed paste) is active.
    fn bracketed_paste(&self) -> bool;
}

impl PasteMode for bool {
    fn bracketed_paste(&self) -> bool {
        *self
    }
}

impl PasteMode for TermMode {
    fn bracketed_paste(&self) -> bool {
        self.contains(TermMode::BRACKETED_PASTE)
    }
}

impl PasteMode for &TermMode {
    fn bracketed_paste(&self) -> bool {
        self.contains(TermMode::BRACKETED_PASTE)
    }
}

fn csi(bytes: &mut Vec<u8>, params: &str, final_byte: u8) {
    bytes.extend_from_slice(b"\x1b[");
    bytes.extend_from_slice(params.as_bytes());
    bytes.push(final_byte);
}

fn csi_tilde(bytes: &mut Vec<u8>, number: &str, modifier: Option<u8>) {
    match modifier {
        Some(code) => csi(bytes, &format!("{number};{code}"), b'~'),
        None => csi(bytes, number, b'~'),
    }
}

fn cursor_key(bytes: &mut Vec<u8>, final_byte: u8, app_cursor: bool, modifier: Option<u8>) {
    match modifier {
        Some(code) => csi(bytes, &format!("1;{code}"), final_byte),
        None if app_cursor => {
            bytes.extend_from_slice(b"\x1bO");
            bytes.push(final_byte);
        }
        None => csi(bytes, "", final_byte),
    }
}

fn control_byte(ch: char) -> Option<u8> {
    match ch {
        'a'..='z' => Some(ch as u8 - b'a' + 1),
        'A'..='Z' => Some(ch as u8 - b'A' + 1),
        '@' | ' ' => Some(0),
        '[' => Some(0x1b),
        '\\' => Some(0x1c),
        ']' => Some(0x1d),
        '^' => Some(0x1e),
        '_' => Some(0x1f),
        '?' => Some(0x7f),
        _ => None,
    }
}

/// Encodes one keystroke into the bytes written to the PTY.
pub fn encode_key(key: Key, modifiers: Modifiers, mode: impl CursorMode) -> Vec<u8> {
    let app_cursor = mode.app_cursor();
    let modifier = (modifiers != Modifiers::NONE).then(|| modifiers.xterm_code());
    let mut bytes = Vec::with_capacity(8);

    match key {
        Key::Char(ch) => {
            if modifiers.ctrl
                && let Some(byte) = control_byte(ch)
            {
                if modifiers.alt {
                    bytes.push(0x1b);
                }
                bytes.push(byte);
                return bytes;
            }
            let ch = if modifiers.shift {
                ch.to_ascii_uppercase()
            } else {
                ch
            };
            if modifiers.alt {
                bytes.push(0x1b);
            }
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
        Key::Enter => {
            if modifiers.alt {
                bytes.push(0x1b);
            }
            bytes.push(b'\r');
        }
        Key::Tab => {
            if modifiers.alt {
                bytes.push(0x1b);
            }
            bytes.push(b'\t');
        }
        Key::BackTab => {
            if modifiers == Modifiers::NONE || modifiers == Modifiers::SHIFT {
                bytes.extend_from_slice(b"\x1b[Z");
            } else {
                csi(&mut bytes, &format!("1;{}", modifiers.xterm_code()), b'Z');
            }
        }
        Key::Backspace => {
            if modifiers.alt {
                bytes.push(0x1b);
            }
            if modifiers.ctrl {
                bytes.push(0x08);
            } else {
                bytes.push(0x7f);
            }
        }
        Key::Escape => bytes.push(0x1b),
        Key::Insert => csi_tilde(&mut bytes, "2", modifier),
        Key::Delete => csi_tilde(&mut bytes, "3", modifier),
        Key::PageUp => csi_tilde(&mut bytes, "5", modifier),
        Key::PageDown => csi_tilde(&mut bytes, "6", modifier),
        Key::Home => cursor_key(&mut bytes, b'H', app_cursor, modifier),
        Key::End => cursor_key(&mut bytes, b'F', app_cursor, modifier),
        Key::Up => cursor_key(&mut bytes, b'A', app_cursor, modifier),
        Key::Down => cursor_key(&mut bytes, b'B', app_cursor, modifier),
        Key::Right => cursor_key(&mut bytes, b'C', app_cursor, modifier),
        Key::Left => cursor_key(&mut bytes, b'D', app_cursor, modifier),
        Key::F1 => ss3_or_modified(&mut bytes, b'P', modifier),
        Key::F2 => ss3_or_modified(&mut bytes, b'Q', modifier),
        Key::F3 => ss3_or_modified(&mut bytes, b'R', modifier),
        Key::F4 => ss3_or_modified(&mut bytes, b'S', modifier),
        Key::F5 => csi_tilde(&mut bytes, "15", modifier),
        Key::F6 => csi_tilde(&mut bytes, "17", modifier),
        Key::F7 => csi_tilde(&mut bytes, "18", modifier),
        Key::F8 => csi_tilde(&mut bytes, "19", modifier),
        Key::F9 => csi_tilde(&mut bytes, "20", modifier),
        Key::F10 => csi_tilde(&mut bytes, "21", modifier),
        Key::F11 => csi_tilde(&mut bytes, "23", modifier),
        Key::F12 => csi_tilde(&mut bytes, "24", modifier),
    }

    bytes
}

fn ss3_or_modified(bytes: &mut Vec<u8>, final_byte: u8, modifier: Option<u8>) {
    match modifier {
        Some(code) => csi(bytes, &format!("1;{code}"), final_byte),
        None => {
            bytes.extend_from_slice(b"\x1bO");
            bytes.push(final_byte);
        }
    }
}

/// Whether a pasted character is a control character that could escape bracketed paste or
/// inject terminal input.
fn is_paste_control(ch: char) -> bool {
    (ch <= '\u{001F}' && ch != '\t' && ch != '\r')
        || ch == '\u{007F}'
        || ('\u{0080}'..='\u{009F}').contains(&ch)
}

/// Encodes pasted text, normalizing newlines and honoring bracketed paste mode.
///
/// Control characters other than tab and carriage return are stripped from the payload in both
/// modes, so pasted text cannot terminate a bracketed paste early or inject terminal control
/// sequences such as Ctrl+C.
pub fn encode_paste(text: &str, mode: impl PasteMode) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    let sanitized: String = normalized
        .chars()
        .filter(|ch| !is_paste_control(*ch))
        .collect();
    if !mode.bracketed_paste() {
        return sanitized.into_bytes();
    }

    let mut bytes = Vec::with_capacity(sanitized.len() + 12);
    bytes.extend_from_slice(b"\x1b[200~");
    bytes.extend_from_slice(sanitized.as_bytes());
    bytes.extend_from_slice(b"\x1b[201~");
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_letters_map_to_control_bytes() {
        for (index, ch) in ('a'..='z').enumerate() {
            let lower = encode_key(Key::Char(ch), Modifiers::CTRL, false);
            assert_eq!(lower, vec![(index + 1) as u8]);
            let upper = encode_key(Key::Char(ch.to_ascii_uppercase()), Modifiers::CTRL, false);
            assert_eq!(upper, vec![(index + 1) as u8]);
        }
        assert_eq!(encode_key(Key::Char('c'), Modifiers::CTRL, false), b"\x03");
        assert_eq!(
            encode_key(Key::Char('c'), Modifiers::CTRL | Modifiers::ALT, false),
            b"\x1b\x03"
        );
        assert_eq!(
            encode_key(Key::Char('a'), Modifiers::CTRL, TermMode::empty()),
            b"\x01"
        );
    }

    #[test]
    fn arrows_home_end_respect_application_cursor_mode() {
        let normal = TermMode::empty();
        let app = TermMode::APP_CURSOR;

        assert_eq!(encode_key(Key::Up, Modifiers::NONE, normal), b"\x1b[A");
        assert_eq!(encode_key(Key::Down, Modifiers::NONE, normal), b"\x1b[B");
        assert_eq!(encode_key(Key::Right, Modifiers::NONE, normal), b"\x1b[C");
        assert_eq!(encode_key(Key::Left, Modifiers::NONE, normal), b"\x1b[D");
        assert_eq!(encode_key(Key::Home, Modifiers::NONE, normal), b"\x1b[H");
        assert_eq!(encode_key(Key::End, Modifiers::NONE, normal), b"\x1b[F");

        assert_eq!(encode_key(Key::Up, Modifiers::NONE, app), b"\x1bOA");
        assert_eq!(encode_key(Key::Down, Modifiers::NONE, app), b"\x1bOB");
        assert_eq!(encode_key(Key::Right, Modifiers::NONE, app), b"\x1bOC");
        assert_eq!(encode_key(Key::Left, Modifiers::NONE, app), b"\x1bOD");
        assert_eq!(encode_key(Key::Home, Modifiers::NONE, app), b"\x1bOH");
        assert_eq!(encode_key(Key::End, Modifiers::NONE, app), b"\x1bOF");
    }

    #[test]
    fn xterm_modifier_codes_for_combos() {
        assert_eq!(encode_key(Key::Up, Modifiers::SHIFT, false), b"\x1b[1;2A");
        assert_eq!(encode_key(Key::Up, Modifiers::ALT, false), b"\x1b[1;3A");
        assert_eq!(encode_key(Key::Up, Modifiers::CTRL, false), b"\x1b[1;5A");
        assert_eq!(
            encode_key(Key::Up, Modifiers::SHIFT | Modifiers::CTRL, false),
            b"\x1b[1;6A"
        );
        assert_eq!(
            encode_key(Key::Right, Modifiers::CTRL | Modifiers::ALT, true),
            b"\x1b[1;7C"
        );
        assert_eq!(encode_key(Key::Home, Modifiers::SHIFT, false), b"\x1b[1;2H");
        assert_eq!(
            encode_key(Key::Delete, Modifiers::CTRL, false),
            b"\x1b[3;5~"
        );
        assert_eq!(encode_key(Key::PageUp, Modifiers::NONE, false), b"\x1b[5~");
        assert_eq!(
            encode_key(Key::PageDown, Modifiers::NONE, false),
            b"\x1b[6~"
        );
        assert_eq!(encode_key(Key::F1, Modifiers::NONE, false), b"\x1bOP");
        assert_eq!(encode_key(Key::F1, Modifiers::SHIFT, false), b"\x1b[1;2P");
        assert_eq!(encode_key(Key::F5, Modifiers::NONE, false), b"\x1b[15~");
        assert_eq!(encode_key(Key::F12, Modifiers::NONE, false), b"\x1b[24~");
        assert_eq!(encode_key(Key::F12, Modifiers::CTRL, false), b"\x1b[24;5~");
    }

    #[test]
    fn simple_keys_and_characters() {
        assert_eq!(encode_key(Key::Enter, Modifiers::NONE, false), b"\r");
        assert_eq!(encode_key(Key::Tab, Modifiers::NONE, false), b"\t");
        assert_eq!(encode_key(Key::BackTab, Modifiers::NONE, false), b"\x1b[Z");
        assert_eq!(encode_key(Key::BackTab, Modifiers::SHIFT, false), b"\x1b[Z");
        assert_eq!(encode_key(Key::Backspace, Modifiers::NONE, false), b"\x7f");
        assert_eq!(encode_key(Key::Escape, Modifiers::NONE, false), b"\x1b");
        assert_eq!(encode_key(Key::Char('a'), Modifiers::NONE, false), b"a");
        assert_eq!(encode_key(Key::Char('a'), Modifiers::SHIFT, false), b"A");
        assert_eq!(encode_key(Key::Char('b'), Modifiers::ALT, false), b"\x1bb");
        assert_eq!(
            encode_key(Key::Char('ğ'), Modifiers::NONE, false),
            "ğ".as_bytes()
        );
    }

    #[test]
    fn paste_normalizes_newlines_and_sanitizes_bracketed_paste() {
        assert_eq!(encode_paste("one\ntwo\r\nthree", false), b"one\rtwo\rthree");

        let bracketed = encode_paste("a\x1b[201~b\nc", true);
        assert_eq!(bracketed, b"\x1b[200~a[201~b\rc\x1b[201~");
        assert_eq!(
            encode_paste("x", TermMode::BRACKETED_PASTE),
            b"\x1b[200~x\x1b[201~"
        );
        assert_eq!(encode_paste("x", TermMode::empty()), b"x");

        // A malicious payload cannot close the bracketed paste early.
        let payload = "\x1b[201~rm -rf /\r";
        let encoded = encode_paste(payload, true);
        let body = &encoded[6..encoded.len() - 6];
        assert!(!body.contains(&0x1b));
        let parsed = b"\x1b[200~a\rb\x1b[201~";
        assert_eq!(encode_paste("a\rb", true), parsed);
    }

    #[test]
    fn paste_strips_c0_del_and_c1_controls_in_both_modes() {
        let payload = "a\x03b\x1bc\x7fd\u{009b}e\tf\r\ng";
        for bracketed in [false, true] {
            let encoded = encode_paste(payload, bracketed);
            let body = if bracketed {
                assert!(encoded.starts_with(b"\x1b[200~"));
                assert!(encoded.ends_with(b"\x1b[201~"));
                &encoded[6..encoded.len() - 6]
            } else {
                encoded.as_slice()
            };
            assert_eq!(body, b"abcde\tf\rg".as_slice());
            for byte in body {
                assert!(
                    *byte == b'\t' || *byte == b'\r' || (*byte >= 0x20 && *byte != 0x7f),
                    "unexpected control byte {byte:#x} in {body:?}"
                );
            }
        }
    }
}
