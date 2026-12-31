//! What a client shows of a session, and the differences that keep it
//! current. Applying one is copying cells into place: no terminal emulation,
//! no history, nothing that has to be worked out.

use std::iter;

use serde::{Deserialize, Serialize};

/// Longer than any cell's text: one character and what combines with it.
const TEXT: usize = 22;
const CONTINUATION: u8 = 0x80;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CellColor {
    #[default]
    Default,
    Idx(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Style {
    pub fg: CellColor,
    pub bg: CellColor,
    /// Any of the constants below.
    pub flags: u8,
}

impl Style {
    pub const BOLD: u8 = 1;
    pub const DIM: u8 = 2;
    pub const ITALIC: u8 = 4;
    pub const UNDERLINE: u8 = 8;
    pub const INVERSE: u8 = 16;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    // Zero past the text, so equal cells are equal bytes.
    text: [u8; TEXT],
    len: u8,
    style: Style,
}

const _: () = assert!(size_of::<Cell>() == 32);

impl Cell {
    pub const BLANK: Self = Self::blank(Style {
        fg: CellColor::Default,
        bg: CellColor::Default,
        flags: 0,
    });

    const fn blank(style: Style) -> Self {
        Self {
            text: [0; TEXT],
            len: 0,
            style,
        }
    }

    /// A space is as blank as nothing at all.
    #[inline]
    pub fn new(text: &str, style: Style) -> Self {
        let mut cell = Self::blank(style);
        if let [byte] = text.as_bytes() {
            // Nearly every cell there is.
            if *byte != b' ' {
                cell.text[0] = *byte;
                cell.len = 1;
            }
        } else if text.len() <= TEXT {
            cell.text[..text.len()].copy_from_slice(text.as_bytes());
            cell.len = text.len() as u8;
        }
        cell
    }

    /// The second half of a wide character.
    pub fn continuation(style: Style) -> Self {
        Self {
            len: CONTINUATION,
            ..Self::blank(style)
        }
    }

    /// Empty for blank cells and the second halves of wide characters.
    #[inline]
    pub fn contents(&self) -> &str {
        let len = usize::from(self.len & !CONTINUATION);
        str::from_utf8(&self.text[..len]).unwrap_or_default()
    }

    #[inline]
    pub fn is_wide_continuation(&self) -> bool {
        self.len & CONTINUATION != 0
    }

    #[inline]
    pub fn fgcolor(&self) -> CellColor {
        self.style.fg
    }

    #[inline]
    pub fn bgcolor(&self) -> CellColor {
        self.style.bg
    }

    #[inline]
    pub fn bold(&self) -> bool {
        self.style.flags & Style::BOLD != 0
    }

    #[inline]
    pub fn inverse(&self) -> bool {
        self.style.flags & Style::INVERSE != 0
    }

    #[inline]
    fn single_char(&self) -> Option<char> {
        if self.len == 1 {
            return Some(self.text[0].into());
        }
        let mut chars = self.contents().chars();
        chars.next().filter(|_| chars.next().is_none())
    }
}

impl std::fmt::Debug for Cell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.contents())?;
        if self.is_wide_continuation() {
            f.write_str("+")?;
        }
        if self.style != Style::default() {
            write!(f, "{:?}", self.style)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Bar,
}

/// Which mouse events the program asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseMode {
    #[default]
    None,
    Press,
    PressRelease,
    ButtonMotion,
    AnyMotion,
}

/// Everything about a screen but its cells.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// Row and column. Just past the last column while a wrap is pending.
    pub cursor: (u16, u16),
    pub cursor_shape: CursorShape,
    pub cursor_hidden: bool,
    pub alternate_screen: bool,
    pub application_cursor: bool,
    pub mouse_mode: MouseMode,
    /// The program understands SGR mouse reports.
    pub mouse_sgr: bool,
    /// How many lines this client has scrolled back.
    pub scrollback: u32,
    /// Changes whenever the program prints or the session is resized: line
    /// numbers taken before that may mean other text now.
    pub revision: u64,
}

/// The cells a client shows, which may be scrolled back into the history the
/// server keeps.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Screen {
    /// Each as long as the screen is wide.
    rows: Vec<Vec<Cell>>,
    cols: u16,
    pub status: Status,
}

impl Screen {
    pub fn blank(rows: u16, cols: u16) -> Self {
        Self {
            rows: vec![vec![Cell::BLANK; cols.into()]; rows.into()],
            cols,
            status: Status::default(),
        }
    }

    /// Rows and columns.
    pub fn size(&self) -> (u16, u16) {
        (self.rows.len() as u16, self.cols)
    }

    #[inline]
    pub fn row_cells(&self, row: u16) -> Option<&[Cell]> {
        self.rows.get(usize::from(row)).map(Vec::as_slice)
    }

    pub fn row_cells_mut(&mut self, row: u16) -> Option<&mut [Cell]> {
        self.rows.get_mut(usize::from(row)).map(Vec::as_mut_slice)
    }

    pub fn cell(&self, row: u16, col: u16) -> Option<&Cell> {
        self.row_cells(row)?.get(usize::from(col))
    }

    /// What turns `old` into this screen, unless nothing does. Without an
    /// `old` one the update stands on its own.
    pub fn diff(&self, old: Option<&Self>) -> Option<Update> {
        let old = old.filter(|old| old.size() == self.size());
        if old == Some(self) {
            return None;
        }
        let (rows, cols) = self.size();
        let mut update = Update {
            rows,
            cols,
            reset: old.is_none(),
            status: self.status,
            shift: 0,
            shifted: vec![],
            changes: vec![],
        };
        let blank = vec![Cell::BLANK; cols.into()];
        let shift = old.map_or(0, |old| self.find_shift(old));
        update.shift = shift as i32;
        for (row, new) in (0..rows).zip(&self.rows) {
            let before = old.map_or(&blank, |old| &old.rows[usize::from(row)]);
            if new == before {
                continue;
            }
            let source = old
                .filter(|_| shift != 0)
                .zip(usize::from(row).checked_add_signed(shift))
                .and_then(|(old, source)| old.rows.get(source));
            if source == Some(new) {
                match update.shifted.last_mut() {
                    Some((first, count)) if *first + *count == row => *count += 1,
                    _ => update.shifted.push((row, 1)),
                }
            } else {
                diff_row(row, before, new, &mut update.changes);
            }
        }
        Some(update)
    }

    /// How far below its place most of what changed was before: scrolling,
    /// of the whole screen or a part of it, moves rows by one distance.
    fn find_shift(&self, old: &Self) -> isize {
        let changed: Vec<_> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(row, cells)| {
                old.rows[*row] != **cells && cells.iter().any(|cell| *cell != Cell::BLANK)
            })
            .collect();
        // Compared by a checksum first: this looks at every pair of rows.
        let sums: Vec<u64> = old.rows.iter().map(|row| checksum(row)).collect();
        let height = self.rows.len();
        let mut votes = vec![0u32; height * 2];
        for (row, cells) in changed {
            let sum = checksum(cells);
            for (source, _) in sums.iter().enumerate().filter(|(_, other)| **other == sum) {
                votes[height + source - row] += 1;
            }
        }
        // Of equals the shortest, as repeated lines match at many.
        let best = (0..votes.len())
            .max_by_key(|&at| (votes[at], std::cmp::Reverse(at.abs_diff(height))))
            .filter(|&at| votes[at] > 0);
        best.map_or(0, |at| at as isize - height as isize)
    }

    pub fn apply(&mut self, update: &Update) {
        if update.reset || self.size() != (update.rows, update.cols) {
            *self = Self::blank(update.rows, update.cols);
        }
        self.status = update.status;
        let shift = update.shift as isize;
        let targets = update
            .shifted
            .iter()
            .flat_map(|&(first, count)| (0..count).map(move |row| usize::from(first) + usize::from(row)));
        // Away from where the rows come from, so none is overwritten before
        // it has been copied.
        if shift > 0 {
            targets.for_each(|row| self.copy_row(row, shift));
        } else {
            targets.rev().for_each(|row| self.copy_row(row, shift));
        }
        for change in &update.changes {
            let Some(mut cells) = self
                .row_cells_mut(change.row)
                .and_then(|row| row.get_mut(usize::from(change.col)..))
            else {
                continue;
            };
            for run in &change.runs {
                let written = run.write(cells);
                cells = &mut cells[written..];
            }
        }
    }

    fn copy_row(&mut self, row: usize, shift: isize) {
        if let Some(source) = row.checked_add_signed(shift)
            && let Ok([row, source]) = self.rows.get_disjoint_mut([row, source])
        {
            row.copy_from_slice(source);
        }
    }
}

fn checksum(cells: &[Cell]) -> u64 {
    // FNV over the text, which is nearly always enough to tell rows apart.
    // Mistaking two for equal costs a few bytes; the cells are compared too.
    cells.iter().fold(0xcbf2_9ce4_8422_2325, |sum, cell| {
        let [a, b, c, d, ..] = cell.text;
        (sum ^ u64::from(u32::from_le_bytes([a, b, c, d]))).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Turns one screen into another of the same size.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Update {
    pub rows: u16,
    pub cols: u16,
    /// Start from a blank screen rather than the last one.
    pub reset: bool,
    pub status: Status,
    /// How far below its place each of the `shifted` rows was, if positive.
    shift: i32,
    /// First row and count.
    shifted: Vec<(u16, u16)>,
    /// Applied after the rows have moved.
    changes: Vec<Change>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Change {
    row: u16,
    col: u16,
    runs: Vec<Run>,
}

/// Neighbouring cells in one style.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Run {
    style: Style,
    text: Text,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Text {
    Blank(u16),
    /// A cell for each character.
    Narrow(String),
    /// Two cells for each character, the second in the default style.
    Wide(String),
    /// One cell of several characters.
    Cluster(String),
    /// The second half of a wide character on its own.
    Continuation,
}

/// Equal cells that cost less to send again than to skip.
const GAP: usize = 6;
/// Blank cells that cost less as a run of their own than as spaces.
const BLANKS: usize = 6;

fn diff_row(row: u16, old: &[Cell], new: &[Cell], changes: &mut Vec<Change>) {
    let mut from = 0;
    while let Some(start) = (from..new.len()).find(|&col| old[col] != new[col]) {
        let mut end = start + 1;
        let mut col = end;
        while col < new.len() && col - end < GAP {
            if old[col] != new[col] {
                end = col + 1;
            }
            col += 1;
        }
        changes.push(Change {
            row,
            col: start as u16,
            runs: runs(&new[start..end]),
        });
        from = end;
    }
}

fn runs(mut cells: &[Cell]) -> Vec<Run> {
    let mut runs = vec![];
    while let [first, ..] = cells {
        let (text, len) = run(cells);
        runs.push(Run {
            style: first.style,
            text,
        });
        cells = &cells[len..];
    }
    runs
}

/// The run `cells` begin with and how many of them it covers.
fn run(cells: &[Cell]) -> (Text, usize) {
    let style = cells[0].style;
    let blanks = |cells: &[Cell]| {
        let blank = Cell::blank(style);
        cells.iter().take_while(|cell| **cell == blank).count()
    };
    let continuation = Cell::continuation(Style::default());
    let is_wide = |at: usize| cells.get(at + 1) == Some(&continuation);
    let char_at = |at: usize| {
        cells
            .get(at)
            .filter(|cell| cell.style == style)
            .and_then(Cell::single_char)
    };

    if cells[0].is_wide_continuation() {
        return (Text::Continuation, 1);
    }
    if cells[0].len == 0 {
        let blanks = blanks(cells);
        if blanks > BLANKS || blanks == cells.len() {
            return (Text::Blank(blanks as u16), blanks);
        }
    } else if cells[0].single_char().is_none() {
        return (Text::Cluster(cells[0].contents().into()), 1);
    }
    let mut text = String::new();
    let mut len = 0;
    if cells[0].len != 0 && is_wide(0) {
        while let Some(char) = char_at(len).filter(|_| is_wide(len)) {
            text.push(char);
            len += 2;
        }
        return (Text::Wide(text), len);
    }
    while len < cells.len() {
        let blanks = blanks(&cells[len..]);
        if blanks > BLANKS {
            break;
        }
        if blanks > 0 {
            text.extend(iter::repeat_n(' ', blanks));
            len += blanks;
        } else if let Some(char) = char_at(len).filter(|_| !is_wide(len)) {
            text.push(char);
            len += 1;
        } else {
            break;
        }
    }
    (Text::Narrow(text), len)
}

impl Run {
    /// Fills the start of `cells` and returns how many that were.
    fn write(&self, cells: &mut [Cell]) -> usize {
        let blank = Cell::blank(self.style);
        match &self.text {
            Text::Blank(count) => {
                let count = usize::from(*count).min(cells.len());
                cells[..count].fill(blank);
                count
            }
            Text::Narrow(text) if text.is_ascii() => {
                let count = text.len().min(cells.len());
                for (cell, byte) in cells.iter_mut().zip(text.bytes()) {
                    *cell = blank;
                    if byte != b' ' {
                        cell.text[0] = byte;
                        cell.len = 1;
                    }
                }
                count
            }
            Text::Narrow(text) => {
                let mut count = 0;
                for (cell, char) in cells.iter_mut().zip(text.chars()) {
                    *cell = Cell::new(char.encode_utf8(&mut [0; 4]), self.style);
                    count += 1;
                }
                count
            }
            Text::Wide(text) => {
                let mut count = 0;
                for (pair, char) in cells.as_chunks_mut::<2>().0.iter_mut().zip(text.chars()) {
                    *pair = [
                        Cell::new(char.encode_utf8(&mut [0; 4]), self.style),
                        Cell::continuation(Style::default()),
                    ];
                    count += 2;
                }
                count
            }
            Text::Cluster(_) | Text::Continuation => {
                let Some(cell) = cells.first_mut() else {
                    return 0;
                };
                *cell = match &self.text {
                    Text::Cluster(text) => Cell::new(text, self.style),
                    _ => Cell::continuation(self.style),
                };
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(lines: &[&str]) -> Screen {
        let mut screen = Screen::blank(lines.len() as u16, 20);
        for (row, line) in (0..).zip(lines) {
            for (cell, char) in screen.row_cells_mut(row).unwrap().iter_mut().zip(line.chars()) {
                *cell = Cell::new(char.encode_utf8(&mut [0; 4]), Style::default());
            }
        }
        screen
    }

    fn check(old: &Screen, new: &Screen) -> Update {
        let update = new.diff(Some(old)).unwrap();
        let mut copy = old.clone();
        copy.apply(&update);
        assert_eq!(copy, *new);
        update
    }

    #[test]
    fn only_what_changed_is_sent() {
        let old = screen(&["one", "two words here", "three"]);
        assert_eq!(old.diff(Some(&old)), None);
        let new = screen(&["one", "two woods here", "three"]);
        let update = check(&old, &new);
        let [change] = &update.changes[..] else {
            panic!("{update:?}");
        };
        assert_eq!((change.row, change.col), (1, 6));
        assert_eq!(change.runs.len(), 1);
        assert_eq!(change.runs[0].text, Text::Narrow("o".into()));
    }

    #[test]
    fn scrolled_rows_move_instead_of_being_sent_again() {
        let old = screen(&["top", "a", "b", "c", "d", "bottom"]);
        let up = check(&old, &screen(&["top", "b", "c", "d", "new", "bottom"]));
        assert_eq!((up.shift, &up.shifted[..]), (1, &[(1, 3)][..]));
        assert_eq!(up.changes.len(), 1);
        let down = check(&old, &screen(&["top", "x", "y", "a", "b", "bottom"]));
        assert_eq!((down.shift, &down.shifted[..]), (-2, &[(3, 2)][..]));
        assert_eq!(down.changes.len(), 2);
    }

    #[test]
    fn another_size_starts_over() {
        let new = screen(&["one", "two"]);
        assert!(check(&screen(&["one"]), &new).reset);
        let mut copy = screen(&["stale", "stale"]);
        copy.apply(&new.diff(None).unwrap());
        assert_eq!(copy, new);
    }
}
