//! Turning a screen back into output, for clients that weren't there when
//! the program printed it.

use vt100::{Parser, Screen};

/// Output that puts a new parser of the screen's size into its state:
/// scrollback, soft wraps, both screens, cursor, scroll region and modes.
/// `tail` is an escape sequence the program has only begun to print.
pub fn snapshot(screen: &Screen, tail: &[u8]) -> Vec<u8> {
    let mut out = String::new();
    if screen.alternate_screen() {
        // Leaving restores the cursor saved on entry, which entering again
        // saves for the new parser to restore.
        write_screen(&after(screen, b"\x1b[?1049l"), &mut out);
        out.push_str("\x1b[m\x1b[?1049h\x1b[H");
    }
    write_screen(screen, &mut out);
    out.push_str(&screen.input_mode_formatted());
    let mut out = out.into_bytes();
    out.extend(tail);
    out
}

/// The screen as it would be after more output.
fn after(screen: &Screen, output: &[u8]) -> Screen {
    let (rows, cols) = screen.size();
    let mut parser = Parser::new(rows, cols, 0);
    *parser.screen_mut() = screen.clone();
    parser.process(output);
    parser.screen().clone()
}

fn write_screen(screen: &Screen, out: &mut String) {
    let mut live = screen.clone();
    live.set_scrollback(0);
    write_rows(&live, out);

    // The parser keeps these to itself, so ask it the way a program would:
    // in origin mode the cursor can't leave the scroll region.
    let top = after(&live, b"\x1b[?6h\x1b[H").cursor_position().0;
    let bottom = after(&live, b"\x1b[?6h\x1b[9999H").cursor_position().0;
    out.push_str(&format!("\x1b[{};{}r", top + 1, bottom + 1));

    write_cursor(&after(&live, b"\x1b8"), out);
    out.push_str("\x1b7");
    // Only differs from absolute addressing when the region has a top.
    let origin_mode = top > 0 && after(&live, b"\x1b[H").cursor_position().0 == top;
    if origin_mode {
        let (row, col) = live.cursor_position();
        out.push_str(&format!(
            "\x1b[?6h\x1b[{};{}H",
            row.saturating_sub(top) + 1,
            col + 1
        ));
        out.push_str(&live.attributes_formatted());
    } else {
        write_cursor(&live, out);
    }
}

fn write_cursor(screen: &Screen, out: &mut String) {
    out.push_str("\x1b[m");
    out.push_str(&screen.cursor_state_formatted());
    out.push_str(&screen.attributes_formatted());
}

/// Prints every line from the oldest on, so history scrolls into the new
/// parser's scrollback the way it did into this one's.
fn write_rows(live: &Screen, out: &mut String) {
    let (rows, cols) = live.size();
    let (rows, cols) = (usize::from(rows.get()), cols.get());
    let mut screen = live.clone();
    screen.set_scrollback(usize::MAX);
    let history = screen.scrollback();
    let total = history + rows;

    let mut written = 0;
    let mut wrapped = false;
    while written < total {
        // How a row is formatted depends on whether the one above wraps into
        // it, so each page starts with the last row of the one before.
        let first = if wrapped && rows > 1 {
            written - 1
        } else {
            written
        };
        screen.set_scrollback(history.saturating_sub(first));
        let page_top = history - screen.scrollback();
        for (row, text) in screen.rows_formatted(0, cols).enumerate() {
            if page_top + row < written {
                continue;
            }
            if written > 0 && !wrapped {
                out.push_str("\r\n");
            }
            out.push_str("\x1b[m");
            out.push_str(&text);
            // Rows print into cells that scrolling cleared in the current
            // background, which must be the default one.
            out.push_str("\x1b[m");
            wrapped = rows > 1 && screen.row_wrapped(row as u16);
            written += 1;
        }
    }
}

/// Follows output just closely enough to know the escape sequence or
/// character it is in the middle of, which a snapshot taken there must end
/// with for the rest to make sense.
#[derive(Default)]
pub struct Tail {
    state: State,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    Escape,
    Csi,
    /// OSC, DCS, SOS, PM or APC.
    Text {
        osc: bool,
    },
    Character {
        missing: u8,
    },
}

impl Tail {
    /// Past this a string no longer matters, only that one is open.
    const LIMIT: usize = 64 * 1024;

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn advance(&mut self, output: &[u8]) {
        let mut rest = output;
        while let Some((&byte, after)) = rest.split_first() {
            if self.state == State::Ground {
                // Nothing before the last escape or non-ASCII byte matters.
                let Some(at) = rest.iter().position(|&b| b == 0x1b || b >= 0x80) else {
                    return;
                };
                self.begin(rest[at]);
                rest = &rest[at + 1..];
                continue;
            }
            rest = after;
            self.step(byte);
        }
    }

    fn enter(&mut self, state: State, byte: u8) {
        self.state = state;
        if state == State::Ground {
            self.bytes.clear();
        } else if self.bytes.len() < Self::LIMIT {
            self.bytes.push(byte);
        }
    }

    fn begin(&mut self, byte: u8) {
        self.bytes.clear();
        let state = match byte {
            0x1b => State::Escape,
            0xc2..=0xdf => State::Character { missing: 1 },
            0xe0..=0xef => State::Character { missing: 2 },
            0xf0..=0xf4 => State::Character { missing: 3 },
            _ => State::Ground,
        };
        self.enter(state, byte);
    }

    fn step(&mut self, byte: u8) {
        if let State::Character { missing } = self.state {
            match byte {
                0x80..=0xbf if missing == 1 => self.enter(State::Ground, byte),
                0x80..=0xbf => self.enter(
                    State::Character {
                        missing: missing - 1,
                    },
                    byte,
                ),
                _ => self.begin(byte),
            }
            return;
        }
        match (self.state, byte) {
            (_, 0x1b) => self.begin(byte),
            (_, 0x18 | 0x1a) => self.enter(State::Ground, byte),
            (State::Text { osc: true }, 0x07) => self.enter(State::Ground, byte),
            (State::Text { .. }, _) => self.enter(self.state, byte),
            // Control characters inside a sequence have already taken effect.
            (_, ..0x20) => {}
            // Only the first byte after the escape opens anything.
            (State::Escape, b'[') if self.bytes.len() == 1 => self.enter(State::Csi, byte),
            (State::Escape, b']') if self.bytes.len() == 1 => {
                self.enter(State::Text { osc: true }, byte);
            }
            (State::Escape, b'P' | b'X' | b'^' | b'_') if self.bytes.len() == 1 => {
                self.enter(State::Text { osc: false }, byte);
            }
            (State::Escape, 0x30..=0x7e) | (State::Csi, 0x40..=0x7e) => {
                self.enter(State::Ground, byte);
            }
            _ => self.enter(self.state, byte),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use super::*;

    const HISTORY: usize = 50;

    fn parser(rows: u16, cols: u16) -> Parser {
        Parser::new(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
            HISTORY,
        )
    }

    /// Everything a client could show, both screens and all history.
    fn describe(screen: &Screen) -> Vec<String> {
        let mut all = vec![format!(
            "cursor {:?} hidden {} style {:?} alternate {} modes {:?} {:?} {} {} {}",
            screen.cursor_position(),
            screen.hide_cursor(),
            screen.cursor_style(),
            screen.alternate_screen(),
            screen.mouse_protocol_mode(),
            screen.mouse_protocol_encoding(),
            screen.bracketed_paste(),
            screen.application_cursor(),
            screen.application_keypad(),
        )];
        all.push(screen.attributes_formatted());
        let mut screen = screen.clone();
        screen.set_scrollback(usize::MAX);
        loop {
            let offset = screen.scrollback();
            for row in 0..screen.size().0.get() {
                let cells = screen.row_cells(row).unwrap();
                let mut line = format!("{} ", screen.row_wrapped(row));
                for cell in cells {
                    line.push_str(&format!(
                        "{}|{:?}{:?}{}{};",
                        cell.contents(),
                        cell.fgcolor(),
                        cell.bgcolor(),
                        cell.bold(),
                        cell.inverse(),
                    ));
                }
                all.push(line);
            }
            if offset == 0 {
                return all;
            }
            screen.set_scrollback(offset - 1);
        }
    }

    fn check(rows: u16, cols: u16, output: &[u8], after: &[u8]) {
        let mut original = parser(rows, cols);
        let mut tail = Tail::default();
        original.process(output);
        tail.advance(output);
        let mut copy = parser(rows, cols);
        copy.process(&snapshot(original.screen(), tail.bytes()));
        assert_eq!(describe(copy.screen()), describe(original.screen()));
        original.process(after);
        copy.process(after);
        assert_eq!(describe(copy.screen()), describe(original.screen()));
    }

    #[test]
    fn history_wraps_and_colours_survive() {
        let mut output = b"\x1b[31mred\x1b[m plain\r\n".to_vec();
        for line in 0..30 {
            output.extend(format!("\x1b[4{}mline {line} ", line % 8).bytes());
            output.extend("wide 世界 and long enough to wrap twice".bytes());
            output.extend(b"\x1b[K\x1b[m\r\n");
        }
        output.extend(b"\x1b[1;35mprompt$ ");
        check(6, 13, &output, b"typed\r\nnext");
        check(1, 40, b"one row", b" more");
    }

    #[test]
    fn a_pending_wrap_survives() {
        check(3, 5, b"abcde", b"f");
        check(3, 5, b"abcdefghij", b"\r\nk");
    }

    #[test]
    fn full_screen_programs_leave_the_shell_as_it_was() {
        let entered = b"$ history\r\n$ vim\x1b[?1049h\x1b[2J\x1b[2;4Htext\x1b[?25l\x1b[?1h\x1b[?1002h\x1b[?1006h\x1b[?2004h\x1b[5 q";
        check(5, 20, entered, b"more\x1b[?1049l\r\ndone");
    }

    #[test]
    fn the_scroll_region_and_saved_cursor_survive() {
        let output = b"top\r\na\r\nb\r\nc\x1b[2;3r\x1b[2;2H\x1b[32m\x1b7\x1b[m\x1b[3;1H";
        check(5, 10, output, b"\nscrolled\n\x1b8X");
        check(5, 10, b"\x1b[2;4r\x1b[?6h\x1b[2;3Hx", b"\x1b[Hhome\n\n\n\n");
    }

    #[test]
    fn output_can_be_cut_anywhere() {
        let output =
            "a\x1b[1;3\x0b1mb\x1b]0;tit\u{e9}le\x07c\x1b(B世\x1bP1$r0m\x1b\\d\x1b[?25l\x1b]8;;x\x1b\\e"
                .as_bytes();
        for cut in 0..=output.len() {
            check(4, 10, &output[..cut], &output[cut..]);
        }
    }
}
