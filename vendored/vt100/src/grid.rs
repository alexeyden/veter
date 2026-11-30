use crate::term::BufWrite as _;

#[derive(Clone, Debug)]
pub struct Grid {
    size: Size,
    pos: Pos,
    saved_pos: Pos,
    rows: Vec<crate::row::Row>,
    scroll_top: u16,
    scroll_bottom: u16,
    origin_mode: bool,
    saved_origin_mode: bool,
    scrollback: std::collections::VecDeque<crate::row::Row>,
    scrollback_len: usize,
    scrollback_offset: usize,
    /// Monotonic count of lines scrolled off the top of the live grid
    /// (full-screen scrolls only, not scroll-region scrolls). A
    /// runtime-only signal for the PRT activity heuristic — never
    /// serialized; reset to 0 on construction and snapshot restore.
    scroll_committed: u64,
    /// Absolute scrollback line index of the live grid's first row,
    /// where line 0 is the first row this grid ever displayed. Moves
    /// +1 per line scrolled off the top (same sites as
    /// `scroll_committed`), +k when a vertical shrink pushes k top
    /// rows into scrollback, -k when a vertical grow pulls k rows back
    /// out. Scroll-region scrolls are excluded — they don't move the
    /// screen relative to scrollback.
    ///
    /// This is the coordinate space VGE elements and Scrollback-anchored
    /// PRT portals pin themselves to, so unlike `scroll_committed` it
    /// *is* serialized: a restored snapshot has to keep anchoring
    /// those objects to the same text lines.
    top_of_live_screen: i64,
}

impl Grid {
    pub fn new(size: Size, scrollback_len: usize) -> Self {
        Self {
            size,
            pos: Pos::default(),
            saved_pos: Pos::default(),
            rows: vec![],
            scroll_top: 0,
            scroll_bottom: size.rows - 1,
            origin_mode: false,
            saved_origin_mode: false,
            scrollback: std::collections::VecDeque::new(),
            scrollback_len,
            scrollback_offset: 0,
            scroll_committed: 0,
            top_of_live_screen: 0,
        }
    }

    /// Monotonic count of lines scrolled off the top of the live grid.
    /// See the field doc; used by the PRT activity heuristic.
    pub fn scroll_committed(&self) -> u64 {
        self.scroll_committed
    }

    /// Absolute scrollback line index of the live grid's first row.
    /// See the field doc; this is what VGE elements and Scrollback
    /// portals anchor against.
    pub fn top_of_live_screen(&self) -> i64 {
        self.top_of_live_screen
    }

    /// Number of rows currently held in the scrollback ring. Distinct
    /// from `scrollback_len` (the configured capacity) and
    /// `scrollback_offset` (the user's scroll position).
    pub fn scrollback_fill(&self) -> usize {
        self.scrollback.len()
    }

    pub fn allocate_rows(&mut self) {
        if self.rows.is_empty() {
            self.rows.extend(
                std::iter::repeat_with(|| {
                    crate::row::Row::new(self.size.cols)
                })
                .take(usize::from(self.size.rows)),
            );
        }
    }

    fn new_row(&self) -> crate::row::Row {
        crate::row::Row::new(self.size.cols)
    }

    pub fn clear(&mut self) {
        self.pos = Pos::default();
        self.saved_pos = Pos::default();
        for row in self.drawing_rows_mut() {
            row.clear(crate::attrs::Attrs::default());
        }
        self.scroll_top = 0;
        self.scroll_bottom = self.size.rows - 1;
        self.origin_mode = false;
        self.saved_origin_mode = false;
    }

    /// Drop every row from the saved scrollback buffer without
    /// touching the live drawing rows or cursor state. Implements the
    /// xterm "Erase Saved Lines" sequence (`ESC [ 3 J`).
    pub fn clear_scrollback(&mut self) {
        self.scrollback.clear();
        self.scrollback_offset = 0;
    }

    pub(crate) fn serialize_binary(&self, w: &mut crate::snapshot::Writer) {
        w.u16(self.size.rows);
        w.u16(self.size.cols);
        w.u16(self.pos.row);
        w.u16(self.pos.col);
        w.u16(self.saved_pos.row);
        w.u16(self.saved_pos.col);
        w.u16(self.scroll_top);
        w.u16(self.scroll_bottom);
        w.bool(self.origin_mode);
        w.bool(self.saved_origin_mode);

        w.varu(self.rows.len() as u64);
        for row in &self.rows {
            row.serialize_binary(w);
        }

        w.varu(self.scrollback_len as u64);
        w.varu(self.scrollback.len() as u64);
        for row in &self.scrollback {
            row.serialize_binary(w);
        }
        w.varu(self.scrollback_offset as u64);
        w.i64(self.top_of_live_screen);
    }

    pub(crate) fn deserialize_binary(
        r: &mut crate::snapshot::Reader,
    ) -> Result<Self, crate::snapshot::SnapshotError> {
        let size = Size {
            rows: r.u16()?,
            cols: r.u16()?,
        };
        let pos = Pos {
            row: r.u16()?,
            col: r.u16()?,
        };
        let saved_pos = Pos {
            row: r.u16()?,
            col: r.u16()?,
        };
        let scroll_top = r.u16()?;
        let scroll_bottom = r.u16()?;
        let origin_mode = r.bool()?;
        let saved_origin_mode = r.bool()?;

        // Everything above is a bare field read; nothing has been
        // validated yet. These bytes arrive over SSH from a build we
        // don't control, and the fields below are load-bearing
        // invariants for every index in this module — a cursor outside
        // the grid, or a row shorter than `cols`, panics on the next
        // printed character rather than here. Check them while we can
        // still return an error.
        if size.rows == 0 || size.cols == 0 {
            return Err(crate::snapshot::SnapshotError::bad_payload(
                "grid snapshot has a zero dimension",
            ));
        }
        // After writing to the last cell, col == cols records that
        // the next printable character should wrap. Saving the cursor
        // can preserve that same pending-wrap position.
        if pos.row >= size.rows
            || pos.col > size.cols
            || saved_pos.row >= size.rows
            || saved_pos.col > size.cols
        {
            return Err(crate::snapshot::SnapshotError::bad_payload(
                "grid snapshot cursor is outside the grid",
            ));
        }
        if scroll_top > scroll_bottom || scroll_bottom >= size.rows {
            return Err(crate::snapshot::SnapshotError::bad_payload(
                "grid snapshot scroll region is outside the grid",
            ));
        }

        let n = r.varu()? as usize;
        // Bounded by the payload as well as by `u16`, so an absurd
        // count can't abort the process inside `with_capacity`.
        if n > u16::MAX as usize || n > r.remaining() {
            return Err(crate::snapshot::SnapshotError::bad_payload(
                "implausible grid row count",
            ));
        }
        let mut rows = Vec::with_capacity(n);
        for _ in 0..n {
            rows.push(crate::row::Row::deserialize_binary(r)?);
        }
        // Rows are allocated lazily, so an empty `rows` is the legal
        // "not yet drawn to" state. Anything else must match the grid
        // it claims to be.
        if !rows.is_empty() {
            if rows.len() != usize::from(size.rows) {
                return Err(crate::snapshot::SnapshotError::bad_payload(
                    "grid snapshot row count disagrees with its own size",
                ));
            }
            if rows
                .iter()
                .any(|row| row.cells_slice().len() != usize::from(size.cols))
            {
                return Err(crate::snapshot::SnapshotError::bad_payload(
                    "grid snapshot row is not `cols` cells wide",
                ));
            }
        }

        let scrollback_len = r.varu()? as usize;
        let sb_count = r.varu()? as usize;
        if sb_count > r.remaining() {
            return Err(crate::snapshot::SnapshotError::bad_payload(
                "implausible scrollback row count",
            ));
        }
        let mut scrollback = std::collections::VecDeque::with_capacity(sb_count);
        for _ in 0..sb_count {
            scrollback.push_back(crate::row::Row::deserialize_binary(r)?);
        }
        let scrollback_offset = r.varu()? as usize;
        if scrollback_offset > scrollback.len() {
            return Err(crate::snapshot::SnapshotError::bad_payload(
                "grid snapshot scrollback offset is past its scrollback",
            ));
        }
        let top_of_live_screen = r.i64()?;

        Ok(Self {
            size,
            pos,
            saved_pos,
            rows,
            scroll_top,
            scroll_bottom,
            origin_mode,
            saved_origin_mode,
            scrollback,
            scrollback_len,
            scrollback_offset,
            scroll_committed: 0,
            top_of_live_screen,
        })
    }

    pub fn size(&self) -> Size {
        self.size
    }

    pub fn set_size(&mut self, size: Size) {
        // Vertical resize follows xterm when no scroll region is set:
        // shrinking pushes top rows into scrollback so the cursor row
        // survives instead of truncating the bottom of the grid, and
        // growing pulls rows back out. Each moved row adjusts
        // `top_of_live_screen` so scrollback-anchored consumers stay
        // aligned.
        // With an active scroll region (or before the rows are lazily
        // allocated) the legacy truncate/extend behavior applies.
        // Same when there is no scrollback to push into (the alternate
        // grid is always constructed with `scrollback_len: 0`): without
        // it a shrink would delete top rows outright, keyed off wherever
        // the cursor happens to sit — meaningless for a full-screen
        // program's own cursor-relative redraw, which expects a resize
        // to change geometry only and leave existing content in place
        // until it repaints. Legacy truncate/extend doesn't reflow
        // anything either, so it can't corrupt such a redraw.
        if !self.rows.is_empty()
            && !self.scroll_region_active()
            && self.scrollback_len > 0
        {
            if size.rows < self.size.rows {
                let keep = usize::from(size.rows);
                let push = usize::from(self.pos.row + 1).saturating_sub(keep);
                for _ in 0..push {
                    let row = self.rows.remove(0);
                    self.top_of_live_screen += 1;
                    if self.scrollback_len > 0 {
                        self.scrollback.push_back(row);
                        while self.scrollback.len() > self.scrollback_len {
                            self.scrollback.pop_front();
                        }
                    }
                    // Same viewport-stability rule as `scroll_up`: a
                    // scrolled-back view keeps showing the same lines.
                    if self.scrollback_offset > 0 {
                        self.scrollback_offset =
                            self.scrollback.len().min(self.scrollback_offset + 1);
                    }
                }
                self.pos.row -= push as u16;
                self.saved_pos.row = self.saved_pos.row.saturating_sub(push as u16);
            } else if size.rows > self.size.rows {
                let grow = usize::from(size.rows - self.size.rows);
                let pull = grow.min(self.scrollback.len());
                for _ in 0..pull {
                    let row = self.scrollback.pop_back().unwrap();
                    self.rows.insert(0, row);
                    self.top_of_live_screen -= 1;
                    if self.scrollback_offset > 0 {
                        self.scrollback_offset -= 1;
                    }
                }
                self.pos.row += pull as u16;
                self.saved_pos.row =
                    self.saved_pos.row.saturating_add(pull as u16);
            }
            self.scrollback_offset =
                self.scrollback_offset.min(self.scrollback.len());
        }

        if size.cols != self.size.cols {
            for row in &mut self.rows {
                row.wrap(false);
            }
        }

        if self.scroll_bottom == self.size.rows - 1 {
            self.scroll_bottom = size.rows - 1;
        }

        self.size = size;
        for row in &mut self.rows {
            row.resize(size.cols, crate::Cell::new());
        }
        self.rows.resize(usize::from(size.rows), self.new_row());

        if self.scroll_bottom >= size.rows {
            self.scroll_bottom = size.rows - 1;
        }
        if self.scroll_bottom < self.scroll_top {
            self.scroll_top = 0;
        }

        self.row_clamp_top(false);
        self.row_clamp_bottom(false);
        self.col_clamp();

        if self.saved_pos.row > self.size.rows - 1 {
            self.saved_pos.row = self.size.rows - 1;
        }
        if self.saved_pos.col > self.size.cols - 1 {
            self.saved_pos.col = self.size.cols - 1;
        }
    }

    pub fn pos(&self) -> Pos {
        self.pos
    }

    pub fn set_pos(&mut self, mut pos: Pos) {
        if self.origin_mode {
            pos.row = pos.row.saturating_add(self.scroll_top);
        }
        self.pos = pos;
        self.row_clamp_top(self.origin_mode);
        self.row_clamp_bottom(self.origin_mode);
        self.col_clamp();
    }

    /// DECSTR resets the DECSC slot to the home position without
    /// touching the live cursor.
    pub fn reset_saved_cursor(&mut self) {
        self.saved_pos = Pos { row: 0, col: 0 };
        self.saved_origin_mode = false;
    }

    pub fn save_cursor(&mut self) {
        self.saved_pos = self.pos;
        self.saved_origin_mode = self.origin_mode;
    }

    pub fn restore_cursor(&mut self) {
        self.pos = self.saved_pos;
        self.origin_mode = self.saved_origin_mode;
    }

    /// Iterate the saved scrollback rows, oldest first. Excludes
    /// the rows currently on the visible grid. Used by inline tests
    /// and external consumers that want to inspect scrollback
    /// without going through the snapshot path.
    #[allow(dead_code)]
    pub fn scrollback_rows(&self) -> impl Iterator<Item = &crate::row::Row> {
        self.scrollback.iter()
    }

    /// Offset from the live grid's first row to the bottom-most row
    /// whose text contains `needle`, or `None` if no row does.
    ///
    /// A live row gives `0..rows`; a row still held in the scrollback
    /// ring gives a negative offset, `-1` being the row immediately
    /// above the live grid. Added to
    /// [`top_of_live_screen`](Self::top_of_live_screen) it is the
    /// matched row's absolute line index, which is the coordinate space
    /// scrollback-anchored consumers pin themselves to.
    ///
    /// The live rows are searched first and win outright: an
    /// application that reprints its token every frame must anchor to
    /// the copy on screen, not to an older one that has scrolled away.
    ///
    /// Read-only, and deliberately independent of `scrollback_offset`
    /// — where the *user* has scrolled to is a property of the view and
    /// must not change which row a marker names.
    ///
    /// Matching does not cross row boundaries, so a needle long enough
    /// to soft-wrap can never be found; callers keep their markers
    /// short.
    pub fn last_row_offset_containing(&self, needle: &str) -> Option<i64> {
        self.last_row_offset_containing_from(needle, i64::MIN)
    }

    /// [`last_row_offset_containing`](Self::last_row_offset_containing),
    /// but examining only rows at offset `>= min_offset` and giving up
    /// as soon as the walk passes below it.
    ///
    /// The bound is what makes re-resolving a marker every chunk
    /// affordable. A caller that only cares whether a *newer* copy of
    /// the marker has appeared knows two floors — the row its answer
    /// already sits on, and the oldest row written since it last asked
    /// — and below the higher of them there is nothing it could learn.
    /// Without the bound each such question costs a walk of the whole
    /// scrollback, most of it re-reading rows that cannot have changed.
    pub fn last_row_offset_containing_from(
        &self,
        needle: &str,
        min_offset: i64,
    ) -> Option<i64> {
        if needle.is_empty() {
            return None;
        }
        let mut buf = String::new();
        let mut contains = |row: &crate::row::Row| {
            buf.clear();
            // Full width rather than `self.size.cols`: a scrollback row
            // predating a width change keeps the width it was written
            // at, and `write_contents` stops at the row's own end.
            row.write_contents(&mut buf, 0, u16::MAX, false);
            buf.contains(needle)
        };
        // Counts down through the live rows to 0, then straight on into
        // the negatives — the ring's last row is the one above row 0.
        let mut offset = i64::try_from(self.rows.len()).unwrap_or(i64::MAX);
        for row in self.rows.iter().rev() {
            offset -= 1;
            if offset < min_offset {
                return None;
            }
            if contains(row) {
                return Some(offset);
            }
        }
        for row in self.scrollback.iter().rev() {
            offset -= 1;
            if offset < min_offset {
                return None;
            }
            if contains(row) {
                return Some(offset);
            }
        }
        None
    }

    pub fn visible_rows(&self) -> impl Iterator<Item = &crate::row::Row> {
        self.visible_rows_at(self.scrollback_offset)
    }

    /// [`visible_rows`](Self::visible_rows), but reading the grid as if
    /// the scroll offset were `offset` rather than the grid's own.
    ///
    /// This is what lets two PRT views share one buffer at different
    /// scroll positions: the offset is a property of the *view*, not of
    /// the grid, so the read path takes it as an argument. A shared
    /// buffer leaves its own `scrollback_offset` at 0 (always live) and
    /// every view reads through here.
    ///
    /// `offset` is clamped to the ring's fill, so an out-of-range value
    /// reads the oldest available rows rather than underflowing the
    /// `skip` below.
    pub fn visible_rows_at(
        &self,
        offset: usize,
    ) -> impl Iterator<Item = &crate::row::Row> {
        let scrollback_len = self.scrollback.len();
        let offset = offset.min(scrollback_len);
        let rows_len = self.rows.len();
        self.scrollback
            .iter()
            .skip(scrollback_len - offset)
            // when offset > rows_len (e.g. rows = 3,
            // scrollback_len = 10, offset = 9) the skip(10 - 9)
            // will take 9 rows instead of 3. we need to set
            // the upper bound to rows_len (e.g. 3)
            .take(rows_len)
            // same for rows_len - offset (e.g. 3 - 9).
            // it'll panic with overflow. we have to saturate the subtraction.
            .chain(self.rows.iter().take(rows_len.saturating_sub(offset)))
    }

    pub fn drawing_rows(&self) -> impl Iterator<Item = &crate::row::Row> {
        self.rows.iter()
    }

    pub fn drawing_rows_mut(
        &mut self,
    ) -> impl Iterator<Item = &mut crate::row::Row> {
        self.rows.iter_mut()
    }

    pub fn visible_row(&self, row: u16) -> Option<&crate::row::Row> {
        self.visible_rows().nth(usize::from(row))
    }

    /// [`visible_row`](Self::visible_row) at an explicit view offset.
    pub fn visible_row_at(
        &self,
        offset: usize,
        row: u16,
    ) -> Option<&crate::row::Row> {
        self.visible_rows_at(offset).nth(usize::from(row))
    }

    pub fn drawing_row(&self, row: u16) -> Option<&crate::row::Row> {
        self.drawing_rows().nth(usize::from(row))
    }

    pub fn drawing_row_mut(
        &mut self,
        row: u16,
    ) -> Option<&mut crate::row::Row> {
        self.drawing_rows_mut().nth(usize::from(row))
    }

    pub fn current_row_mut(&mut self) -> &mut crate::row::Row {
        self.drawing_row_mut(self.pos.row)
            // we assume self.pos.row is always valid
            .unwrap()
    }

    pub fn visible_cell(&self, pos: Pos) -> Option<&crate::Cell> {
        self.visible_row(pos.row).and_then(|r| r.get(pos.col))
    }

    /// [`visible_cell`](Self::visible_cell) at an explicit view offset.
    pub fn visible_cell_at(
        &self,
        offset: usize,
        pos: Pos,
    ) -> Option<&crate::Cell> {
        self.visible_row_at(offset, pos.row)
            .and_then(|r| r.get(pos.col))
    }

    pub fn drawing_cell(&self, pos: Pos) -> Option<&crate::Cell> {
        self.drawing_row(pos.row).and_then(|r| r.get(pos.col))
    }

    pub fn drawing_cell_mut(&mut self, pos: Pos) -> Option<&mut crate::Cell> {
        self.drawing_row_mut(pos.row)
            .and_then(|r| r.get_mut(pos.col))
    }

    pub fn scrollback_len(&self) -> usize {
        self.scrollback_len
    }

    pub fn scrollback(&self) -> usize {
        self.scrollback_offset
    }

    pub fn set_scrollback(&mut self, rows: usize) {
        self.scrollback_offset = rows.min(self.scrollback.len());
    }

    pub fn write_contents(&self, contents: &mut String) {
        let mut wrapping = false;
        for row in self.visible_rows() {
            row.write_contents(contents, 0, self.size.cols, wrapping);
            if !row.wrapped() {
                contents.push('\n');
            }
            wrapping = row.wrapped();
        }

        while contents.ends_with('\n') {
            contents.truncate(contents.len() - 1);
        }
    }

    pub fn write_contents_formatted(
        &self,
        contents: &mut Vec<u8>,
    ) -> crate::attrs::Attrs {
        crate::term::ClearAttrs.write_buf(contents);
        crate::term::ClearScreen.write_buf(contents);

        let mut prev_attrs = crate::attrs::Attrs::default();
        let mut prev_pos = Pos::default();
        let mut wrapping = false;
        for (i, row) in self.visible_rows().enumerate() {
            // we limit the number of cols to a u16 (see Size), so
            // visible_rows() can never return more rows than will fit
            let i = i.try_into().unwrap();
            let (new_pos, new_attrs) = row.write_contents_formatted(
                contents,
                0,
                self.size.cols,
                i,
                wrapping,
                Some(prev_pos),
                Some(prev_attrs),
            );
            prev_pos = new_pos;
            prev_attrs = new_attrs;
            wrapping = row.wrapped();
        }

        self.write_cursor_position_formatted(
            contents,
            Some(prev_pos),
            Some(prev_attrs),
        );

        prev_attrs
    }

    pub fn write_contents_diff(
        &self,
        contents: &mut Vec<u8>,
        prev: &Self,
        mut prev_attrs: crate::attrs::Attrs,
    ) -> crate::attrs::Attrs {
        let mut prev_pos = prev.pos;
        let mut wrapping = false;
        let mut prev_wrapping = false;
        for (i, (row, prev_row)) in
            self.visible_rows().zip(prev.visible_rows()).enumerate()
        {
            // we limit the number of cols to a u16 (see Size), so
            // visible_rows() can never return more rows than will fit
            let i = i.try_into().unwrap();
            let (new_pos, new_attrs) = row.write_contents_diff(
                contents,
                prev_row,
                0,
                self.size.cols,
                i,
                wrapping,
                prev_wrapping,
                prev_pos,
                prev_attrs,
            );
            prev_pos = new_pos;
            prev_attrs = new_attrs;
            wrapping = row.wrapped();
            prev_wrapping = prev_row.wrapped();
        }

        self.write_cursor_position_formatted(
            contents,
            Some(prev_pos),
            Some(prev_attrs),
        );

        prev_attrs
    }

    pub fn write_cursor_position_formatted(
        &self,
        contents: &mut Vec<u8>,
        prev_pos: Option<Pos>,
        prev_attrs: Option<crate::attrs::Attrs>,
    ) {
        let prev_attrs = prev_attrs.unwrap_or_default();
        // writing a character to the last column of a row doesn't wrap the
        // cursor immediately - it waits until the next character is actually
        // drawn. it is only possible for the cursor to have this kind of
        // position after drawing a character though, so if we end in this
        // position, we need to redraw the character at the end of the row.
        if prev_pos != Some(self.pos) && self.pos.col >= self.size.cols {
            let mut pos = Pos {
                row: self.pos.row,
                col: self.size.cols - 1,
            };
            if self
                .drawing_cell(pos)
                // we assume self.pos.row is always valid, and self.size.cols
                // - 1 is always a valid column
                .unwrap()
                .is_wide_continuation()
            {
                pos.col = self.size.cols - 2;
            }
            let cell =
                // we assume self.pos.row is always valid, and self.size.cols
                // - 2 must be a valid column because self.size.cols - 1 is
                // always valid and we just checked that the cell at
                // self.size.cols - 1 is a wide continuation character, which
                // means that the first half of the wide character must be
                // before it
                self.drawing_cell(pos).unwrap();
            if cell.has_contents() {
                if let Some(prev_pos) = prev_pos {
                    crate::term::MoveFromTo::new(prev_pos, pos)
                        .write_buf(contents);
                } else {
                    crate::term::MoveTo::new(pos).write_buf(contents);
                }
                cell.attrs().write_escape_code_diff(contents, &prev_attrs);
                contents.extend(cell.contents().as_bytes());
                prev_attrs.write_escape_code_diff(contents, cell.attrs());
            } else {
                // if the cell doesn't have contents, we can't have gotten
                // here by drawing a character in the last column. this means
                // that as far as i'm aware, we have to have reached here from
                // a newline when we were already after the end of an earlier
                // row. in the case where we are already after the end of an
                // earlier row, we can just write a few newlines, otherwise we
                // also need to do the same as above to get ourselves to after
                // the end of a row.
                let mut found = false;
                for i in (0..self.pos.row).rev() {
                    pos.row = i;
                    pos.col = self.size.cols - 1;
                    if self
                        .drawing_cell(pos)
                        // i is always less than self.pos.row, which we assume
                        // to be always valid, so it must also be valid.
                        // self.size.cols - 1 is always a valid col.
                        .unwrap()
                        .is_wide_continuation()
                    {
                        pos.col = self.size.cols - 2;
                    }
                    let cell = self
                        .drawing_cell(pos)
                        // i is always less than self.pos.row, which we assume
                        // to be always valid, so it must also be valid.
                        // self.size.cols - 2 is valid because self.size.cols
                        // - 1 is always valid, and col gets set to
                        // self.size.cols - 2 when the cell at self.size.cols
                        // - 1 is a wide continuation character, meaning that
                        // the first half of the wide character must be before
                        // it
                        .unwrap();
                    if cell.has_contents() {
                        if let Some(prev_pos) = prev_pos {
                            if prev_pos.row != i
                                || prev_pos.col < self.size.cols
                            {
                                crate::term::MoveFromTo::new(prev_pos, pos)
                                    .write_buf(contents);
                                cell.attrs().write_escape_code_diff(
                                    contents,
                                    &prev_attrs,
                                );
                                contents.extend(cell.contents().as_bytes());
                                prev_attrs.write_escape_code_diff(
                                    contents,
                                    cell.attrs(),
                                );
                            }
                        } else {
                            crate::term::MoveTo::new(pos).write_buf(contents);
                            cell.attrs().write_escape_code_diff(
                                contents,
                                &prev_attrs,
                            );
                            contents.extend(cell.contents().as_bytes());
                            prev_attrs.write_escape_code_diff(
                                contents,
                                cell.attrs(),
                            );
                        }
                        contents.extend(
                            "\n".repeat(usize::from(self.pos.row - i))
                                .as_bytes(),
                        );
                        found = true;
                        break;
                    }
                }

                // this can happen if you get the cursor off the end of a row,
                // and then do something to clear the end of the current row
                // without moving the cursor (IL, DL, ED, EL, etc). we know
                // there can't be something in the last column because we
                // would have caught that above, so it should be safe to
                // overwrite it.
                if !found {
                    pos = Pos {
                        row: self.pos.row,
                        col: self.size.cols - 1,
                    };
                    if let Some(prev_pos) = prev_pos {
                        crate::term::MoveFromTo::new(prev_pos, pos)
                            .write_buf(contents);
                    } else {
                        crate::term::MoveTo::new(pos).write_buf(contents);
                    }
                    contents.push(b' ');
                    // we know that the cell has no contents, but it still may
                    // have drawing attributes (background color, etc)
                    let end_cell = self
                        .drawing_cell(pos)
                        // we assume self.pos.row is always valid, and
                        // self.size.cols - 1 is always a valid column
                        .unwrap();
                    end_cell
                        .attrs()
                        .write_escape_code_diff(contents, &prev_attrs);
                    crate::term::SaveCursor.write_buf(contents);
                    crate::term::Backspace.write_buf(contents);
                    crate::term::EraseChar::new(1).write_buf(contents);
                    crate::term::RestoreCursor.write_buf(contents);
                    prev_attrs
                        .write_escape_code_diff(contents, end_cell.attrs());
                }
            }
        } else if let Some(prev_pos) = prev_pos {
            crate::term::MoveFromTo::new(prev_pos, self.pos)
                .write_buf(contents);
        } else {
            crate::term::MoveTo::new(self.pos).write_buf(contents);
        }
    }

    pub fn erase_all(&mut self, attrs: crate::attrs::Attrs) {
        for row in self.drawing_rows_mut() {
            row.clear(attrs);
        }
    }

    pub fn erase_all_forward(&mut self, attrs: crate::attrs::Attrs) {
        let pos = self.pos;
        for row in self.drawing_rows_mut().skip(usize::from(pos.row) + 1) {
            row.clear(attrs);
        }

        self.erase_row_forward(attrs);
    }

    pub fn erase_all_backward(&mut self, attrs: crate::attrs::Attrs) {
        let pos = self.pos;
        for row in self.drawing_rows_mut().take(usize::from(pos.row)) {
            row.clear(attrs);
        }

        self.erase_row_backward(attrs);
    }

    pub fn erase_row(&mut self, attrs: crate::attrs::Attrs) {
        self.current_row_mut().clear(attrs);
    }

    pub fn erase_row_forward(&mut self, attrs: crate::attrs::Attrs) {
        let size = self.size;
        let pos = self.pos;
        // `pos.col` reaches `cols` at the pending-wrap position — the
        // cursor has written the last cell but not yet moved to the
        // next row. `cols..cols` is empty, so EL erased nothing there;
        // xterm erases from the last column, which is where the cursor
        // is being drawn.
        let start = pos.col.min(size.cols.saturating_sub(1));
        let row = self.current_row_mut();
        for col in start..size.cols {
            row.erase(col, attrs);
        }
    }

    pub fn erase_row_backward(&mut self, attrs: crate::attrs::Attrs) {
        let size = self.size;
        let pos = self.pos;
        let row = self.current_row_mut();
        for col in 0..=pos.col.min(size.cols - 1) {
            row.erase(col, attrs);
        }
    }

    pub fn insert_cells(&mut self, count: u16) {
        let size = self.size;
        let pos = self.pos;
        let wide = pos.col < size.cols
            && self
                .drawing_cell(pos)
                // we assume self.pos.row is always valid, and we know we are
                // not off the end of a row because we just checked pos.col <
                // size.cols
                .unwrap()
                .is_wide_continuation();
        let row = self.current_row_mut();
        for _ in 0..count {
            if wide {
                row.get_mut(pos.col).unwrap().set_wide_continuation(false);
            }
            row.insert(pos.col, crate::Cell::new());
            if wide {
                row.get_mut(pos.col).unwrap().set_wide_continuation(true);
            }
        }
        row.truncate(size.cols);
    }

    pub fn delete_cells(&mut self, count: u16) {
        let size = self.size;
        let pos = self.pos;
        let row = self.current_row_mut();
        for _ in 0..(count.min(size.cols - pos.col)) {
            row.remove(pos.col);
        }
        row.resize(size.cols, crate::Cell::new());
    }

    pub fn erase_cells(&mut self, count: u16, attrs: crate::attrs::Attrs) {
        let size = self.size;
        let pos = self.pos;
        let row = self.current_row_mut();
        for col in pos.col..((pos.col.saturating_add(count)).min(size.cols)) {
            row.erase(col, attrs);
        }
    }

    /// IL — insert blank lines at the cursor, pushing the rest of the
    /// scroll region down.
    ///
    /// A no-op with the cursor outside the region, per xterm. Without
    /// that guard the loop below removed `scroll_bottom` and inserted
    /// at a `pos.row` outside the region, shuffling rows the command
    /// has no business touching.
    pub fn insert_lines(&mut self, count: u16) {
        if !self.in_scroll_region() {
            return;
        }
        // Nothing past a region's worth of lines can have an effect:
        // the region is already all blank by then.
        let room = self.scroll_bottom - self.pos.row + 1;
        for _ in 0..count.min(room) {
            self.rows.remove(usize::from(self.scroll_bottom));
            self.rows.insert(usize::from(self.pos.row), self.new_row());
            // self.scroll_bottom is maintained to always be a valid row
            self.rows[usize::from(self.scroll_bottom)].wrap(false);
        }
    }

    /// DL — delete lines at the cursor, pulling the rest of the scroll
    /// region up. Same out-of-region rule as [`Self::insert_lines`].
    pub fn delete_lines(&mut self, count: u16) {
        if !self.in_scroll_region() {
            return;
        }
        // Bounded by the region, not the grid: deleting past
        // `scroll_bottom` would pull rows from below it into the
        // region.
        let room = self.scroll_bottom - self.pos.row + 1;
        for _ in 0..count.min(room) {
            self.rows
                .insert(usize::from(self.scroll_bottom) + 1, self.new_row());
            self.rows.remove(usize::from(self.pos.row));
        }
    }

    pub fn scroll_up(&mut self, count: u16) {
        for _ in 0..(count.min(self.size.rows - self.scroll_top)) {
            self.rows
                .insert(usize::from(self.scroll_bottom) + 1, self.new_row());
            let removed = self.rows.remove(usize::from(self.scroll_top));
            if !self.scroll_region_active() {
                // A line scrolled off the top of the live grid: the
                // signal the PRT activity heuristic watches.
                self.scroll_committed = self.scroll_committed.wrapping_add(1);
                self.top_of_live_screen += 1;
                if self.scrollback_len > 0 {
                    self.scrollback.push_back(removed);
                    while self.scrollback.len() > self.scrollback_len {
                        self.scrollback.pop_front();
                    }
                    if self.scrollback_offset > 0 {
                        self.scrollback_offset =
                            self.scrollback.len().min(self.scrollback_offset + 1);
                    }
                }
            }
        }
    }

    pub fn scroll_down(&mut self, count: u16) {
        for _ in 0..count {
            self.rows.remove(usize::from(self.scroll_bottom));
            self.rows
                .insert(usize::from(self.scroll_top), self.new_row());
            // self.scroll_bottom is maintained to always be a valid row
            self.rows[usize::from(self.scroll_bottom)].wrap(false);
        }
    }

    pub fn set_scroll_region(&mut self, top: u16, bottom: u16) {
        let bottom = bottom.min(self.size().rows - 1);
        if top < bottom {
            self.scroll_top = top;
            self.scroll_bottom = bottom;
        } else {
            self.scroll_top = 0;
            self.scroll_bottom = self.size().rows - 1;
        }
        // DECSTBM homes the cursor. To the *page's* home position,
        // not the region's — `set_pos` adds `scroll_top` only under
        // origin mode, which is the whole distinction origin mode
        // exists to make. Homing to the region unconditionally put the
        // cursor rows down the screen for any program that sets a
        // region without DECOM, which is most of them.
        self.set_pos(Pos { row: 0, col: 0 });
    }

    fn in_scroll_region(&self) -> bool {
        self.pos.row >= self.scroll_top && self.pos.row <= self.scroll_bottom
    }

    fn scroll_region_active(&self) -> bool {
        self.scroll_top != 0 || self.scroll_bottom != self.size.rows - 1
    }

    pub fn set_origin_mode(&mut self, mode: bool) {
        self.origin_mode = mode;
        self.set_pos(Pos { row: 0, col: 0 });
    }

    pub fn row_inc_clamp(&mut self, count: u16) {
        let in_scroll_region = self.in_scroll_region();
        self.pos.row = self.pos.row.saturating_add(count);
        self.row_clamp_bottom(in_scroll_region);
    }

    pub fn row_inc_scroll(&mut self, count: u16) -> u16 {
        let in_scroll_region = self.in_scroll_region();
        self.pos.row = self.pos.row.saturating_add(count);
        let lines = self.row_clamp_bottom(in_scroll_region);
        if in_scroll_region {
            self.scroll_up(lines);
            lines
        } else {
            0
        }
    }

    pub fn row_dec_clamp(&mut self, count: u16) {
        let in_scroll_region = self.in_scroll_region();
        self.pos.row = self.pos.row.saturating_sub(count);
        self.row_clamp_top(in_scroll_region);
    }

    pub fn row_dec_scroll(&mut self, count: u16) {
        let in_scroll_region = self.in_scroll_region();
        // need to account for clamping by both row_clamp_top and by
        // saturating_sub
        let extra_lines = count.saturating_sub(self.pos.row);
        self.pos.row = self.pos.row.saturating_sub(count);
        let lines = self.row_clamp_top(in_scroll_region);
        // Only from inside the region. RI with the cursor *above* a
        // scroll region moves it up (or, at row 0, nowhere) — it does
        // not scroll a region the cursor isn't in. With no region set
        // the whole grid is the region, so the ordinary
        // "RI at the top scrolls" case is unaffected.
        if in_scroll_region {
            self.scroll_down(lines + extra_lines);
        }
    }

    pub fn row_set(&mut self, i: u16) {
        self.pos.row = i;
        self.row_clamp();
    }

    pub fn col_inc(&mut self, count: u16) {
        self.pos.col = self.pos.col.saturating_add(count);
    }

    pub fn col_inc_clamp(&mut self, count: u16) {
        self.pos.col = self.pos.col.saturating_add(count);
        self.col_clamp();
    }

    pub fn col_dec(&mut self, count: u16) {
        self.pos.col = self.pos.col.saturating_sub(count);
    }

    pub fn col_tab(&mut self) {
        self.pos.col -= self.pos.col % 8;
        self.pos.col += 8;
        self.col_clamp();
    }

    /// CBT — back up to the previous tab stop. Stops are every eight
    /// columns; column 0 is a floor, not a wrap.
    pub fn col_back_tab(&mut self) {
        self.pos.col = self.pos.col.saturating_sub(1) / 8 * 8;
    }

    pub fn col_set(&mut self, i: u16) {
        self.pos.col = i;
        self.col_clamp();
    }

    /// DECAWM off: keep the cursor on this row so the character
    /// overwrites the last cell(s) instead of moving to the next line.
    pub fn col_no_wrap(&mut self, width: u16) {
        let last_start = self.size.cols.saturating_sub(width);
        if self.pos.col > last_start {
            self.pos.col = last_start;
        }
    }

    pub fn col_wrap(&mut self, width: u16, wrap: bool) {
        if self.pos.col > self.size.cols - width {
            let mut prev_pos = self.pos;
            self.pos.col = 0;
            let scrolled = self.row_inc_scroll(1);
            prev_pos.row -= scrolled;
            let new_pos = self.pos;
            self.drawing_row_mut(prev_pos.row)
                // we assume self.pos.row is always valid, and so prev_pos.row
                // must be valid because it is always less than or equal to
                // self.pos.row
                .unwrap()
                .wrap(wrap && prev_pos.row + 1 == new_pos.row);
        }
    }

    fn row_clamp_top(&mut self, limit_to_scroll_region: bool) -> u16 {
        if limit_to_scroll_region && self.pos.row < self.scroll_top {
            let rows = self.scroll_top - self.pos.row;
            self.pos.row = self.scroll_top;
            rows
        } else {
            0
        }
    }

    fn row_clamp_bottom(&mut self, limit_to_scroll_region: bool) -> u16 {
        let bottom = if limit_to_scroll_region {
            self.scroll_bottom
        } else {
            self.size.rows - 1
        };
        if self.pos.row > bottom {
            let rows = self.pos.row - bottom;
            self.pos.row = bottom;
            rows
        } else {
            0
        }
    }

    fn row_clamp(&mut self) {
        if self.pos.row > self.size.rows - 1 {
            self.pos.row = self.size.rows - 1;
        }
    }

    fn col_clamp(&mut self) {
        if self.pos.col > self.size.cols - 1 {
            self.pos.col = self.size.cols - 1;
        }
    }
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Size {
    pub rows: u16,
    pub cols: u16,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Pos {
    pub row: u16,
    pub col: u16,
}
