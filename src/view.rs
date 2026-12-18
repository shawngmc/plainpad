//! The editing view. The full text lives in a [`Document`] (a rope). Only a
//! window of lines around the viewport is loaded into a cosmic-text
//! [`Buffer`] for shaping and layout, so memory for layout is bounded by the
//! window size rather than the document size. Cursor, selection and undo are
//! kept in document coordinates.
//!
//! Very long lines (minified files, logs) are split into display segments of
//! at most [`SEG`] bytes, each its own layout line. cosmic-text shapes a line as
//! a whole, so without this a multi-megabyte line took seconds to show and every
//! keystroke re-shaped all of it. `segs` maps each layout line back to its
//! document line and starting byte.
//!
//! With word wrap off, each segment is one row, but only a screenful or so of
//! it is visible across. A row then holds only the start of its segment, up to
//! a little past the right edge of the view (see [`View::row`]); it's filled
//! out when the view scrolls right, or the cursor goes there. Rows are always
//! cut from the start, so the text they keep lays out exactly as the whole
//! segment would: positions, tab stops, clicks and cursor motions don't change.

use crate::document::{Document, EditResult, order};
use crate::gfx::{Canvas, Rect, Theme};
use crate::linkcheck;
use crate::search;
use cosmic_text::{
    Attrs, AttrsList, Buffer, BufferLine, Cursor, Family, FontSystem, LineEnding, Metrics, Motion, Scroll, Shaping,
    SwashCache, Wrap,
};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

/// Lines longer than this many bytes are split into display segments.
pub(crate) const SEG: usize = 2048;

/// Bytes past [`SEG`] that [`first_cut`] looks at to find a grapheme boundary.
const LOOKAHEAD: usize = 64;

/// Where the first display segment of `text` ends, when `text` is longer than
/// [`SEG`]. `text` needs to hold the rest of the line, or at least
/// `SEG + LOOKAHEAD` bytes of it. Splits after a space or punctuation in the
/// last quarter of the segment where possible, otherwise at a grapheme
/// boundary, so no character is broken.
pub(crate) fn first_cut(text: &str) -> usize {
    let soft =
        text.as_bytes()[SEG * 3 / 4..SEG].iter().rposition(|b| b" ,;})]>".contains(b)).map(|p| SEG * 3 / 4 + p + 1);
    let cut = soft.unwrap_or_else(|| {
        let mut end = (SEG + LOOKAHEAD).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text[..end].grapheme_indices(true).map(|(i, _)| i).take_while(|&i| i <= SEG).last().unwrap_or(0)
    });
    // Always make progress, even through one enormous grapheme cluster.
    if cut > 0 {
        cut
    } else {
        let mut c = SEG;
        while !text.is_char_boundary(c) {
            c += 1;
        }
        c
    }
}

/// Byte offsets where a line's display segments start (always begins with 0).
#[cfg(test)]
fn split_line(text: &str) -> Vec<usize> {
    let mut starts = vec![0];
    let mut s = 0;
    while text.len() - s > SEG {
        s += first_cut(&text[s..]);
        starts.push(s);
    }
    starts
}

/// Whether `text` might hold right-to-left text. A row of right-to-left text
/// lays out differently when cut short, so such rows are always kept whole.
fn may_be_rtl(text: &str) -> bool {
    !text.is_ascii()
        && text.chars().any(|c| {
            matches!(c as u32,
                0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF
                | 0x200F | 0x202B | 0x202E | 0x2067)
        })
}

/// Where to cut `text` to keep about `chars` characters, at a grapheme boundary.
fn cut_at(text: &str, chars: usize) -> usize {
    text.char_indices().nth(chars).map_or(text.len(), |(i, _)| boundary_from(text, i))
}

/// The first grapheme boundary at or after byte `i` (a character boundary).
fn boundary_from(text: &str, i: usize) -> usize {
    let end = (i + LOOKAHEAD).min(text.len());
    let end = (end..=text.len()).find(|&e| text.is_char_boundary(e)).unwrap_or(text.len());
    text[..end].grapheme_indices(true).map(|(g, _)| g).find(|&g| g >= i).unwrap_or(end)
}

pub fn font_attrs(family: &str) -> Attrs<'_> {
    if family.is_empty() { Attrs::new().family(Family::Monospace) } else { Attrs::new().family(Family::Name(family)) }
}

pub struct View {
    pub doc: Document,
    buf: Buffer,
    /// Document line held in `buf.lines[0]`.
    win: usize,
    /// For each line in `buf.lines`: (document line, byte offset where it starts).
    segs: Vec<(usize, usize)>,
    pub cursor: Cursor,
    pub anchor: Option<Cursor>,
    cursor_x: Option<i32>,
    reveal: bool,
    attrs: AttrsList,
    vis_rows: usize,
    geom: Option<(f32, f32, f32, f32, bool)>,
    /// Refuse edits (while the document is loaded, saved or replaced in the background).
    pub read_only: bool,
    /// Top line (in `buf.lines`) when off-screen layout memory was last freed;
    /// `None` when the lines have changed since and need a full pass.
    released_at: Option<usize>,
    /// Windows built so far (for tests).
    #[cfg(test)]
    loads: usize,
    /// Lines whose layout memory has been freed (for tests).
    #[cfg(test)]
    released: usize,
    /// Keep rows whole even with wrap off (for tests comparing against it).
    #[cfg(test)]
    whole_rows: bool,
}

impl View {
    pub fn new(fs: &mut FontSystem, family: &str, wrap: bool) -> Self {
        let mut buf = Buffer::new(fs, Metrics::new(14.0, 18.0));
        buf.set_wrap(if wrap { Wrap::WordOrGlyph } else { Wrap::None });
        let mut v = View {
            doc: Document::new(""),
            buf,
            win: 0,
            segs: Vec::new(),
            cursor: Cursor::default(),
            anchor: None,
            cursor_x: None,
            reveal: false,
            attrs: AttrsList::new(&font_attrs(family)),
            vis_rows: 40,
            geom: None,
            read_only: false,
            released_at: None,
            #[cfg(test)]
            loads: 0,
            #[cfg(test)]
            released: 0,
            #[cfg(test)]
            whole_rows: false,
        };
        v.load_window((0, 0), 0.0, false);
        v
    }

    #[cfg(test)]
    pub fn set_text(&mut self, text: &str) {
        self.set_document(Document::new(text));
    }

    pub fn set_document(&mut self, doc: Document) {
        self.doc = doc;
        self.cursor = Cursor::default();
        self.anchor = None;
        self.cursor_x = None;
        self.buf.set_scroll(Scroll::default());
        self.load_window((0, 0), 0.0, false);
    }

    /// Replaces the document (e.g. reloaded from disk), keeping the scroll
    /// position and cursor as far as the new text allows.
    pub fn reload_document(&mut self, doc: Document) {
        let (cursor, top) = (self.cursor, self.top_line());
        self.doc = doc;
        self.anchor = None;
        self.cursor_x = None;
        let top = top.min(self.doc.len_lines() - 1);
        let vert = self.buf.scroll().vertical;
        self.load_window((top, 0), vert, false);
        self.cursor = self.doc.clamp(cursor);
    }

    pub fn set_font(&mut self, family: &str) {
        self.attrs = AttrsList::new(&font_attrs(family));
        for line in &mut self.buf.lines {
            line.set_attrs_list(self.attrs.clone());
        }
        self.released_at = None;
        self.buf.set_redraw(true);
    }

    /// Applies the text area's size, font metrics and wrap mode. Does nothing if
    /// they're unchanged, so switching back to a tab keeps its scroll position.
    /// On a real change the top visible line stays put rather than jumping to the cursor.
    pub fn set_geometry(&mut self, font_px: f32, line_h: f32, w: f32, h: f32, wrap: bool) {
        let g = (font_px, line_h, w, h, wrap);
        if self.geom == Some(g) {
            return;
        }
        let first = self.geom.is_none();
        let rebuild = self.geom.map_or(!wrap, |o| o.4 != wrap);
        self.geom = Some(g);
        self.buf.set_metrics_and_size(Metrics::new(font_px, line_h), Some(w), Some(h));
        self.buf.set_wrap(if wrap { Wrap::WordOrGlyph } else { Wrap::None });
        // Rows are cut short only with wrap off (see `row`): build them again.
        if rebuild {
            self.reload();
        }
        if wrap {
            let mut s = self.buf.scroll();
            s.horizontal = 0.0;
            self.buf.set_scroll(s);
        }
        self.vis_rows = ((h / line_h).ceil() as usize).max(1);
        self.reveal |= first;
        self.released_at = None;
    }

    pub fn line_h(&self) -> f32 {
        self.buf.metrics().line_height
    }

    pub fn h_scroll(&self) -> f32 {
        self.buf.scroll().horizontal
    }

    // ------------------------------------------------------------ window

    fn margin(&self) -> usize {
        (self.vis_rows * 2).max(64)
    }

    /// One past the last document line in the window.
    fn win_end(&self) -> usize {
        self.segs.last().map_or(self.win, |s| s.0 + 1)
    }

    /// The first visible segment: (document line, byte offset).
    fn top_pos(&self) -> (usize, usize) {
        self.segs.get(self.buf.scroll().line).copied().unwrap_or((self.win, 0))
    }

    fn top_line(&self) -> usize {
        self.top_pos().0
    }

    fn in_window(&self, c: Cursor) -> bool {
        c.line >= self.win && c.line < self.win_end()
    }

    /// Whether the whole document is loaded (no window shifting needed).
    fn whole_doc(&self) -> bool {
        self.win == 0 && self.win_end() == self.doc.len_lines()
    }

    /// Index of the segment containing a document position. A position exactly
    /// on a boundary belongs to the segment that starts there.
    fn seg_of(&self, line: usize, index: usize) -> usize {
        self.segs.partition_point(|&s| s <= (line, index)).saturating_sub(1)
    }

    fn doc_to_win(&self, c: Cursor) -> Cursor {
        let k = self.seg_of(c.line, c.index);
        Cursor { line: k, index: c.index.saturating_sub(self.segs[k].1), ..c }
    }

    fn win_to_doc(&self, c: Cursor) -> Cursor {
        let (line, start) = self.segs[c.line];
        Cursor { line, index: start + c.index, ..c }
    }

    /// Layout lines (and their `segs` entries) for document line `i`.
    /// A long line is copied from the rope one segment at a time, never whole.
    fn make_lines(&self, i: usize, out: &mut Vec<BufferLine>, segs: &mut Vec<(usize, usize)>) {
        self.make_lines_range(i, 0, self.doc.line_len(i), out, segs);
    }

    /// Layout lines (and their `segs` entries) for byte range `from..to` of
    /// document line `i`. Streams chunks from a single rope slice with one
    /// reusable buffer instead of walking the rope tree and allocating per segment.
    fn make_lines_range(
        &self,
        i: usize,
        from: usize,
        to: usize,
        out: &mut Vec<BufferLine>,
        segs: &mut Vec<(usize, usize)>,
    ) {
        if from == 0 && to <= SEG {
            let text = self.doc.line(i);
            out.push(self.row(&text[..to]));
            segs.push((i, 0));
            return;
        }
        let rope = self.doc.rope();
        let base = rope.line_to_byte(i);
        let mut chunks = rope.byte_slice(base + from..base + to).chunks();
        let mut buf = String::with_capacity(SEG + LOOKAHEAD + 64);
        let mut a = from;
        loop {
            let rem = to - a;
            let long = rem > SEG;
            let need = if long { (SEG + LOOKAHEAD).min(rem) } else { rem };
            while buf.len() < need {
                match chunks.next() {
                    Some(c) => buf.push_str(c),
                    None => break,
                }
            }
            let end = if long {
                let mut e = need.min(buf.len());
                while !buf.is_char_boundary(e) {
                    e -= 1;
                }
                e
            } else {
                buf.len()
            };
            let cut = if long { first_cut(&buf[..end]) } else { end };
            out.push(self.row(&buf[..cut]));
            segs.push((i, a));
            buf.drain(..cut);
            a += cut;
            if a >= to {
                break;
            }
        }
    }

    /// A layout line for one segment. With word wrap off, only as much of it as
    /// reaches past the right edge of the view (see [`View::reach`]).
    fn row(&self, text: &str) -> BufferLine {
        #[cfg(test)]
        if self.whole_rows {
            return BufferLine::new(text, LineEnding::Lf, self.attrs.clone(), Shaping::Advanced);
        }
        let keep = match self.reach() {
            Some(chars) if text.len() > chars && !may_be_rtl(text) => cut_at(text, chars),
            _ => text.len(),
        };
        BufferLine::new(&text[..keep], LineEnding::Lf, self.attrs.clone(), Shaping::Advanced)
    }

    /// With word wrap off, the number of characters a row needs to keep to
    /// reach a quarter of a view past the right edge of the view, assuming
    /// characters average half an em; rows that turn out short are
    /// lengthened in [`View::cover_view`]. `None` when rows are kept whole.
    fn reach(&self) -> Option<usize> {
        let (Wrap::None, (Some(w), _)) = (self.buf.wrap(), self.buf.size()) else { return None };
        let px = self.buf.scroll().horizontal + w * 1.25;
        // Saturates: a font with broken metrics could make the scroll infinite.
        Some(((px / (0.5 * self.buf.metrics().font_size)).ceil() as usize).saturating_add(16))
    }

    /// Where segment `k` ends in its document line.
    fn seg_end(&self, k: usize) -> usize {
        match self.segs.get(k + 1) {
            Some(&(line, start)) if line == self.segs[k].0 => start,
            _ => self.doc.line_len(self.segs[k].0),
        }
    }

    /// Whether row `k` holds only the start of its segment.
    fn is_cut(&self, k: usize) -> bool {
        self.segs[k].1 + self.buf.lines[k].text().len() < self.seg_end(k)
    }

    /// The whole text of segment `k`.
    fn seg_text(&self, k: usize) -> String {
        let (line, start) = self.segs[k];
        self.doc.line_slice(line, start, self.seg_end(k))
    }

    /// Lengthens a cut row to keep `chars` characters, or all of it.
    fn lengthen(&mut self, k: usize, chars: Option<usize>) -> bool {
        if !self.is_cut(k) {
            return false;
        }
        let text = self.seg_text(k);
        let keep = chars.map_or(text.len(), |n| cut_at(&text, n));
        self.buf.lines[k].set_text(&text[..keep], LineEnding::Lf, self.attrs.clone());
        self.released_at = None;
        true
    }

    /// Makes the cursor's row whole if the cursor is at its cut, so motions
    /// and scrolling to the cursor see the text after it.
    fn fill_cursor_row(&mut self) {
        if let Some(k) = self.at_cut(self.cursor) {
            self.lengthen(k, None);
            self.touch();
        }
    }

    /// Whether `c` sits at the end of a cut row, where a motion may have
    /// stopped only because the rest of the segment isn't there.
    fn at_cut(&self, c: Cursor) -> Option<usize> {
        if !self.in_window(c) {
            return None;
        }
        let k = self.seg_of(c.line, c.index);
        (self.is_cut(k) && c.index >= self.segs[k].1 + self.buf.lines[k].text().len()).then_some(k)
    }

    /// Lengthens visible rows that end before the right edge of the view (the
    /// view scrolled right, or the font got smaller), and cuts back ones far
    /// longer than the view needs (it scrolled back left). Returns whether
    /// any changed.
    fn cover_view(&mut self) -> bool {
        let (Some(reach), (Some(w), _)) = (self.reach(), self.buf.size()) else { return false };
        let edge = self.buf.scroll().horizontal + w + self.line_h();
        let cursor = self.in_window(self.cursor).then(|| self.doc_to_win(self.cursor));
        let mut changed = false;
        // (row, width laid out, where to cut it back to a quarter view past the edge)
        let rows: Vec<(usize, f32, Option<usize>)> = self
            .buf
            .layout_runs()
            .map(|r| {
                let back = (r.line_w > edge + 2.0 * w)
                    .then(|| r.glyphs.iter().find(|g| g.x >= edge + w / 4.0).map(|g| g.start))
                    .flatten();
                (r.line_i, r.line_w, back)
            })
            .collect();
        for (k, line_w, back) in rows {
            if line_w < edge && self.is_cut(k) {
                let have = self.buf.lines[k].text().chars().count();
                changed |= self.lengthen(k, Some(reach.max(2 * have)));
            } else if let Some(i) = back
                && !may_be_rtl(self.buf.lines[k].text())
            {
                // Glyphs before `i` lay out the same without the rest, so the
                // row still reaches past the edge: this can't undo a lengthening.
                let text = self.buf.lines[k].text();
                let keep = boundary_from(text, i);
                if cursor.is_none_or(|c| c.line != k || c.index < keep) {
                    let kept = text[..keep].to_owned();
                    self.buf.lines[k].set_text(kept, LineEnding::Lf, self.attrs.clone());
                    self.released_at = None;
                    changed = true;
                }
            }
        }
        changed
    }

    /// Forces the buffer to re-run layout. cosmic-text only notices freshly
    /// inserted (never-shaped) lines when some buffer state changed, and a
    /// `set_scroll` to the current value is ignored, so nudge it and restore it.
    fn touch(&mut self) {
        let s = self.buf.scroll();
        self.buf.set_scroll(Scroll::new(s.line, s.vertical + 1.0, s.horizontal));
        self.buf.set_scroll(s);
    }

    /// Loads doc lines around `top` (document line, byte offset) into the layout
    /// buffer, scrolled so that the segment containing `top` is the first visible
    /// line. With `reuse`, lines already loaded (and their shaping) are kept; only
    /// valid if the window mirrors the doc.
    fn load_window(&mut self, top: (usize, usize), vert: f32, reuse: bool) {
        #[cfg(test)]
        {
            self.loads += 1;
        }
        let n = self.doc.len_lines();
        let m = self.margin();
        let top = if top.0 >= n { (n - 1, 0) } else { top };
        // Lines are added around `top` until there are enough display segments to
        // fill the view and the margins (every segment takes at least one row), or
        // the usual number of lines. A normal line is one segment, so a normal file
        // gets exactly that many lines; long lines get far fewer, so the window's
        // memory follows what's on screen rather than how long the lines are.
        // Segments are at most SEG + 3 bytes, so this count never overestimates.
        let segs_in = |bytes: usize| bytes.div_ceil(SEG + 4);
        let (mut start, mut above) = (top.0, segs_in(top.1));
        while start > 0 && top.0 - start < m && above < m {
            start -= 1;
            above += segs_in(self.doc.line_len(start)).max(1);
        }
        let (mut end, mut below) = (top.0, 0);
        let want = self.vis_rows + m;
        while end < n && end - top.0 < want && below < want {
            let from = if end == top.0 { top.1 } else { 0 };
            below += segs_in(self.doc.line_len(end).saturating_sub(from)).max(1);
            end += 1;
        }
        let old_segs = std::mem::take(&mut self.segs);
        let mut old: Vec<Option<BufferLine>> =
            if reuse { std::mem::take(&mut self.buf.lines).into_iter().map(Some).collect() } else { Vec::new() };
        let mut lines = Vec::with_capacity(end - start);
        let mut segs = Vec::with_capacity(end - start);
        for i in start..end {
            let a = old_segs.partition_point(|s| s.0 < i);
            let b = old_segs.partition_point(|s| s.0 <= i);
            if reuse && a < b && old[a..b].iter().all(Option::is_some) {
                for k in a..b {
                    lines.push(old[k].take().expect("checked"));
                    segs.push(old_segs[k]);
                }
            } else {
                self.make_lines(i, &mut lines, &mut segs);
            }
        }
        self.buf.lines = lines;
        self.segs = segs;
        self.win = start;
        self.released_at = None;
        let h = self.buf.scroll().horizontal;
        let k = self.seg_of(top.0, top.1);
        self.buf.set_scroll(Scroll::new(k, vert, h));
        self.touch();
    }

    /// Re-centres the window if scrolling has brought the view near its edge.
    fn sync_window(&mut self) -> bool {
        let s = self.buf.scroll();
        let (len, m, n) = (self.buf.lines.len(), self.margin(), self.doc.len_lines());
        let near_top = self.win > 0 && s.line < m / 2;
        let near_bottom = self.win_end() < n && s.line + self.vis_rows + m / 2 > len;
        if near_top || near_bottom {
            self.load_window(self.top_pos(), s.vertical, true);
            return true;
        }
        false
    }

    /// Makes sure the cursor is inside the window with room around it for motions.
    fn ensure_cursor_window(&mut self) {
        let (c, m, n) = (self.cursor.line, self.margin(), self.doc.len_lines());
        if self.in_window(self.cursor) {
            // Room around the cursor, in segments: the window may hold only a few
            // (long) lines. For normal lines this is the same count in lines.
            let k = self.seg_of(c, self.cursor.index);
            let ok_top = self.win == 0 || k >= m / 2;
            let ok_bottom = self.win_end() == n || k + m / 2 < self.segs.len();
            if ok_top && ok_bottom {
                return;
            }
        }
        let top = self.top_line();
        let s = self.buf.scroll();
        if c + m / 2 >= top && c < top + self.vis_rows + m / 2 {
            self.load_window(self.top_pos(), s.vertical, true);
        }
        if !self.in_window(self.cursor) {
            self.load_window((c.saturating_sub(self.vis_rows / 2), 0), 0.0, true);
        }
        // Long lines above the cursor can fill the window before reaching it.
        if !self.in_window(self.cursor) {
            self.load_window((c, 0), 0.0, true);
        }
    }

    /// Lays out what's visible; scrolls to the cursor if it moved. Call before drawing or hit-testing.
    pub fn prepare(&mut self, fs: &mut FontSystem) {
        if std::mem::take(&mut self.reveal) {
            self.ensure_cursor_window();
            self.fill_cursor_row();
            let wc = self.doc_to_win(self.cursor);
            self.buf.shape_until_cursor(fs, wc, true);
        } else {
            self.buf.shape_until_scroll(fs, true);
        }
        if self.sync_window() {
            self.buf.shape_until_scroll(fs, true);
        }
        // Each pass at least doubles the short rows, so this settles quickly.
        for _ in 0..8 {
            if !self.cover_view() {
                break;
            }
            self.touch();
            self.buf.shape_until_scroll(fs, true);
        }
        self.clamp_top(fs);
        self.release_offscreen();
    }

    /// Frees the shaping and layout memory of every line, for a tab going into
    /// the background: a screen of long lines can hold several MB of glyphs
    /// (wrap on, or wrap off and scrolled far right). The visible lines are
    /// laid out again when the tab is next drawn.
    pub fn release_layout(&mut self) {
        let lines = std::mem::take(&mut self.buf.lines);
        self.buf.lines = lines
            .into_iter()
            .map(|line| BufferLine::new(line.into_text(), LineEnding::Lf, self.attrs.clone(), Shaping::Advanced))
            .collect();
        self.released_at = None;
        self.touch();
    }

    /// Frees the shaping and layout memory of lines that aren't on screen.
    /// cosmic-text's pruning only marks those caches unused and keeps their
    /// memory for reuse, and cursor motions such as Page Down lay out lines
    /// beyond the view, so every segment that had ever been laid out kept its
    /// glyphs (about 150 KB for a full segment) until the window was rebuilt:
    /// around 100 MB after paging through a 300 KB line. Pruned lines are shaped
    /// from scratch when they come back into view anyway, so dropping the memory
    /// costs nothing in shaping. Runs after the view has moved a few lines,
    /// the window's lines changed, or a line off screen was laid out.
    fn release_offscreen(&mut self) {
        let top = self.buf.scroll().line;
        let (mut first, mut last) = (usize::MAX, 0);
        for run in self.buf.layout_runs() {
            (first, last) = (first.min(run.line_i), last.max(run.line_i));
        }
        let visible = first..last.saturating_add(1);
        let stray =
            |v: &Self| v.buf.lines.iter().enumerate().any(|(i, l)| !visible.contains(&i) && l.layout_opt().is_some());
        if self.released_at.is_some_and(|at| at.abs_diff(top) < 8) && !stray(self) {
            return;
        }
        self.released_at = Some(top);
        let lines = std::mem::take(&mut self.buf.lines);
        self.buf.lines = lines
            .into_iter()
            .enumerate()
            .map(|(i, line)| {
                if visible.contains(&i) && line.layout_opt().is_some() {
                    line
                } else {
                    #[cfg(test)]
                    {
                        self.released += 1;
                    }
                    BufferLine::new(line.into_text(), LineEnding::Lf, self.attrs.clone(), Shaping::Advanced)
                }
            })
            .collect();
    }

    /// cosmic-text pulls the view back when there's empty space below the last
    /// line, but not once it reaches the first line, which can leave the top
    /// partly hidden after text is deleted. Clamp that case here.
    fn clamp_top(&mut self, fs: &mut FontSystem) {
        let s = self.buf.scroll();
        if self.win != 0 || s.line != 0 || s.vertical <= 0.0 || self.win_end() != self.doc.len_lines() {
            return;
        }
        let view_h = self.buf.size().1.unwrap_or(0.0);
        let lh = self.line_h();
        let mut total = 0.0;
        for i in 0..self.buf.lines.len() {
            let Some(layout) = self.buf.line_layout(fs, i) else { break };
            total += layout.iter().map(|l| l.line_height_opt.unwrap_or(lh)).sum::<f32>();
            if total >= s.vertical + view_h {
                return; // content fills the view: nothing to fix
            }
        }
        let v = (total - view_h).max(0.0);
        self.buf.set_scroll(Scroll::new(0, v, s.horizontal));
        self.buf.shape_until_scroll(fs, true);
    }

    pub fn scroll_px(&mut self, px: f32) {
        let lh = self.line_h();
        let lines = (px / lh) as isize;
        if lines.unsigned_abs() > self.margin() / 2 && !self.whole_doc() {
            let top = (self.top_line() as isize + lines).max(0) as usize;
            self.load_window((top, 0), 0.0, true);
            return;
        }
        let mut s = self.buf.scroll();
        s.vertical += px;
        self.buf.set_scroll(s);
    }

    /// Scrolls across by `dx`, not past the end of the widest row near the view
    /// (see [`View::h_extent`]); if the view is already further right than
    /// that (it followed the cursor), it can still move back.
    pub fn scroll_h(&mut self, dx: f32) {
        let h = self.buf.scroll().horizontal;
        let max = self.h_max().max(h);
        self.set_h_scroll((h + dx).min(max));
    }

    /// Sets the horizontal scroll, in pixels from the left (no-op with wrap on).
    pub fn set_h_scroll(&mut self, px: f32) {
        if self.buf.wrap() != Wrap::None {
            return;
        }
        let mut s = self.buf.scroll();
        s.horizontal = px.max(0.0);
        self.buf.set_scroll(s);
    }

    /// How far right the view can scroll: the widest row less the view's width.
    pub fn h_max(&self) -> f32 {
        let w = self.buf.size().0.unwrap_or(0.0);
        (self.h_extent() - w).max(0.0)
    }

    /// The width to scroll across with wrap off (0 with wrap on): that of the
    /// widest row within a few screens of the view, plus a little room for the
    /// cursor at its end. A row is at most one 2 KB segment, so this is bounded.
    /// Rows laid out whole give their exact width; others (not yet laid out,
    /// or cut short, see [`View::row`]) are estimated from their number of
    /// characters, at the average width of the part of the row laid out, or
    /// else of the characters on screen; so the range can change slightly as
    /// rows are laid out.
    pub fn h_extent(&self) -> f32 {
        if self.buf.wrap() != Wrap::None || self.buf.lines.is_empty() {
            return 0.0;
        }
        let em = self.buf.metrics().font_size;
        let (mut w, mut glyphs) = (0.0f32, 0usize);
        for run in self.buf.layout_runs() {
            w += run.line_w;
            glyphs += run.glyphs.len();
        }
        let avg = if glyphs >= 20 { w / glyphs as f32 } else { 0.6 * em };
        let top = self.buf.scroll().line;
        let n = self.buf.lines.len();
        let around = self.vis_rows * 2;
        let rows = top.saturating_sub(around)..(top + self.vis_rows + around).min(n);
        let mut widest = 0.0f32;
        for k in rows {
            let line = &self.buf.lines[k];
            let laid = line.layout_opt().and_then(|l| l.first()).map(|l| (l.w, l.glyphs.len()));
            let row_w = match laid {
                Some((lw, _)) if !self.is_cut(k) => lw,
                _ => {
                    let (l, start) = self.segs[k];
                    let (a, b) = (start + line.text().len(), self.seg_end(k));
                    let rest = if b > a { self.doc.chars_between(Cursor::new(l, a), Cursor::new(l, b)) } else { 0 };
                    // The rest of a row is likely more of the same: go by the
                    // part laid out when there's enough of it.
                    let (done, per) = match laid {
                        Some((lw, n)) if n >= 20 => (lw, lw / n as f32),
                        Some((lw, _)) => (lw, avg),
                        None => (line.text().chars().count() as f32 * avg, avg),
                    };
                    done + rest as f32 * per
                }
            };
            widest = widest.max(row_w);
        }
        widest + em
    }

    /// (total, first visible) in scroll units: document lines, or segments when
    /// the whole document is loaded (so one huge line still scrolls smoothly).
    pub fn scroll_info(&self) -> (usize, usize) {
        if self.whole_doc() {
            (self.segs.len(), self.buf.scroll().line)
        } else {
            (self.doc.len_lines(), self.top_line())
        }
    }

    /// Scrolls to a position in the units of [`View::scroll_info`].
    pub fn scroll_to_line(&mut self, unit: usize) {
        if self.whole_doc() {
            let h = self.buf.scroll().horizontal;
            self.buf.set_scroll(Scroll::new(unit.min(self.segs.len() - 1), 0.0, h));
            self.touch();
        } else {
            self.load_window((unit, 0), 0.0, true);
        }
    }

    // ------------------------------------------------------------ selection

    pub fn selection(&self) -> Option<(Cursor, Cursor)> {
        let a = self.anchor.filter(|a| (a.line, a.index) != (self.cursor.line, self.cursor.index))?;
        Some(order(a, self.cursor))
    }

    pub fn selected_text(&self) -> Option<String> {
        self.selection().map(|(a, z)| self.doc.text_range(a, z))
    }

    pub fn set_selection(&mut self, anchor: Cursor, cursor: Cursor) {
        self.anchor = Some(anchor);
        self.cursor = cursor;
        self.cursor_x = None;
        self.reveal = true;
    }

    pub fn select_all(&mut self) {
        self.anchor = Some(Cursor::default());
        self.cursor = self.doc.end();
    }

    pub fn clear_selection(&mut self) {
        self.anchor = None;
    }

    // ------------------------------------------------------------ editing

    /// Fast path for an edit within one line (typing, Backspace, Delete, or
    /// single-line paste/delete across segments): updates or re-splits only the
    /// touched segments and shifts later segments' byte offsets on that line,
    /// without re-segmenting or re-shaping the rest of a huge line.
    fn edit_segment(&mut self, r: &EditResult) -> bool {
        let line = r.first;
        if r.old_last != line || r.new_last != line || !self.in_window(r.start) {
            return false;
        }
        let k0 = self.seg_of(line, r.start.index);
        let delta = r.end.index as isize - r.old_end.index as isize;
        let seg_start = self.segs[k0].1;
        let new_line_len = self.doc.line_len(line);
        let old_line_len = (new_line_len as isize - delta) as usize;
        let mut k1 = k0 + 1;
        while k1 < self.segs.len() && self.segs[k1].0 == line && self.segs[k1].1 < r.old_end.index {
            k1 += 1;
        }
        let has_prev = k0 > 0 && self.segs[k0 - 1].0 == line;
        let has_next = k1 < self.segs.len() && self.segs[k1].0 == line;
        let old_seg_end = if has_next { self.segs[k1].1 } else { old_line_len };
        let new_end = (old_seg_end as isize + delta) as usize;
        let len = new_end - seg_start;
        // Single-segment in-place update when within bounds and non-empty (or sole segment).
        if k1 == k0 + 1 && len <= 2 * SEG && (len > 0 || (!has_prev && !has_next)) {
            let text = self.doc.line_slice(line, seg_start, new_end);
            self.buf.lines[k0].set_text(text, LineEnding::Lf, self.attrs.clone());
            for s in self.segs[k1..].iter_mut().take_while(|s| s.0 == line) {
                s.1 = (s.1 as isize + delta) as usize;
            }
            self.touch();
            return true;
        }
        // Re-split only the affected span `seg_start..new_end` (or drop emptied
        // segments when the rest of the line is non-empty).
        let (mut lines, mut segs) = (Vec::new(), Vec::new());
        if len > 0 || new_line_len == 0 {
            self.make_lines_range(line, seg_start, new_end, &mut lines, &mut segs);
        }
        let added = segs.len();
        self.buf.lines.splice(k0..k1, lines);
        self.segs.splice(k0..k1, segs);
        self.released_at = None;
        for s in self.segs[k0 + added..].iter_mut().take_while(|s| s.0 == line) {
            s.1 = (s.1 as isize + delta) as usize;
        }
        self.touch();
        if self.segs.len() > 4 * (self.vis_rows + 2 * self.margin()) {
            self.load_window(self.top_pos(), self.buf.scroll().vertical, true);
        }
        true
    }

    fn after_edit(&mut self, r: EditResult) {
        let (ws, we) = (self.win, self.win_end());
        if self.edit_segment(&r) {
            // done
        } else if r.first >= ws && r.old_last < we && r.new_last - r.first <= 4 * self.margin() {
            // Rebuild the edited lines' segments in place.
            let a = self.segs.partition_point(|s| s.0 < r.first);
            let b = self.segs.partition_point(|s| s.0 <= r.old_last);
            let (mut lines, mut segs) = (Vec::new(), Vec::new());
            for i in r.first..=r.new_last {
                self.make_lines(i, &mut lines, &mut segs);
            }
            self.buf.lines.splice(a..b, lines);
            self.released_at = None;
            let shift = r.new_last as isize - r.old_last as isize;
            let added = segs.len();
            self.segs.splice(a..b, segs);
            for s in &mut self.segs[a + added..] {
                s.0 = (s.0 as isize + shift) as usize;
            }
            self.touch();
            // Long lines pasted in can grow the window well past what the view
            // needs: trim it again, keeping the lines already laid out.
            if self.segs.len() > 4 * (self.vis_rows + 2 * self.margin()) {
                self.load_window(self.top_pos(), self.buf.scroll().vertical, true);
            }
        } else {
            self.reload();
        }
        self.cursor = r.end;
        self.anchor = None;
        self.cursor_x = None;
        self.reveal = true;
    }

    /// Rebuilds the window from the document, keeping the scroll position.
    fn reload(&mut self) {
        let top = self.top_pos();
        let vert = self.buf.scroll().vertical;
        self.load_window(top, vert, false);
    }

    pub fn replace_selection(&mut self, text: &str, merge: bool) {
        if self.read_only {
            return;
        }
        let (a, b) = self.selection().unwrap_or((self.cursor, self.cursor));
        let r = self.doc.replace(a, b, text, merge);
        self.after_edit(r);
    }

    pub fn type_text(&mut self, s: &str) {
        let mut chars = s.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => {
                self.replace_selection(s, true);
                if c.is_whitespace() {
                    self.doc.break_merge();
                }
            }
            (Some(_), Some(_)) => self.replace_selection(s, false),
            _ => {}
        }
    }

    pub fn delete_selection(&mut self) {
        if self.selection().is_some() {
            self.replace_selection("", false);
        }
    }

    pub fn backspace(&mut self) {
        if self.read_only {
            return;
        }
        if self.selection().is_some() {
            return self.delete_selection();
        }
        let a = self.doc.prev_char(self.cursor);
        if a != self.cursor {
            let r = self.doc.replace(a, self.cursor, "", false);
            self.after_edit(r);
        }
    }

    pub fn delete(&mut self) {
        if self.read_only {
            return;
        }
        if self.selection().is_some() {
            return self.delete_selection();
        }
        let b = self.doc.next_grapheme(self.cursor);
        if b != self.cursor {
            let r = self.doc.replace(self.cursor, b, "", false);
            self.after_edit(r);
        }
    }

    pub fn delete_word(&mut self, fs: &mut FontSystem, forward: bool) {
        if self.read_only {
            return;
        }
        if self.selection().is_some() {
            return self.delete_selection();
        }
        self.ensure_cursor_window();
        let m = if forward { Motion::NextWord } else { Motion::PreviousWord };
        if let Some((t, _)) = self.seg_motion(fs, m, None)
            && (t.line, t.index) != (self.cursor.line, self.cursor.index)
        {
            let r = self.doc.replace(self.cursor, t, "", false);
            self.after_edit(r);
        }
    }

    pub fn undo(&mut self) {
        if self.read_only {
            return;
        }
        if let Some(c) = self.doc.undo() {
            self.reload();
            self.place_cursor(c);
        }
    }

    pub fn redo(&mut self) {
        if self.read_only {
            return;
        }
        if let Some(c) = self.doc.redo() {
            self.reload();
            self.place_cursor(c);
        }
    }

    /// Installs a Replace All result.
    pub fn apply_prepared(&mut self, p: crate::document::Prepared) {
        let first = p.first();
        self.doc.apply_prepared(p);
        self.reload();
        self.place_cursor(first);
    }

    fn place_cursor(&mut self, c: Cursor) {
        self.cursor = self.doc.clamp(c);
        self.anchor = None;
        self.cursor_x = None;
        self.reveal = true;
    }

    // ------------------------------------------------------------ navigation

    pub fn motion(&mut self, fs: &mut FontSystem, m: Motion, extend: bool) {
        self.doc.break_merge();
        if extend {
            self.anchor.get_or_insert(self.cursor);
        } else if let Some((a, z)) = self.selection() {
            self.anchor = None;
            match m {
                Motion::Left => return self.place_cursor(a),
                Motion::Right => return self.place_cursor(z),
                _ => {}
            }
        } else {
            self.anchor = None;
        }
        let (new, x) = match m {
            Motion::BufferStart => (Cursor::default(), None),
            Motion::BufferEnd => (self.doc.end(), None),
            _ => {
                self.ensure_cursor_window();
                self.seg_motion(fs, m, self.cursor_x).unwrap_or((self.cursor, self.cursor_x))
            }
        };
        self.cursor = new;
        self.cursor_x = x;
        self.reveal = true;
        // A page motion moves from what's on screen: bring the view along now,
        // so a second press before the next frame (a held key) goes a page further.
        if matches!(m, Motion::PageUp | Motion::PageDown) {
            self.prepare(fs);
        }
    }

    /// Applies a cosmic-text motion to the cursor, in document coordinates. The
    /// end of one segment and the start of the next are the same document
    /// position, so a motion that lands on that boundary is applied again.
    ///
    /// A motion that stops at the end of a cut row (see [`View::row`]) is done
    /// again with that row made whole.
    fn seg_motion(&mut self, fs: &mut FontSystem, m: Motion, x: Option<i32>) -> Option<(Cursor, Option<i32>)> {
        self.fill_cursor_row();
        loop {
            let r = self.seg_motion_once(fs, m, x)?;
            match self.at_cut(r.0) {
                Some(k) => {
                    self.lengthen(k, None);
                    self.touch();
                }
                None => return Some(r),
            }
        }
    }

    fn seg_motion_once(&mut self, fs: &mut FontSystem, m: Motion, x: Option<i32>) -> Option<(Cursor, Option<i32>)> {
        let from = (self.cursor.line, self.cursor.index);
        let mut wc = self.doc_to_win(self.cursor);
        let mut x = x;
        for _ in 0..2 {
            let (c, nx) = self.buf.cursor_motion(fs, wc, x, m)?;
            let d = self.win_to_doc(c);
            if (d.line, d.index) != from || c == wc {
                return Some((d, nx));
            }
            (wc, x) = (c, nx);
        }
        Some((self.win_to_doc(wc), x))
    }

    /// `x`/`y` are relative to the text origin (horizontal scroll already added).
    /// A point past the end of a cut row (see [`View::row`]) makes it whole
    /// first, to find the text that's really there.
    fn hit(&mut self, fs: &mut FontSystem, x: f32, y: f32) -> Option<Cursor> {
        loop {
            let c = self.win_to_doc(self.buf.hit(x, y)?);
            match self.at_cut(c) {
                Some(k) => {
                    self.lengthen(k, None);
                    self.buf.line_layout(fs, k);
                }
                None => return Some(c),
            }
        }
    }

    pub fn click(&mut self, fs: &mut FontSystem, x: f32, y: f32, count: u8, extend: bool) {
        let Some(c) = self.hit(fs, x, y) else { return };
        self.doc.break_merge();
        self.cursor_x = None;
        match count {
            2 => {
                let (a, b) = self.doc.word_at(c);
                self.anchor = Some(a);
                self.cursor = b;
            }
            3 => {
                self.anchor = Some(Cursor::new(c.line, 0));
                self.cursor = if c.line + 1 < self.doc.len_lines() {
                    Cursor::new(c.line + 1, 0)
                } else {
                    Cursor::new(c.line, self.doc.line_len(c.line))
                };
            }
            _ => {
                if !extend || self.anchor.is_none() {
                    self.anchor = Some(if extend { self.cursor } else { c });
                }
                self.cursor = c;
            }
        }
        self.reveal = true;
    }

    /// Whether the point (relative to the text origin) is inside the selection.
    pub fn point_in_selection(&mut self, fs: &mut FontSystem, x: f32, y: f32) -> bool {
        let (Some(c), Some((a, z))) = (self.hit(fs, x, y), self.selection()) else { return false };
        (a.line, a.index) <= (c.line, c.index) && (c.line, c.index) < (z.line, z.index)
    }

    pub fn drag(&mut self, fs: &mut FontSystem, x: f32, y: f32) {
        if let Some(c) = self.hit(fs, x, y) {
            self.cursor = c;
            self.reveal = true;
        }
    }

    /// URL under a point: (doc line, byte range, text).
    pub fn url_at(&self, x: f32, y: f32) -> Option<(usize, Range<usize>, String)> {
        let run = self.buf.layout_runs().find(|r| y >= r.line_top && y < r.line_top + r.line_height)?;
        let g = run.glyphs.iter().find(|g| x >= g.x && x < g.x + g.w)?;
        let text = self.link_text(run.line_i, run.text);
        let r = search::find_urls(&text).into_iter().find(|r| g.start >= r.start && g.start < r.end)?;
        let (line, off) = self.segs[run.line_i];
        Some((line, r.start + off..r.end + off, text[r].to_owned()))
    }

    /// The text to look for links in on row `k`: the whole segment, even where
    /// the row is cut short, so a link running past the cut is seen whole.
    fn link_text<'a>(&self, k: usize, row: &'a str) -> std::borrow::Cow<'a, str> {
        if self.is_cut(k) { self.seg_text(k).into() } else { row.into() }
    }

    // ------------------------------------------------------------ drawing

    /// Draws the visible text into `area` (clip already set by the caller is
    /// not assumed). Returns the caret rectangle (x, y, h) if it is visible.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        fs: &mut FontSystem,
        cache: &mut SwashCache,
        cv: &mut Canvas,
        area: Rect,
        pad: f32,
        th: &Theme,
        s: f32,
        hover: Option<&(usize, Range<usize>)>,
    ) -> Option<(f32, f32, f32)> {
        let (ws, we) = (self.win, self.win_end());
        let sel = self.selection().filter(|(a, z)| z.line >= ws && a.line < we).map(|(a, z)| {
            let a = if a.line < ws { Cursor::default() } else { self.doc_to_win(a) };
            let z = if z.line >= we {
                let l = self.buf.lines.len() - 1;
                Cursor::new(l, self.buf.lines[l].text().len())
            } else {
                self.doc_to_win(z)
            };
            (a, z)
        });
        let wc = self.in_window(self.cursor).then(|| self.doc_to_win(self.cursor));
        let ox = area.x + pad - self.buf.scroll().horizontal;
        let oy = area.y;
        let px1 = s.max(1.0).round();
        let mut url_line = usize::MAX;
        let mut urls: Vec<(Range<usize>, bool)> = Vec::new();
        let mut caret = None;
        cv.set_clip(area);
        for run in self.buf.layout_runs() {
            let li = run.line_i;
            let top = oy + run.line_top;
            if let Some((a, z)) = sel.filter(|(a, z)| li >= a.line && li <= z.line) {
                let hl: Vec<(f32, f32)> = run.highlight(a, z).collect();
                if hl.is_empty() && run.glyphs.is_empty() && z.line > li {
                    cv.fill(Rect::new(area.x, top, area.w, run.line_height), th.sel);
                }
                let n = hl.len();
                for (k, (x, w)) in hl.into_iter().enumerate() {
                    let (mut x0, mut x1) = (ox + x, ox + x + w);
                    if k + 1 == n && z.line > li {
                        if run.rtl { x0 = area.x } else { x1 = area.right() }
                    }
                    cv.fill(Rect::new(x0, top, x1 - x0, run.line_height), th.sel);
                }
            }
            if li != url_line {
                url_line = li;
                // (range, suspicious) for each link on this line.
                let text = self.link_text(li, run.text);
                urls = search::find_urls(&text)
                    .into_iter()
                    .map(|r| {
                        let bad = linkcheck::is_suspicious(&text[r.clone()]);
                        (r, bad)
                    })
                    .collect();
            }
            for g in run.glyphs {
                // With word wrap off, most of a long segment is scrolled out of view
                // sideways: skip it rather than clip it pixel by pixel. The margin of a
                // line height covers glyph images reaching past their advance.
                let gx = ox + g.x;
                if gx + g.w < area.x - run.line_height || gx > area.right() + run.line_height {
                    continue;
                }
                let link = urls.iter().find(|(r, _)| g.start >= r.start && g.start < r.end).map(|(_, bad)| *bad);
                let in_url = link.is_some();
                let suspicious = link == Some(true);
                let selected = sel.is_some_and(|(a, z)| {
                    li >= a.line
                        && li <= z.line
                        && (a.line != li || g.end > a.index)
                        && (z.line != li || g.start < z.index)
                });
                let color = if selected {
                    th.sel_fg
                } else if suspicious {
                    th.danger
                } else if in_url {
                    th.link
                } else {
                    th.fg
                };
                let pg = g.physical((ox, oy + run.line_y), 1.0);
                cache.with_pixels(fs, pg.cache_key, color, |x, y, c| cv.blend(pg.x + x, pg.y + y, c));
                let (dl, off) = self.segs[li];
                let gs = g.start + off;
                let hovered = hover.is_some_and(|(hl, hr)| *hl == dl && gs >= hr.start && gs < hr.end);
                // Suspicious links are always underlined (doubly when hovered), so they stand out unprompted.
                if hovered || suspicious {
                    let c = if suspicious { th.danger } else { th.link };
                    cv.fill(Rect::new(ox + g.x, oy + run.line_y + 2.0 * s, g.w, px1), c);
                    if suspicious && hovered {
                        cv.fill(Rect::new(ox + g.x, oy + run.line_y + 2.0 * s + 2.0 * px1, g.w, px1), c);
                    }
                }
            }
            if let Some(wc) = wc.filter(|wc| wc.line == li)
                && let Some(x) = run.cursor_position(&wc)
            {
                caret = Some(((ox + x).round(), top, run.line_height));
            }
        }
        cv.reset_clip();
        caret
    }

    /// Number of lines currently held in the layout window (for diagnostics/tests).
    #[cfg(test)]
    pub fn window_len(&self) -> usize {
        self.buf.lines.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(text: &str) -> (FontSystem, View) {
        let mut fs = crate::gfx::font_system();
        let mut v = View::new(&mut fs, "", true);
        v.set_geometry(14.0, 18.0, 400.0, 18.0 * 20.0, true);
        v.set_text(text);
        v.prepare(&mut fs);
        (fs, v)
    }

    fn big(n: usize) -> String {
        (0..n).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn window_is_bounded() {
        let (_fs, v) = view(&big(100_000));
        assert!(v.window_len() < 200, "window holds {} lines", v.window_len());
    }

    #[test]
    fn navigation_across_window() {
        let (mut fs, mut v) = view(&big(100_000));
        v.motion(&mut fs, Motion::BufferEnd, false);
        v.prepare(&mut fs);
        assert_eq!(v.cursor.line, 99_999);
        for _ in 0..500 {
            v.motion(&mut fs, Motion::Up, true);
            v.prepare(&mut fs);
        }
        assert_eq!(v.cursor.line, 99_499);
        assert_eq!(v.selection().unwrap().1.line, 99_999);
        v.motion(&mut fs, Motion::BufferStart, false);
        v.prepare(&mut fs);
        assert_eq!(v.cursor.line, 0);
    }

    #[test]
    fn edits_mirror_into_window() {
        let (mut fs, mut v) = view(&big(1000));
        for _ in 0..10 {
            v.motion(&mut fs, Motion::Down, false);
        }
        v.type_text("X");
        v.replace_selection("\nnew\n", false);
        v.prepare(&mut fs);
        assert_eq!(
            (v.doc.line(10).as_ref(), v.doc.line(11).as_ref(), v.doc.line(12).as_ref()),
            ("X", "new", "line 10")
        );
        // Window lines must match the document exactly.
        assert_mirrors(&v);
        v.undo();
        v.undo();
        v.prepare(&mut fs);
        assert_eq!(v.doc.line(10), "line 10");
        assert_mirrors(&v);
    }

    #[test]
    fn scrolling_far_keeps_window_consistent() {
        let (mut fs, mut v) = view(&big(50_000));
        for _ in 0..300 {
            v.scroll_px(18.0 * 3.0);
            v.prepare(&mut fs);
        }
        let (_, top) = v.scroll_info();
        assert!((850..=950).contains(&top), "top = {top}");
        assert_mirrors(&v);
        assert!(v.window_len() < 200);
    }

    fn runs(v: &View) -> usize {
        v.buf.layout_runs().count()
    }

    /// Text held in the layout window.
    fn window_bytes(v: &View) -> usize {
        v.buf.lines.iter().map(|l| l.text().len()).sum()
    }

    #[test]
    fn window_is_bounded_in_bytes_for_long_lines() {
        // 300 lines of 20 KB. A window of whole-document line counts held ~150
        // of them (3 MB); bounded by segments it needs only a few.
        let line = "word ".repeat(4000);
        let (mut fs, mut v) = view(&vec![line.as_str(); 300].join("\n"));
        let cap = 600 * 1024;
        let check = |v: &View, what: &str| {
            assert!(window_bytes(v) < cap, "{what}: window holds {} bytes", window_bytes(v));
            assert_mirrors(v);
            assert!(runs(v) >= 20, "{what}: blank view at {:?}", v.scroll_info());
        };
        check(&v, "opened");
        for _ in 0..60 {
            v.scroll_px(18.0 * 40.0);
            v.prepare(&mut fs);
            check(&v, "scrolled");
        }
        v.scroll_to_line(150);
        v.prepare(&mut fs);
        assert_eq!(v.scroll_info().1, 150);
        check(&v, "jumped");
        v.motion(&mut fs, Motion::BufferEnd, false);
        v.prepare(&mut fs);
        assert_eq!(v.cursor.line, 299);
        check(&v, "at the end");
        for _ in 0..30 {
            v.motion(&mut fs, Motion::PageUp, false);
            v.prepare(&mut fs);
        }
        check(&v, "paged up");
        v.type_text("x");
        v.prepare(&mut fs);
        check(&v, "typed");
        // Moving row by row through long lines, the cursor never leaves the
        // (now small) window. With wrap off, each segment is one row.
        // 20 KB lines are 10 segments (rows) each; a window of 84 segments holds
        // about 15 lines. (Moving through long lines is slow in debug builds, so
        // this keeps to a few hundred moves.)
        let text: Vec<String> =
            (0..40).map(|i| if i % 2 == 0 { "w ".repeat(10_000) } else { "short".into() }).collect();
        let mut v = View::new(&mut fs, "", false);
        v.set_geometry(14.0, 18.0, 400.0, 18.0 * 20.0, false);
        v.set_text(&text.join("\n"));
        v.prepare(&mut fs);
        let (mut last, loads) = (0, v.loads);
        let mut step = |v: &mut View, m: Motion| {
            v.motion(&mut fs, m, false);
            v.prepare(&mut fs);
            assert!(v.in_window(v.cursor), "{:?} left the window", v.cursor);
        };
        // Down past the first window's lower edge...
        for _ in 0..110 {
            step(&mut v, Motion::Down);
            assert!(v.cursor.line >= last);
            last = v.cursor.line;
        }
        assert!(last > 17, "line {last}: past the first window");
        check(&v, "moved down");
        // ...and from the end, up past the last window's upper edge.
        step(&mut v, Motion::BufferEnd);
        last = v.cursor.line;
        assert_eq!(last, 39);
        for _ in 0..110 {
            step(&mut v, Motion::Up);
            assert!(v.cursor.line <= last);
            last = v.cursor.line;
        }
        assert!(last < 22, "line {last}: past the last window");
        check(&v, "moved up");
        for m in [Motion::PageUp, Motion::PageUp, Motion::PageDown, Motion::PageDown, Motion::PageDown] {
            step(&mut v, m);
        }
        check(&v, "paged");
        // The window moves now and then, not on every keystroke.
        assert!(v.loads - loads < 40, "{} window loads for 226 moves", v.loads - loads);
        // Normal files keep the window they always had: 20 visible rows and a
        // 64-line margin either side (only below, at the top of the file).
        let (mut fs, mut w) = view(&big(100_000));
        assert_eq!(w.window_len(), 20 + 64);
        w.scroll_to_line(50_000);
        w.prepare(&mut fs);
        assert_eq!(w.window_len(), 20 + 2 * 64);
    }

    #[test]
    fn big_jumps_still_lay_out() {
        let (mut fs, mut v) = view(&big(2000));
        for _ in 0..10 {
            v.scroll_px(18.0 * 300.0);
            v.prepare(&mut fs);
            assert!(runs(&v) >= 20, "blank view at top {:?}", v.scroll_info());
        }
        v.scroll_to_line(500);
        v.prepare(&mut fs);
        assert_eq!(v.scroll_info().1, 500);
        assert!(runs(&v) >= 20);
    }

    #[test]
    fn multi_line_insert_is_laid_out() {
        let (mut fs, mut v) = view("a\nb");
        v.replace_selection(&"x\n".repeat(30), false);
        v.prepare(&mut fs);
        assert!(runs(&v) >= 20);
    }

    #[test]
    fn shrinking_to_fit_scrolls_to_top() {
        let (mut fs, mut v) = view(&big(100));
        v.motion(&mut fs, Motion::BufferEnd, false);
        v.prepare(&mut fs);
        assert!(v.scroll_info().1 > 50);
        // Select from line 5 to the end and delete: the rest now fits in the view.
        v.anchor = Some(Cursor::new(5, 0));
        v.delete_selection();
        v.prepare(&mut fs);
        assert_eq!(v.scroll_info().1, 0);
        assert_eq!(v.buf.scroll().vertical, 0.0);
        assert_eq!(runs(&v), 6);
    }

    #[test]
    fn deleting_to_fit_shows_the_top() {
        let mut fs = crate::gfx::font_system();
        let mut v = View::new(&mut fs, "", true);
        // A view height that isn't a whole number of lines, as in a real window.
        v.set_geometry(14.0, 18.0, 400.0, 18.0 * 20.0 + 9.0, true);
        v.set_text(&big(40));
        v.prepare(&mut fs);
        v.motion(&mut fs, Motion::BufferEnd, false);
        v.prepare(&mut fs);
        for _ in 0..200 {
            v.backspace();
            v.prepare(&mut fs);
        }
        assert_eq!(v.scroll_info().1, 0);
        assert_eq!(v.buf.scroll().vertical, 0.0);
    }

    #[test]
    fn unchanged_geometry_keeps_scroll() {
        let (mut fs, mut v) = view(&big(1000));
        v.scroll_px(18.0 * 300.0);
        v.prepare(&mut fs);
        let top = v.scroll_info().1;
        assert!(top > 200);
        // Re-applying the same geometry (as on a tab switch) must not move the view,
        // even though the cursor is far away at the start.
        v.set_geometry(14.0, 18.0, 400.0, 18.0 * 20.0, true);
        v.prepare(&mut fs);
        assert_eq!(v.scroll_info().1, top);
        // A real change (e.g. a resize) keeps the top line too.
        v.set_geometry(14.0, 18.0, 300.0, 18.0 * 15.0, true);
        v.prepare(&mut fs);
        assert_eq!(v.scroll_info().1, top);
    }

    /// The layout window must mirror the document exactly: each segment's text
    /// matches its slice of the document line, and segments cover whole lines.
    fn assert_mirrors(v: &View) {
        for (k, l) in v.buf.lines.iter().enumerate() {
            let (line, start) = v.segs[k];
            let end = match v.segs.get(k + 1) {
                Some(&(nl, ns)) if nl == line => ns,
                _ => v.doc.line_len(line),
            };
            if k == 0 || v.segs[k - 1].0 != line {
                assert_eq!(start, 0, "segment {k} should start its line");
            }
            let whole = v.doc.line_slice(line, start, end);
            if v.buf.wrap() == Wrap::None {
                // With wrap off, a row may hold just the start of its segment.
                assert!(whole.starts_with(l.text()), "segment {k} of line {line}: {:?}", l.text());
            } else {
                assert_eq!(l.text(), whole, "segment {k} of line {line}");
            }
        }
        // Once the view is prepared, the cursor is never past the cut of its row.
        if v.in_window(v.cursor) && !v.reveal {
            let k = v.seg_of(v.cursor.line, v.cursor.index);
            assert!(!v.is_cut(k) || v.cursor.index - v.segs[k].1 < v.buf.lines[k].text().len(), "cursor past a cut");
        }
    }

    #[test]
    fn split_line_respects_limits_and_characters() {
        assert_eq!(split_line("short"), vec![0]);
        let text = "aé😀 ".repeat(5000); // multi-byte characters throughout
        let starts = split_line(&text);
        assert!(starts.len() > 1);
        for w in starts.windows(2) {
            assert!(w[1] > w[0] && w[1] - w[0] <= SEG + 64);
            assert!(text.is_char_boundary(w[1]));
        }
        // One enormous grapheme cluster still makes progress.
        let mut combining = String::from("a");
        combining.push_str(&"\u{301}".repeat(3000));
        let starts = split_line(&combining);
        assert!(starts.len() > 1 && starts.iter().all(|&i| combining.is_char_boundary(i)));
    }

    #[test]
    fn long_lines_are_built_a_segment_at_a_time() {
        // Building segments from the rope piece by piece gives the same split as
        // splitting the whole line.
        let texts = [
            "aé😀 ".repeat(5000),
            format!("a{}", "\u{301}".repeat(3000)),
            "x".repeat(SEG * 3 + 7),
            "abc def; ".repeat(2000),
            "y".repeat(SEG + 1),
        ];
        for text in texts {
            let (_fs, v) = view(&text);
            let starts: Vec<usize> = v.segs.iter().filter(|s| s.0 == 0).map(|s| s.1).collect();
            assert_eq!(starts, split_line(&text));
            assert_mirrors(&v);
        }
    }

    #[test]
    fn long_line_is_segmented_and_lazy() {
        let text = "abc def; ".repeat(600_000); // one 5.4 MB line
        let t = std::time::Instant::now();
        let (_fs, v) = view(&text);
        let elapsed = t.elapsed();
        assert!(v.window_len() > 2000, "{} segments", v.window_len());
        assert_mirrors(&v);
        // Only the visible segments are shaped.
        let shaped = v.buf.lines.iter().filter(|l| l.shape_opt().is_some()).count();
        assert!(shaped < 50, "{shaped} segments shaped");
        assert!(elapsed < std::time::Duration::from_secs(2), "took {elapsed:?}");
    }

    #[test]
    fn scrolling_a_long_line_frees_layout_behind_it() {
        // A 300 KB line is ~150 segments, all in one window. Paging through it
        // and back must free the layout of segments that left the view, and
        // every page must still lay out and match the document.
        let text = "lorem ipsum dolor, ".repeat(16_000);
        for wrap in [false, true] {
            let (mut fs, mut v) = view(&text);
            v.set_geometry(14.0, 18.0, 800.0, 600.0, wrap);
            v.prepare(&mut fs);
            let segs = v.window_len();
            assert!(segs > 100, "{segs} segments");
            let page = v.vis_rows as f32 * v.line_h();
            for dir in [1.0, -1.0] {
                for k in 0..400 {
                    if k % 2 == 0 {
                        v.scroll_px(dir * page);
                    } else {
                        v.motion(&mut fs, if dir > 0.0 { Motion::PageDown } else { Motion::PageUp }, false);
                    }
                    v.prepare(&mut fs);
                    assert!(v.buf.layout_runs().next().is_some(), "nothing visible (wrap {wrap})");
                }
                assert_mirrors(&v);
            }
            assert_eq!(v.buf.scroll().line, 0, "back at the top");
            assert!(v.released >= segs, "only {} of {segs} segments freed (wrap {wrap})", v.released);
            // Off-screen lines hold no layout; the visible ones do.
            let laid_out = v.buf.lines.iter().filter(|l| l.layout_opt().is_some()).count();
            assert!(laid_out > 0 && laid_out < 3 * v.vis_rows, "{laid_out} lines laid out");
        }
    }

    #[test]
    fn background_tab_drops_layout_and_redraws() {
        let text = "lorem ipsum dolor, ".repeat(16_000);
        let (mut fs, mut v) = view(&text);
        v.set_geometry(14.0, 18.0, 800.0, 600.0, false);
        v.scroll_px(10.0 * v.line_h());
        v.prepare(&mut fs);
        let runs = |v: &View| v.buf.layout_runs().map(|r| (r.line_i, r.text.len())).collect::<Vec<_>>();
        let before = runs(&v);
        assert!(!before.is_empty());
        v.release_layout();
        assert!(v.buf.lines.iter().all(|l| l.layout_opt().is_none() && l.shape_opt().is_none()));
        assert_mirrors(&v);
        v.prepare(&mut fs);
        assert_eq!(runs(&v), before, "the same rows come back");
    }

    #[test]
    fn editing_a_long_line() {
        let text = format!("{}\nnext", "word ".repeat(2000)); // 10 KB line + a short one
        let (mut fs, mut v) = view(&text);
        let segs_before = v.window_len();
        // Type in the middle of a segment: only that segment changes.
        v.cursor = Cursor::new(0, 3000);
        v.type_text("X");
        v.prepare(&mut fs);
        assert_eq!(v.window_len(), segs_before);
        assert_mirrors(&v);
        // Backspace and Delete across a segment boundary keep later segments shaped.
        let boundary = v.segs[1].1;
        v.buf.line_layout(&mut fs, 3);
        assert!(v.buf.lines[3].shape_opt().is_some(), "segment 3 was shaped");
        v.cursor = Cursor::new(0, boundary);
        v.backspace();
        assert!(v.buf.lines[3].shape_opt().is_some(), "untouched segment kept its shaping");
        v.prepare(&mut fs);
        assert_mirrors(&v);
        v.cursor = Cursor::new(0, v.segs[1].1);
        v.delete();
        v.prepare(&mut fs);
        assert_mirrors(&v);
        // Deleting an entire segment drops it cleanly without rebuilding the whole line.
        let (s1, s2) = (v.segs[1].1, v.segs[2].1);
        v.set_selection(Cursor::new(0, s1), Cursor::new(0, s2));
        v.delete_selection();
        v.prepare(&mut fs);
        assert_mirrors(&v);
        // Growing a segment past 2 * SEG splits only that segment.
        v.cursor = Cursor::new(0, 100);
        v.replace_selection(&"word ".repeat(1000), false);
        v.prepare(&mut fs);
        assert_mirrors(&v);
        // A newline in the middle re-splits the line and shifts later lines.
        v.cursor = Cursor::new(0, 5000);
        v.replace_selection("\n", false);
        v.prepare(&mut fs);
        assert_mirrors(&v);
        assert_eq!(v.doc.line(2), "next");
        // Undo everything: back to the original text.
        while v.doc.can_undo() {
            v.undo();
        }
        v.prepare(&mut fs);
        assert_mirrors(&v);
        assert_eq!(v.doc.to_string_eol("\n"), text);
    }

    #[test]
    fn motion_crosses_segment_boundaries() {
        let text = "x".repeat(5000);
        let (mut fs, mut v) = view(&text);
        let boundary = v.segs[1].1;
        v.cursor = Cursor::new(0, boundary + 1);
        v.motion(&mut fs, Motion::Left, false);
        v.prepare(&mut fs);
        assert_eq!(v.cursor.index, boundary);
        v.motion(&mut fs, Motion::Left, false); // must not get stuck on the boundary
        v.prepare(&mut fs);
        assert_eq!(v.cursor.index, boundary - 1);
        v.motion(&mut fs, Motion::Right, false);
        v.motion(&mut fs, Motion::Right, false);
        v.prepare(&mut fs);
        assert_eq!(v.cursor.index, boundary + 1);
        // Scrolling a single huge line works in segment units.
        let (total, _) = v.scroll_info();
        assert_eq!(total, v.window_len());
    }

    /// What's visible: (document line, byte, x) of each glyph inside the view,
    /// the cursor and selection, and the scroll position.
    fn visible(v: &View) -> (Vec<(usize, usize, i32)>, Cursor, Option<Cursor>, i32, (usize, usize)) {
        let (w, h) = (v.buf.size().0.unwrap(), v.buf.scroll().horizontal);
        let mut glyphs = Vec::new();
        for run in v.buf.layout_runs() {
            let (line, start) = v.segs[run.line_i];
            for g in run.glyphs {
                if g.x + g.w >= h && g.x + g.w <= h + w {
                    glyphs.push((line, start + g.start, (g.x * 4.0).round() as i32));
                }
            }
        }
        (glyphs, v.cursor, v.anchor, h.round() as i32, v.scroll_info())
    }

    #[test]
    fn cut_rows_look_and_behave_like_whole_ones() {
        // With wrap off, rows hold only what reaches past the right edge of the
        // view. Random clicks, motions, scrolling and edits must give exactly
        // what whole rows give: the same glyphs in the same places, cursor,
        // selection and scroll position.
        let mut text = String::new();
        for i in 0..60 {
            let line = match i % 8 {
                0 => "short".to_string(),
                1 => "word, ".repeat(140),                      // 840 bytes: one row
                2 => "a\tb\tcolumn\t".repeat(300),              // tabs, several segments
                3 => "lorem ipsum dolor sit amet ".repeat(800), // 21 KB: ten segments
                4 => "naïve café 日本語 e\u{301} ".repeat(150), // multi-byte, wide, combining
                5 => "see https://example.com/a?q=1 and ".repeat(90),
                6 => "שלום עולם hello ".repeat(150), // right-to-left
                _ => String::new(),
            };
            text += &line;
            text.push('\n');
        }
        let mut fs = crate::gfx::font_system();
        let make = |fs: &mut FontSystem, whole: bool| {
            let mut v = View::new(fs, "", false);
            v.whole_rows = whole;
            v.set_geometry(14.0, 18.0, 500.0, 18.0 * 15.0, false);
            v.set_text(&text);
            v.prepare(fs);
            v
        };
        let (mut cut, mut whole) = (make(&mut fs, false), make(&mut fs, true));
        let mut seed: u64 = 0x5eed;
        let mut rnd = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let motions = [
            Motion::Left,
            Motion::Right,
            Motion::Up,
            Motion::Down,
            Motion::Home,
            Motion::End,
            Motion::PageUp,
            Motion::PageDown,
            Motion::NextWord,
            Motion::PreviousWord,
        ];
        for step in 0..600 {
            let op = rnd(100);
            let (mx, my) = (rnd(520) as f32, rnd(270) as f32);
            let m = motions[rnd(motions.len() as u64) as usize];
            let (sh, sv, shift) = (rnd(4000) as f32 - 1000.0, rnd(400) as f32 - 200.0, rnd(3) == 0);
            for v in [&mut cut, &mut whole] {
                let h = v.h_scroll();
                match op {
                    0..40 => v.motion(&mut fs, m, shift),
                    40..55 => v.click(&mut fs, mx + h, my, 1 + (op % 3) as u8, shift),
                    55..65 => v.scroll_h(sh),
                    65..72 => v.scroll_px(sv),
                    72..76 => v.motion(&mut fs, Motion::BufferEnd, shift),
                    76..80 => v.motion(&mut fs, Motion::BufferStart, false),
                    80..90 => v.type_text("x"),
                    90..95 => v.backspace(),
                    _ => v.drag(&mut fs, mx + h + 300.0, my),
                }
                v.prepare(&mut fs);
            }
            assert_mirrors(&cut);
            let (a, b) = (visible(&cut), visible(&whole));
            assert_eq!(a.1, b.1, "step {step} (op {op}, {m:?}): cursor");
            assert_eq!(a.2, b.2, "step {step} (op {op}): selection");
            assert_eq!(a.3, b.3, "step {step} (op {op}): horizontal scroll");
            assert_eq!(a.4, b.4, "step {step} (op {op}): vertical scroll");
            assert_eq!(a.0, b.0, "step {step} (op {op}): visible glyphs");
            assert_eq!(
                cut.doc.text_range(Cursor::default(), cut.doc.end()).len(),
                whole.doc.text_range(Cursor::default(), whole.doc.end()).len()
            );
        }
        // And it holds far less: rows are cut to the view.
        let held = |v: &View| v.buf.lines.iter().map(|l| l.text().len()).sum::<usize>();
        let (cut, whole) = (make(&mut fs, false), make(&mut fs, true));
        assert!(held(&cut) * 3 < held(&whole), "{} vs {} bytes", held(&cut), held(&whole));
    }

    #[test]
    fn horizontal_scroll_range_matches_the_widest_row() {
        let mut fs = crate::gfx::font_system();
        // Lines of 10 to 310 words, a few multi-byte, and one long line split
        // into segments.
        let mut text = String::new();
        for i in 0..300 {
            let n = 10 + (i * 37) % 300;
            text += &if i % 5 == 0 { "日本語 café ".repeat(n / 2) } else { "word, ".repeat(n) };
            text.push('\n');
        }
        text += &"x".repeat(20_000);
        let make = |fs: &mut FontSystem, whole: bool| {
            let mut v = View::new(fs, "", false);
            v.whole_rows = whole;
            v.set_geometry(14.0, 18.0, 600.0, 18.0 * 20.0, false);
            v.set_text(&text);
            v.prepare(fs);
            v
        };
        let (mut cut, mut whole) = (make(&mut fs, false), make(&mut fs, true));
        for top in [0, 40, 150, 299, 305] {
            for v in [&mut cut, &mut whole] {
                v.scroll_to_line(top);
                v.prepare(&mut fs);
            }
            // Whole rows are all laid out near the view, so this one is exact...
            let exact = whole.h_extent();
            let widest = whole.buf.layout_runs().map(|r| r.line_w).fold(0.0, f32::max);
            assert!(exact >= widest, "top {top}: {exact} < {widest}");
            // ...and cut rows are estimated close to it.
            let est = cut.h_extent();
            assert!((est - exact).abs() < exact * 0.1, "top {top}: estimated {est}, exact {exact}");
            // Scrolling all the way right goes to the end of the widest row near
            // the view (which may be off screen), so every visible row's end is
            // reachable.
            let started = std::time::Instant::now();
            cut.scroll_h(1e9);
            assert!(started.elapsed().as_millis() < 20, "{:?}", started.elapsed());
            let h = cut.h_scroll();
            assert_eq!(h, cut.h_max());
            cut.prepare(&mut fs);
            let w = cut.buf.size().0.unwrap();
            let end = cut.buf.layout_runs().map(|r| r.line_w).fold(0.0, f32::max);
            assert!(end <= h + w, "top {top}: row ends at {end}, past the view {h}..{}", h + w);
            assert!(
                (h + w - cut.h_extent()).abs() < 0.02 * (h + w),
                "top {top}: the range moved: {} to {}",
                h + w,
                cut.h_extent()
            );
            cut.scroll_h(-1e9);
            assert_eq!(cut.h_scroll(), 0.0);
        }
        // A view scrolled further right than the range (to follow the cursor)
        // can still go back, but no further right.
        cut.set_h_scroll(cut.h_max() + 500.0);
        let h = cut.h_scroll();
        cut.scroll_h(100.0);
        assert_eq!(cut.h_scroll(), h);
        cut.scroll_h(-100.0);
        assert_eq!(cut.h_scroll(), h - 100.0);
        // Nothing to scroll with word wrap on.
        let mut v = View::new(&mut fs, "", true);
        v.set_geometry(14.0, 18.0, 600.0, 18.0 * 20.0, true);
        v.set_text(&text);
        v.prepare(&mut fs);
        v.set_h_scroll(300.0);
        assert_eq!((v.h_extent(), v.h_scroll()), (0.0, 0.0));
    }

    #[test]
    fn page_keys_pressed_before_a_frame_still_go_a_page_each() {
        // A held Page Down can press again before the view has been redrawn.
        // Each press must still move a page, as when a frame came between.
        let text: Vec<String> = (0..400)
            .map(|i| if i % 3 == 0 { format!("{i} {}", "long line, ".repeat(60)) } else { format!("{i}") })
            .collect();
        for wrap in [false, true] {
            let mut ends = Vec::new();
            for frames in [true, false] {
                let (mut fs, mut v) = view(&text.join("\n"));
                v.set_geometry(14.0, 18.0, 400.0, 18.0 * 20.0, wrap);
                v.prepare(&mut fs);
                for _ in 0..4 {
                    v.motion(&mut fs, Motion::PageDown, false);
                    if frames {
                        v.prepare(&mut fs);
                    }
                }
                v.prepare(&mut fs);
                ends.push((v.cursor.line, v.cursor.index, v.top_pos()));
            }
            assert_eq!(ends[0], ends[1], "wrap {wrap}");
            assert!(ends[0].0 > 8, "wrap {wrap}: only reached {:?}", ends[0]);
        }
    }
}
