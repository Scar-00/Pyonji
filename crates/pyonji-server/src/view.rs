//! What clients get to see of a terminal: a screenful of cells and the text
//! of a selection, both of which may lie in its history.

use pyonji_protocol::{
    Cell, CellColor, CursorShape, MouseMode, Screen, Spot, Style, screen::Status,
};
use vt100::{Color, CursorStyle, MouseProtocolEncoding, MouseProtocolMode};

/// The cells on show `scrollback` lines back.
pub fn capture(screen: &mut vt100::Screen, scrollback: usize, revision: u64) -> Screen {
    screen.set_scrollback(scrollback);
    let (rows, cols) = screen.size();
    let mut captured = Screen::blank(rows.get(), cols.get());
    captured.status = Status {
        cursor: screen.cursor_position(),
        cursor_shape: match screen.cursor_style() {
            CursorStyle::Default | CursorStyle::BlinkBlock | CursorStyle::SteadyBlock => {
                CursorShape::Block
            }
            CursorStyle::BlinkUnderline | CursorStyle::SteadyUnderline => CursorShape::Underline,
            CursorStyle::BlinkVerticalBar | CursorStyle::SteadyVerticalBar => CursorShape::Bar,
        },
        cursor_hidden: screen.hide_cursor(),
        alternate_screen: screen.alternate_screen(),
        application_cursor: screen.application_cursor(),
        mouse_mode: match screen.mouse_protocol_mode() {
            MouseProtocolMode::None => MouseMode::None,
            MouseProtocolMode::Press => MouseMode::Press,
            MouseProtocolMode::PressRelease => MouseMode::PressRelease,
            MouseProtocolMode::ButtonMotion => MouseMode::ButtonMotion,
            MouseProtocolMode::AnyMotion => MouseMode::AnyMotion,
        },
        mouse_sgr: screen.mouse_protocol_encoding() == MouseProtocolEncoding::Sgr,
        scrollback: screen.scrollback() as u32,
        revision,
    };
    for row in 0..rows.get() {
        if let (Some(to), Some(from)) = (captured.row_cells_mut(row), screen.row_cells(row)) {
            for (to, from) in to.iter_mut().zip(from) {
                *to = cell(from);
            }
        }
    }
    // Output has to find the screen as it left it.
    screen.set_scrollback(0);
    captured
}

fn cell(cell: &vt100::Cell) -> Cell {
    let color = |color| match color {
        Color::Default => CellColor::Default,
        Color::Idx(index) => CellColor::Idx(index),
        Color::Rgb(r, g, b) => CellColor::Rgb(r, g, b),
    };
    let flag = |set: bool, flag: u8| if set { flag } else { 0 };
    let style = Style {
        fg: color(cell.fgcolor()),
        bg: color(cell.bgcolor()),
        flags: flag(cell.bold(), Style::BOLD)
            | flag(cell.dim(), Style::DIM)
            | flag(cell.italic(), Style::ITALIC)
            | flag(cell.underline(), Style::UNDERLINE)
            | flag(cell.inverse(), Style::INVERSE),
    };
    if cell.is_wide_continuation() {
        Cell::continuation(style)
    } else {
        Cell::new(cell.contents(), style)
    }
}

/// The text from `start` through `end`, in lines as they were printed
/// rather than as they wrapped.
pub fn text(mut screen: vt100::Screen, start: Spot, end: Spot) -> String {
    let mut result = String::new();
    let (rows, cols) = screen.size();
    screen.set_scrollback(usize::MAX);
    let oldest = -(screen.scrollback() as i64);
    let newest = i64::from(rows.get()) - 1;
    for line in start.row.max(oldest)..=end.row.min(newest) {
        let row = if line < 0 {
            screen.set_scrollback(line.unsigned_abs() as usize);
            0
        } else {
            screen.set_scrollback(0);
            line as u16
        };
        let from = if line == start.row { start.col } else { 0 };
        let to = if line == end.row {
            let wide = screen
                .cell(row, end.col)
                .is_some_and(vt100::Cell::is_wide);
            end.col
                .saturating_add(if wide { 2 } else { 1 })
                .min(cols.get())
        } else {
            cols.get()
        };
        result.push_str(&screen.contents_between(row, from, row, to));
        if line != end.row && !screen.row_wrapped(row) {
            result.push('\n');
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use pyonji_protocol::transport::encode;

    use super::*;

    fn parser(rows: u16, cols: u16) -> vt100::Parser {
        vt100::Parser::new(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
            50,
        )
    }

    fn spot(row: i64, col: u16) -> Spot {
        Spot { row, col }
    }

    /// A client that applied every update shows what the server has, however
    /// the output was cut up and wherever it scrolled to.
    #[test]
    fn updates_add_up_to_the_screen() {
        let mut output = b"\x1b[31mred\x1b[m plain\r\n".to_vec();
        for line in 0..40 {
            output.extend(format!("\x1b[4{}mline {line} ", line % 8).bytes());
            output.extend("wide 世界 한글 e\u{301} 👨\u{200d}👩 and long enough to wrap".bytes());
            output.extend(b"\x1b[K\x1b[m\r\n");
        }
        output.extend(b"\x1b[2;5r\x1b[5;1H\n\nin region\x1b[2;1H\x1bM\x1bMback\x1b[r");
        output.extend("\x1b[3;4H世界\x1b[3;5Hx\x1b[1;7mbold inverse\x1b[2@\x1b[3P".bytes());
        output.extend(b"\x1b[?1049h\x1b[2Jfull screen\x1b[?25l\x1b[5 q\x1b[?1002h\x1b[?1006h");
        output.extend(b"\x1b[?1049l$ \x1b[3J done");
        for (rows, cols, chunk) in [(8, 23, 1), (8, 23, 7), (5, 80, 64), (30, 9, 300), (1, 1, 5)] {
            let mut vt = parser(rows, cols);
            let mut sent: Option<Screen> = None;
            let mut shown = Screen::default();
            for (step, chunk) in output.chunks(chunk).enumerate() {
                vt.process(chunk);
                let now = capture(vt.screen_mut(), step % 7, step as u64);
                if let Some(update) = now.diff(sent.as_ref()) {
                    let bytes = encode(&update);
                    shown.apply(&update);
                    assert!(bytes.len() < 400 + usize::from(rows) * usize::from(cols) * 9);
                }
                assert_eq!(shown, now);
                sent = Some(now);
            }
        }
    }

    #[test]
    fn a_typed_character_and_a_new_line_cost_next_to_nothing() {
        let mut vt = parser(50, 200);
        for line in 0..80 {
            vt.process(format!("{line} some output that fills part of the line\r\n").as_bytes());
        }
        let first = capture(vt.screen_mut(), 0, 1);
        vt.process(b"l");
        let typed = capture(vt.screen_mut(), 0, 2);
        let size = encode(&typed.diff(Some(&first)).unwrap()).len();
        assert!(size < 40, "{size}");
        vt.process(b"\r\nfile\r\n");
        let scrolled = capture(vt.screen_mut(), 0, 3);
        let size = encode(&scrolled.diff(Some(&typed)).unwrap()).len();
        assert!(size < 80, "{size}");
    }

    #[test]
    fn copies_lines_and_unicode() {
        let mut vt = parser(3, 20);
        vt.process("hello 世界\r\nsecond line".as_bytes());
        let copy = |start, end| text(vt.screen().clone(), start, end);
        assert_eq!(copy(spot(0, 1), spot(1, 5)), "ello 世界\nsecond");
        assert_eq!(copy(spot(0, 6), spot(0, 8)), "世界");
        assert_eq!(copy(spot(i64::MIN, 0), spot(i64::MAX, 0)), "hello 世界\nsecond line\n\n");
    }

    #[test]
    fn copies_soft_wraps_and_history() {
        let mut vt = parser(2, 5);
        vt.process(b"abcdefghij\r\nklmno\r\npqrst");
        assert_eq!(
            text(vt.screen().clone(), spot(-2, 0), spot(0, 4)),
            "abcdefghij\nklmno"
        );
    }
}
