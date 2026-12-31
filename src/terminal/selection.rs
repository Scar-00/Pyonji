//! Pane-local text ranges, anchored to scrollback rather than viewport rows.

use std::ops::RangeInclusive;

use pyonji_protocol::{Cell, Screen, Spot};

#[derive(Clone, Debug)]
pub struct Selection {
    anchor: Spot,
    end: Spot,
}

impl Selection {
    pub fn new(screen: &Screen, row: u16, col: u16) -> Self {
        let anchor = Self::spot(screen, row, col);
        Self {
            anchor,
            end: anchor,
        }
    }

    pub fn extend(&mut self, screen: &Screen, row: u16, col: u16) {
        self.end = Self::spot(screen, row, col);
    }

    fn spot(screen: &Screen, row: u16, col: u16) -> Spot {
        let col = if screen
            .cell(row, col)
            .is_some_and(Cell::is_wide_continuation)
        {
            col.saturating_sub(1)
        } else {
            col
        };
        Spot {
            row: i64::from(row) - i64::from(screen.status.scrollback),
            col,
        }
    }

    /// The first and last cell selected.
    pub fn range(&self) -> (Spot, Spot) {
        (self.anchor.min(self.end), self.anchor.max(self.end))
    }

    /// The columns selected in visible row `row`, if any. The second half of
    /// a wide character is selected with its first: test it as `col - 1`.
    /// Worked out once per row, so drawing needn't test every cell.
    pub fn columns(&self, screen: &Screen, row: u16) -> Option<RangeInclusive<u16>> {
        let row = i64::from(row) - i64::from(screen.status.scrollback);
        let (start, end) = self.range();
        if row < start.row || row > end.row {
            return None;
        }
        let first = if row == start.row { start.col } else { 0 };
        let last = if row == end.row { end.col } else { u16::MAX };
        Some(first..=last)
    }
}

#[cfg(test)]
mod tests {
    use pyonji_protocol::{Cell, Screen, Spot, Style};

    use super::Selection;

    #[test]
    fn a_wide_character_is_selected_whole() {
        let mut screen = Screen::blank(3, 20);
        let row = screen.row_cells_mut(0).unwrap();
        row[6] = Cell::new("世", Style::default());
        row[7] = Cell::continuation(Style::default());
        let mut wide = Selection::new(&screen, 0, 7);
        wide.extend(&screen, 0, 9);
        assert_eq!(wide.columns(&screen, 0), Some(6..=9));
        assert_eq!(wide.columns(&screen, 1), None);
        let mut reversed = Selection::new(&screen, 0, 9);
        reversed.extend(&screen, 0, 7);
        assert_eq!(reversed.range(), wide.range());
    }

    #[test]
    fn a_selection_stays_with_its_text_while_scrolling() {
        let mut screen = Screen::blank(2, 5);
        screen.status.scrollback = 2;
        let mut selection = Selection::new(&screen, 0, 0);
        screen.status.scrollback = 0;
        selection.extend(&screen, 0, 4);
        assert_eq!(
            selection.range(),
            (Spot { row: -2, col: 0 }, Spot { row: 0, col: 4 })
        );
        screen.status.scrollback = 1;
        assert_eq!(selection.columns(&screen, 0), Some(0..=u16::MAX));
        assert_eq!(selection.columns(&screen, 1), Some(0..=4));
        screen.status.scrollback = 0;
        assert_eq!(selection.columns(&screen, 0), Some(0..=4));
        assert_eq!(selection.columns(&screen, 1), None);
    }
}
