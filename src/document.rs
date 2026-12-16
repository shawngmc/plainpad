//! The document: a rope holding the full text (with `\n` line breaks) plus
//! undo/redo history. Positions are `cosmic_text::Cursor`s whose `line` is a
//! document line and `index` a byte offset within that line.

use cosmic_text::Cursor;
use ropey::Rope;
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::VecDeque;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

/// One document's undo and redo history may use about this much memory; beyond
/// it, steps are dropped (redo steps first, then the oldest undo steps; the most
/// recent undo step is always kept).
const UNDO_BUDGET: usize = 16 * 1024 * 1024;

/// All documents' history together may use about this much: beyond it, the app
/// trims background tabs' history first (see [`history_total`]).
pub const SHARED_UNDO_BUDGET: usize = 32 * 1024 * 1024;

thread_local! {
    /// Memory used by the history of every document (they all live on the UI thread).
    static HISTORY_TOTAL: Cell<usize> = const { Cell::new(0) };
}

/// Memory used by the undo and redo history of every document (approximate).
pub fn history_total() -> usize {
    HISTORY_TOTAL.with(Cell::get)
}

/// Trims history until all documents' together fits [`SHARED_UNDO_BUDGET`]:
/// the oldest steps of `background` documents first, those with the most
/// history first, then `current`'s. Each keeps its most recent step.
pub fn trim_shared(mut background: Vec<&mut Document>, current: Vec<&mut Document>) {
    let mut excess = history_total().saturating_sub(SHARED_UNDO_BUDGET);
    background.sort_by_key(|d| std::cmp::Reverse(d.history_bytes));
    for doc in background.into_iter().chain(current) {
        if excess == 0 {
            break;
        }
        let limit = doc.history_bytes.saturating_sub(excess);
        excess = excess.saturating_sub(doc.trim_history(limit));
    }
}

/// The shape of a piece of text: enough to find where it ends without a copy.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Extent {
    /// Line breaks in it.
    breaks: usize,
    /// Bytes after the last line break (or in all of it, without one).
    tail: usize,
}

impl Extent {
    fn of(text: &str) -> Self {
        match text.rfind('\n') {
            None => Extent { breaks: 0, tail: text.len() },
            Some(i) => Extent { breaks: text.matches('\n').count(), tail: text.len() - i - 1 },
        }
    }

    /// Position just past this text when it starts at `start`.
    fn end(self, start: Cursor) -> Cursor {
        if self.breaks == 0 {
            Cursor::new(start.line, start.index + self.tail)
        } else {
            Cursor::new(start.line + self.breaks, self.tail)
        }
    }
}

/// One reversible change.
enum Op {
    /// A replacement at `start`. Of its two texts, the one now in the document
    /// is only described (`present`), since the document holds it; the other is
    /// kept (`stored`). On the undo stack, `present` is the inserted text and
    /// `stored` the removed text; undoing or redoing swaps them. So inserting
    /// (typing, pasting) costs no copy of the text.
    Edit { start: Cursor, stored: String, present: Extent },
    /// Replace All: many single-line matches replaced by the same text.
    Many(Many),
}

/// Replace All, stored compactly: a few bytes per match instead of two strings
/// each. Neither the matches nor the replacement contain line breaks.
struct Many {
    /// Match positions (line, byte index) before the edit, ascending.
    starts: Vec<(usize, usize)>,
    /// Each match's original text, concatenated (they can differ in case).
    removed: String,
    removed_lens: Vec<u32>,
    inserted: String,
}

impl Op {
    /// Approximate memory use, for the undo budget.
    fn bytes(&self) -> usize {
        std::mem::size_of::<Op>()
            + match self {
                Op::Edit { stored, .. } => stored.capacity(),
                Op::Many(m) => {
                    m.starts.capacity() * std::mem::size_of::<(usize, usize)>()
                        + m.removed.capacity()
                        + m.removed_lens.capacity() * 4
                        + m.inserted.capacity()
                }
            }
    }
}

/// One undo step: the changes it made, in the order they were made.
struct Group {
    ops: Vec<Op>,
    bytes: usize,
}

impl Group {
    fn new(ops: Vec<Op>) -> Self {
        let bytes = ops.iter().map(Op::bytes).sum();
        Self { ops, bytes }
    }
}

/// Which document lines an edit touched, for updating the layout window.
#[derive(Clone, Copy, Debug)]
pub struct EditResult {
    /// Start of the edit, and the end of the replaced text (before the edit).
    pub start: Cursor,
    pub old_end: Cursor,
    pub first: usize,
    /// Last line of the edited range before the edit.
    pub old_last: usize,
    /// Last line of the edited range after the edit.
    pub new_last: usize,
    /// End of the inserted text.
    pub end: Cursor,
}

pub fn order(a: Cursor, b: Cursor) -> (Cursor, Cursor) {
    if (a.line, a.index) <= (b.line, b.index) { (a, b) } else { (b, a) }
}

/// Position just past `text` when inserted at `start`.
fn end_of(start: Cursor, text: &str) -> Cursor {
    Extent::of(text).end(start)
}

fn normalize(text: &str) -> Cow<'_, str> {
    if text.contains('\r') { Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n")) } else { Cow::Borrowed(text) }
}

/// One change, for the crash-recovery journal: `remove` bytes at byte offset
/// `at` were replaced by `insert`.
#[derive(Clone, Debug, PartialEq)]
pub struct JournalOp {
    pub at: usize,
    pub remove: usize,
    pub insert: String,
}

/// Changes since the journal was last taken; see [`Document::take_journal`].
pub struct Journal {
    /// Identifies the state the journal started from. It changes when the
    /// document is saved, or the journal restarted.
    pub epoch: u64,
    /// The journal started from the saved text (so the saved file is a valid base).
    pub from_saved: bool,
    /// None if changes were too big to journal; the whole text must be written.
    pub ops: Option<Vec<JournalOp>>,
}

/// Applies journal entries to `rope`, checking each lands inside the text and
/// on character boundaries (a damaged journal must not panic).
pub fn replay(rope: &mut Rope, ops: &[JournalOp]) -> Result<(), String> {
    for op in ops {
        let end = op.at.checked_add(op.remove).filter(|&e| e <= rope.len_bytes()).ok_or("edit past the end")?;
        let (ca, cb) = (rope.byte_to_char(op.at), rope.byte_to_char(end));
        if rope.char_to_byte(ca) != op.at || rope.char_to_byte(cb) != end {
            return Err("edit inside a character".into());
        }
        rope.remove(ca..cb);
        rope.insert(ca, &op.insert);
    }
    Ok(())
}

/// Unwritten journal entries beyond this give up on journaling until the next full snapshot.
const JOURNAL_CAP: usize = 16 * 1024 * 1024;

/// Off when crash recovery couldn't start: nothing would ever take the journal,
/// so each document would hold up to [`JOURNAL_CAP`] of edits for nothing.
static JOURNALING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Stops all documents keeping a journal (crash recovery is unavailable).
pub fn disable_journal() {
    JOURNALING.store(false, std::sync::atomic::Ordering::Relaxed);
}

fn next_epoch() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub struct Document {
    rope: Rope,
    undo: VecDeque<Group>,
    redo: Vec<Group>,
    /// Memory used by `undo` and `redo` together (approximate).
    history_bytes: usize,
    /// Undo steps dropped from the front to stay within the budget.
    evicted: usize,
    /// History depth (`evicted + undo.len()`) at the last save; `None` if that
    /// state is unreachable.
    saved: Option<usize>,
    can_merge: bool,
    /// Bumped on every change to the text, so autosave knows what's new.
    version: u64,
    /// Edits not yet handed to crash recovery, and how much memory they use.
    journal: Vec<JournalOp>,
    journal_bytes: usize,
    /// A change was too big to journal (Replace All, or too much unwritten).
    journal_broken: bool,
    epoch: u64,
    epoch_from_saved: bool,
}

impl Document {
    pub fn new(text: &str) -> Self {
        Self::from_rope(Rope::from_str(&normalize(text)))
    }

    /// Takes an already-normalised (`\n`-only) rope, e.g. from the streaming loader.
    pub fn from_rope(rope: Rope) -> Self {
        Self {
            rope,
            undo: VecDeque::new(),
            redo: Vec::new(),
            history_bytes: 0,
            evicted: 0,
            saved: Some(0),
            can_merge: false,
            version: 0,
            journal: Vec::new(),
            journal_bytes: 0,
            journal_broken: false,
            epoch: next_epoch(),
            epoch_from_saved: true,
        }
    }

    /// Changes whenever the text does.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// A cheap copy of the text (ropes share their contents), for writing a
    /// snapshot on another thread.
    pub fn snapshot(&self) -> Rope {
        self.rope.clone()
    }

    /// The text, for searching and saving (on this thread; use [`Self::snapshot`] for another).
    pub fn rope(&self) -> &Rope {
        &self.rope
    }

    /// Absolute byte offset of a position.
    pub fn offset(&self, c: Cursor) -> usize {
        self.rope.line_to_byte(c.line) + c.index
    }

    /// The position at an absolute byte offset.
    pub fn cursor_at(&self, byte: usize) -> Cursor {
        let line = self.rope.byte_to_line(byte);
        Cursor::new(line, byte - self.rope.line_to_byte(line))
    }

    fn depth(&self) -> usize {
        self.evicted + self.undo.len()
    }

    pub fn len_lines(&self) -> usize {
        self.rope.len_lines()
    }

    /// Line text without its trailing newline. Borrowed when contiguous in the rope.
    pub fn line(&self, i: usize) -> Cow<'_, str> {
        let mut s: Cow<str> = self.rope.line(i).into();
        if s.ends_with('\n') {
            match &mut s {
                Cow::Borrowed(b) => *b = &b[..b.len() - 1],
                Cow::Owned(o) => {
                    o.pop();
                }
            }
        }
        s
    }

    pub fn line_len(&self, i: usize) -> usize {
        let l = self.rope.line(i);
        l.len_bytes() - (l.len_chars() > 0 && l.char(l.len_chars() - 1) == '\n') as usize
    }

    pub fn end(&self) -> Cursor {
        let l = self.len_lines() - 1;
        Cursor::new(l, self.line_len(l))
    }

    fn char_idx(&self, c: Cursor) -> usize {
        self.rope.byte_to_char(self.rope.line_to_byte(c.line) + c.index)
    }

    /// Number of chars between two positions (O(log n)).
    pub fn chars_between(&self, a: Cursor, b: Cursor) -> usize {
        let (a, b) = order(a, b);
        self.char_idx(b) - self.char_idx(a)
    }

    pub fn text_range(&self, a: Cursor, b: Cursor) -> String {
        let (a, b) = order(a, b);
        self.rope.slice(self.char_idx(a)..self.char_idx(b)).to_string()
    }

    /// Whole text with `\n` replaced by `eol`.
    #[cfg(test)]
    pub fn to_string_eol(&self, eol: &str) -> String {
        let mut s = String::with_capacity(self.rope.len_bytes() + self.len_lines() * (eol.len() - 1));
        for chunk in self.rope.chunks() {
            if eol == "\n" {
                s.push_str(chunk);
            } else {
                for (i, part) in chunk.split('\n').enumerate() {
                    if i > 0 {
                        s.push_str(eol);
                    }
                    s.push_str(part);
                }
            }
        }
        s
    }

    /// Clamps a position to the document and to a char boundary.
    pub fn clamp(&self, c: Cursor) -> Cursor {
        let line = c.line.min(self.len_lines() - 1);
        let index = self.floor_index(line, c.index.min(self.line_len(line)));
        Cursor { line, index, affinity: c.affinity }
    }

    /// Byte `i` of line `line` (at most its length) rounded down to a char
    /// boundary, from the rope: no copy of the (possibly huge) line.
    pub fn floor_index(&self, line: usize, i: usize) -> usize {
        let base = self.rope.line_to_byte(line);
        self.rope.char_to_byte(self.rope.byte_to_char(base + i)) - base
    }

    fn replace_raw(&mut self, a: Cursor, b: Cursor, text: &str) -> (String, EditResult) {
        self.version += 1;
        let (ca, cb) = (self.char_idx(a), self.char_idx(b));
        // Exactly sized: undo history keeps it, and it can be large.
        let slice = self.rope.slice(ca..cb);
        let mut removed = String::with_capacity(slice.len_bytes());
        slice.chunks().for_each(|c| removed.push_str(c));
        let at = self.offset(a);
        self.rope.remove(ca..cb);
        self.rope.insert(ca, text);
        self.journal_push(at, removed.len(), text);
        let end = end_of(a, text);
        (removed, EditResult { start: a, old_end: b, first: a.line, old_last: b.line, new_last: end.line, end })
    }

    fn record(&mut self, ops: Vec<Op>, merge: bool) {
        if self.saved.is_some_and(|s| s > self.depth()) {
            self.saved = None;
        }
        let freed: usize = self.redo.drain(..).map(|g| g.bytes).sum();
        let at_save = self.saved == Some(self.depth());
        let group = Group::new(ops);
        self.set_history(self.history_bytes - freed + group.bytes);
        match self.undo.back_mut() {
            Some(g) if merge && self.can_merge && !at_save => {
                g.bytes += group.bytes;
                g.ops.extend(group.ops);
            }
            _ => self.undo.push_back(group),
        }
        self.can_merge = merge;
        self.trim_history(UNDO_BUDGET);
    }

    /// Updates this document's history size, and the total over all documents.
    fn set_history(&mut self, bytes: usize) {
        HISTORY_TOTAL.with(|t| t.set(t.get() - self.history_bytes + bytes));
        self.history_bytes = bytes;
    }

    /// Drops history steps while it uses more than `limit` bytes: redo steps
    /// first, furthest first (redoing a big paste can be done by pasting
    /// again), then the oldest undo steps, keeping the most recent one. Returns
    /// the bytes freed.
    pub fn trim_history(&mut self, limit: usize) -> usize {
        let before = self.history_bytes;
        let mut bytes = before;
        while bytes > limit && (!self.redo.is_empty() || self.undo.len() > 1) {
            if !self.redo.is_empty() {
                bytes -= self.redo.remove(0).bytes;
                // A saved state among the dropped redo steps can't be reached any more.
                if self.saved.is_some_and(|s| s > self.depth() + self.redo.len()) {
                    self.saved = None;
                }
            } else {
                bytes -= self.undo.pop_front().expect("len > 1").bytes;
                self.evicted += 1;
            }
        }
        if bytes < before {
            self.set_history(bytes);
            crate::mem::trim();
        }
        before - bytes
    }

    /// Memory used by undo/redo history (approximate).
    #[cfg(test)]
    fn history_bytes(&self) -> usize {
        self.history_bytes
    }

    /// Replaces the range `a..b` with `text`, recording it for undo. With
    /// `merge`, it joins the previous undo step if that was also mergeable.
    pub fn replace(&mut self, a: Cursor, b: Cursor, text: &str, merge: bool) -> EditResult {
        let (a, b) = order(a, b);
        let text = normalize(text);
        let (removed, res) = self.replace_raw(a, b, &text);
        if !(removed.is_empty() && text.is_empty()) {
            self.record(vec![Op::Edit { start: a, stored: removed, present: Extent::of(&text) }], merge);
        }
        res
    }

    /// Replaces many non-overlapping single-line ranges (sorted ascending) as one
    /// undo step, stored compactly.
    #[cfg(test)]
    pub fn replace_many(&mut self, ranges: &[(Cursor, Cursor)], text: &str) {
        if ranges.is_empty() {
            return;
        }
        let text = normalize(text);
        let single_line = !text.contains('\n') && ranges.iter().all(|(a, b)| a.line == b.line);
        if !single_line {
            // Not expected from Replace All, but keep it correct: one plain op per range.
            let mut ops = Vec::with_capacity(ranges.len());
            for &(a, b) in ranges.iter().rev() {
                let (removed, _) = self.replace_raw(a, b, &text);
                ops.push(Op::Edit { start: a, stored: removed, present: Extent::of(&text) });
            }
            self.record(ops, false);
            return;
        }
        let abs: Vec<Range<usize>> = ranges.iter().map(|&(a, b)| self.offset(a)..self.offset(b)).collect();
        let p = prepare_replace_all(&self.rope, &abs, &text);
        self.apply_prepared(p);
    }

    /// Installs a Replace All computed by [`prepare_replace_all`] (possibly on
    /// another thread, from a snapshot of this exact text).
    pub fn apply_prepared(&mut self, p: Prepared) {
        self.version += 1;
        self.journal_break();
        self.rope = p.rope;
        self.record(vec![Op::Many(p.many)], false);
    }

    /// Puts back the stored text of an edit in place of the present one, keeping
    /// the text it takes out instead (undo and redo are the same swap).
    /// Returns the end of the text put back, where the cursor goes.
    fn swap(&mut self, start: Cursor, stored: &mut String, present: &mut Extent) -> Cursor {
        let back = Extent::of(stored);
        let (taken, _) = self.replace_raw(start, present.end(start), stored);
        *stored = taken;
        *present = back;
        back.end(start)
    }

    /// Reverts one op, returning where the cursor should go.
    fn revert(&mut self, op: &mut Op) -> Cursor {
        match op {
            Op::Edit { start, stored, present } => self.swap(*start, stored, present),
            Op::Many(m) if rebuild_pays(m, &self.rope) => {
                self.version += 1;
                self.journal_break();
                self.rope = splice_many(&self.rope, m, false);
                let (l, i) = m.starts[0];
                Cursor::new(l, i + m.removed_lens[0] as usize)
            }
            Op::Many(m) => {
                // Restore left to right: everything before each match is then back to
                // its original text, so the match sits at its original position.
                let mut off = 0;
                for (&(l, i), &rl) in m.starts.iter().zip(&m.removed_lens) {
                    let rl = rl as usize;
                    let a = Cursor::new(l, i);
                    self.replace_raw(a, Cursor::new(l, i + m.inserted.len()), &m.removed[off..off + rl]);
                    off += rl;
                }
                let (l, i) = m.starts[0];
                Cursor::new(l, i + m.removed_lens[0] as usize)
            }
        }
    }

    /// Re-applies one op, returning where the cursor should go.
    fn reapply(&mut self, op: &mut Op) -> Cursor {
        match op {
            Op::Edit { start, stored, present } => self.swap(*start, stored, present),
            Op::Many(m) if rebuild_pays(m, &self.rope) => {
                self.version += 1;
                self.journal_break();
                self.rope = splice_many(&self.rope, m, true);
                let (l, i) = m.starts[0];
                Cursor::new(l, i + m.inserted.len())
            }
            Op::Many(m) => {
                for (&(l, i), &rl) in m.starts.iter().zip(&m.removed_lens).rev() {
                    self.replace_raw(Cursor::new(l, i), Cursor::new(l, i + rl as usize), &m.inserted);
                }
                let (l, i) = m.starts[0];
                Cursor::new(l, i + m.inserted.len())
            }
        }
    }

    /// Ends the current typing group so the next edit starts a new undo step.
    pub fn break_merge(&mut self) {
        self.can_merge = false;
    }

    pub fn undo(&mut self) -> Option<Cursor> {
        let mut group = self.undo.pop_back()?;
        let mut cursor = Cursor::default();
        for op in group.ops.iter_mut().rev() {
            cursor = self.revert(op);
        }
        let group = self.restore(group);
        self.redo.push(group);
        // Undoing an insertion keeps its text for redo, which may go over budget.
        self.trim_history(UNDO_BUDGET);
        Some(cursor)
    }

    pub fn redo(&mut self) -> Option<Cursor> {
        let mut group = self.redo.pop()?;
        let mut cursor = Cursor::default();
        for op in &mut group.ops {
            cursor = self.reapply(op);
        }
        let group = self.restore(group);
        self.undo.push_back(group);
        self.trim_history(UNDO_BUDGET);
        Some(cursor)
    }

    /// Accounts for a step whose ops were just swapped (undone or redone): what
    /// it keeps changed.
    fn restore(&mut self, mut group: Group) -> Group {
        let before = group.bytes;
        group.bytes = group.ops.iter().map(Op::bytes).sum();
        self.set_history(self.history_bytes - before + group.bytes);
        self.can_merge = false;
        if before.max(group.bytes) > 1024 * 1024 {
            crate::mem::trim(); // a large step allocated and freed temporary text
        }
        group
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn is_dirty(&self) -> bool {
        Some(self.depth()) != self.saved
    }

    pub fn mark_saved(&mut self) {
        self.saved = Some(self.depth());
        self.can_merge = false;
        self.restart_journal();
    }

    // ------------------------------------------------------------ journal

    fn journal_push(&mut self, at: usize, remove: usize, insert: &str) {
        if self.journal_broken {
            return;
        }
        // Checked before copying, so a huge paste isn't copied only to be dropped.
        let bytes = insert.len() + std::mem::size_of::<JournalOp>();
        if !JOURNALING.load(std::sync::atomic::Ordering::Relaxed) || self.journal_bytes + bytes > JOURNAL_CAP {
            return self.journal_break();
        }
        self.journal_bytes += bytes;
        self.journal.push(JournalOp { at, remove, insert: insert.to_owned() });
    }

    fn journal_break(&mut self) {
        self.journal_broken = true;
        self.journal = Vec::new();
        self.journal_bytes = 0;
    }

    /// Starts the journal afresh from the current text.
    pub fn restart_journal(&mut self) {
        self.journal = Vec::new();
        self.journal_bytes = 0;
        self.journal_broken = false;
        self.epoch = next_epoch();
        self.epoch_from_saved = !self.is_dirty();
    }

    /// Whether there are journal entries waiting (or the journal broke).
    pub fn journal_pending(&self) -> bool {
        self.journal_broken || !self.journal.is_empty()
    }

    /// Hands over the changes since the last call (or since the journal
    /// started). Applied in order to the text as it was then, they give the
    /// text now. If they couldn't be kept, the journal restarts from the
    /// current text and `ops` is None: the caller must record the whole text.
    pub fn take_journal(&mut self) -> Journal {
        if self.journal_broken {
            self.restart_journal();
            return Journal { epoch: self.epoch, from_saved: self.epoch_from_saved, ops: None };
        }
        self.journal_bytes = 0;
        let ops = std::mem::take(&mut self.journal);
        Journal { epoch: self.epoch, from_saved: self.epoch_from_saved, ops: Some(ops) }
    }

    /// Previous code point (Backspace deletes one code point, as most editors do).
    pub fn prev_char(&self, c: Cursor) -> Cursor {
        if c.index == 0 {
            return if c.line == 0 { c } else { Cursor::new(c.line - 1, self.line_len(c.line - 1)) };
        }
        // Straight from the rope: no copy of the (possibly huge) line.
        let ci = self.char_idx(c);
        let prev = self.rope.char_to_byte(ci - 1) - self.rope.line_to_byte(c.line);
        Cursor::new(c.line, prev)
    }

    /// Next grapheme cluster boundary (Delete removes a whole cluster).
    pub fn next_grapheme(&self, c: Cursor) -> Cursor {
        let len = self.line_len(c.line);
        if c.index >= len {
            return if c.line + 1 < self.len_lines() { Cursor::new(c.line + 1, 0) } else { c };
        }
        // Look at a small window after the cursor rather than copying the whole line.
        // A cluster longer than the window is cut at the window's end, which still
        // deletes valid characters.
        let ci = self.char_idx(c);
        let line_end = self.char_idx(Cursor::new(c.line, len));
        let ahead: String = self.rope.slice(ci..line_end.min(ci + 64)).to_string();
        let g = ahead.graphemes(true).next().map_or(0, str::len);
        Cursor::new(c.line, c.index + g)
    }

    /// Text of line `line` between byte offsets `a` and `b` (char boundaries).
    pub fn line_slice(&self, line: usize, a: usize, b: usize) -> String {
        let base = self.rope.line_to_byte(line);
        let (ca, cb) = (self.rope.byte_to_char(base + a), self.rope.byte_to_char(base + b));
        self.rope.slice(ca..cb).to_string()
    }

    /// Bytes `r` of line `line`, without copying the rest of the line. None
    /// unless the range lies within the line, on char boundaries.
    pub fn line_get(&self, line: usize, r: Range<usize>) -> Option<Cow<'_, str>> {
        if line >= self.len_lines() || r.start > r.end || r.end > self.line_len(line) {
            return None;
        }
        let base = self.rope.line_to_byte(line);
        let (a, b) = (base + r.start, base + r.end);
        let on_boundary = |i: usize| self.rope.char_to_byte(self.rope.byte_to_char(i)) == i;
        (on_boundary(a) && on_boundary(b)).then(|| self.rope.byte_slice(a..b).into())
    }

    /// 1-based column (in characters) of a position, without copying the line.
    pub fn column(&self, c: Cursor) -> usize {
        self.chars_between(Cursor::new(c.line, 0), c) + 1
    }

    /// The word (or run of whitespace/punctuation) containing `c`. Looks at a
    /// window around `c` rather than copying the whole line; a word longer than
    /// that is cut at the window's edge (still a valid selection).
    pub fn word_at(&self, c: Cursor) -> (Cursor, Cursor) {
        const AROUND: usize = 256;
        let len = self.line_len(c.line);
        let start = self.floor_index(c.line, c.index.min(len).saturating_sub(AROUND));
        let end = self.floor_index(c.line, (c.index + AROUND).min(len));
        let window = self.line_slice(c.line, start, end);
        let mut found = (end, end);
        for (i, w) in window.split_word_bound_indices() {
            if c.index < start + i + w.len() {
                found = (start + i, start + i + w.len());
                break;
            }
        }
        (Cursor::new(c.line, found.0), Cursor::new(c.line, found.1))
    }

    /// The URL containing `c`, if any. Looks at a window around `c` rather than
    /// copying the whole line, so opening the context menu on a multi-megabyte
    /// line stays instant.
    pub fn url_at(&self, c: Cursor) -> Option<String> {
        const AROUND: usize = 2048;
        let len = self.line_len(c.line);
        let idx = c.index.min(len);
        let raw_start = idx.saturating_sub(AROUND);
        // Step back one extra byte before snapping so a non-zero `start` can
        // never land on the first byte of `http://` right after a word char.
        let start = self.floor_index(c.line, raw_start.saturating_sub(1));
        let end = self.floor_index(c.line, (idx + AROUND).min(len));
        let window = self.line_slice(c.line, start, end);
        let rel = idx - start;
        let r = crate::search::find_urls(&window)
            .into_iter()
            .find(|r| (start == 0 || r.start > 0) && rel >= r.start && rel < r.end)?;
        window.get(r).map(str::to_owned)
    }
}

/// A Replace All ready to install: the new text and its undo record.
pub struct Prepared {
    rope: Rope,
    many: Many,
}

impl Prepared {
    pub fn count(&self) -> usize {
        self.many.starts.len()
    }

    /// Where the first replacement starts.
    pub fn first(&self) -> Cursor {
        let (l, i) = self.many.starts[0];
        Cursor::new(l, i)
    }
}

/// Walks forward through a rope once, handing on the text it passes over and
/// keeping count of lines. Replace All and its undo use it to visit every
/// match in a single pass, instead of looking each one up in the tree.
struct Walk<'a> {
    chunks: ropey::iter::Chunks<'a>,
    /// The not yet visited part of the current chunk.
    rest: &'a str,
    /// Byte offset of `rest`, its line, and where that line starts.
    pos: usize,
    line: usize,
    line_start: usize,
}

impl<'a> Walk<'a> {
    fn new(rope: &'a Rope) -> Self {
        Self { chunks: rope.chunks(), rest: "", pos: 0, line: 0, line_start: 0 }
    }

    /// The next non-empty piece of text, or None at the end.
    fn fill(&mut self) -> bool {
        while self.rest.is_empty() {
            match self.chunks.next() {
                Some(c) => self.rest = c,
                None => return false,
            }
        }
        true
    }

    /// Moves to byte `to` (a char boundary), handing each piece passed over to `out`.
    fn advance(&mut self, to: usize, out: &mut dyn FnMut(&'a str)) {
        while self.pos < to && self.fill() {
            let (piece, rest) = self.rest.split_at((to - self.pos).min(self.rest.len()));
            if let Some(k) = piece.rfind('\n') {
                self.line += piece.bytes().filter(|&b| b == b'\n').count();
                self.line_start = self.pos + k + 1;
            }
            out(piece);
            self.pos += piece.len();
            self.rest = rest;
        }
    }

    /// Moves to the start of line `l` (unless already on it).
    fn skip_to_line(&mut self, l: usize, out: &mut dyn FnMut(&'a str)) {
        while self.line < l && self.fill() {
            let n = self.rest.find('\n').map_or(self.rest.len(), |k| k + 1);
            let pos = self.pos + n;
            self.advance(pos, out);
        }
    }
}

impl Drop for Document {
    fn drop(&mut self) {
        self.set_history(0);
    }
}

/// Builds the result of replacing every range in `matches` (absolute byte
/// ranges, ascending, non-overlapping, none containing a line break) with
/// `text` (no line breaks either), in one pass over the rope. This can run on
/// a background thread with a snapshot. `matches` must not be empty.
pub fn prepare_replace_all(rope: &Rope, matches: &[Range<usize>], text: &str) -> Prepared {
    debug_assert!(!text.contains('\n') && !matches.is_empty());
    let mut starts = Vec::with_capacity(matches.len());
    let mut removed = String::new();
    let mut removed_lens = Vec::with_capacity(matches.len());
    let mut b = ropey::RopeBuilder::new();
    let mut w = Walk::new(rope);
    for r in matches {
        w.advance(r.start, &mut |p| b.append(p));
        starts.push((w.line, r.start - w.line_start));
        w.advance(r.end, &mut |p| removed.push_str(p));
        b.append(text);
        removed_lens.push((r.end - r.start) as u32);
    }
    w.advance(rope.len_bytes(), &mut |p| b.append(p));
    removed.shrink_to_fit();
    let many = Many { starts, removed, removed_lens, inserted: text.to_owned() };
    Prepared { rope: b.finish(), many }
}

/// Rebuilding the whole rope beats editing it match by match (each edit is
/// O(log n) but slow in absolute terms) once there are many matches.
fn rebuild_pays(m: &Many, rope: &Rope) -> bool {
    m.starts.len() * 1000 > rope.len_bytes()
}

/// Applies (`forward`) or reverts a Replace All in one pass, copying the text
/// between matches into a new rope.
fn splice_many(rope: &Rope, m: &Many, forward: bool) -> Rope {
    let mut b = ropey::RopeBuilder::new();
    let mut w = Walk::new(rope);
    let ins = m.inserted.len();
    let (mut off, mut prev_line, mut shift) = (0, usize::MAX, 0isize);
    for (&(l, i), &rl) in m.starts.iter().zip(&m.removed_lens) {
        let rl = rl as usize;
        w.skip_to_line(l, &mut |p| b.append(p));
        if l != prev_line {
            (prev_line, shift) = (l, 0);
        }
        // Positions are in the original text. In the replaced text (when
        // reverting), earlier matches on the same line have shifted this one.
        let at = (w.line_start + i).wrapping_add_signed(shift);
        let (old_len, new) = if forward { (rl, &m.inserted[..]) } else { (ins, &m.removed[off..off + rl]) };
        w.advance(at, &mut |p| b.append(p));
        b.append(new);
        w.advance(at + old_len, &mut |_| {});
        if !forward {
            shift += ins as isize - rl as isize;
        }
        off += rl;
    }
    w.advance(rope.len_bytes(), &mut |p| b.append(p));
    b.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(l: usize, i: usize) -> Cursor {
        Cursor::new(l, i)
    }

    #[test]
    fn edits_and_undo() {
        let mut d = Document::new("hello\r\nworld");
        assert_eq!(d.len_lines(), 2);
        assert_eq!(d.line(1), "world");
        let r = d.replace(c(0, 5), c(0, 5), "!", true);
        assert_eq!(r.end, c(0, 6));
        d.replace(c(0, 6), c(0, 6), "?", true);
        assert_eq!(d.line(0), "hello!?");
        let r = d.replace(c(0, 2), c(1, 2), "XX\nYY", false);
        assert_eq!((r.first, r.old_last, r.new_last, r.end), (0, 1, 1, c(1, 2)));
        assert_eq!(d.to_string_eol("\r\n"), "heXX\r\nYYrld");
        assert!(d.is_dirty());
        d.undo();
        assert_eq!(d.to_string_eol("\n"), "hello!?\nworld");
        d.undo(); // typing "!?" merged into one step
        assert_eq!(d.to_string_eol("\n"), "hello\nworld");
        assert!(!d.is_dirty());
        d.redo();
        d.redo();
        assert_eq!(d.to_string_eol("\n"), "heXX\nYYrld");
    }

    #[test]
    fn replace_many_compact_undo_redo() {
        // Several matches per line, removed texts differing in case and length
        // from the replacement, and an untouched line in between.
        let text = "Ab ab AB\nnone here\nab-ab\nlast AB";
        let mut d = Document::new(text);
        let ranges = [
            (c(0, 0), c(0, 2)),
            (c(0, 3), c(0, 5)),
            (c(0, 6), c(0, 8)),
            (c(2, 0), c(2, 2)),
            (c(2, 3), c(2, 5)),
            (c(3, 5), c(3, 7)),
        ];
        d.replace_many(&ranges, "xyz");
        let after = "xyz xyz xyz\nnone here\nxyz-xyz\nlast xyz";
        assert_eq!(d.to_string_eol("\n"), after);
        d.undo();
        assert_eq!(d.to_string_eol("\n"), text);
        assert!(!d.is_dirty());
        d.redo();
        assert_eq!(d.to_string_eol("\n"), after);
        // Shorter replacement too.
        let mut d = Document::new("aaa aaa\naaa");
        d.replace_many(&[(c(0, 0), c(0, 3)), (c(0, 4), c(0, 7)), (c(1, 0), c(1, 3))], "b");
        assert_eq!(d.to_string_eol("\n"), "b b\nb");
        d.undo();
        assert_eq!(d.to_string_eol("\n"), "aaa aaa\naaa");
    }

    #[test]
    fn replace_many_is_compact() {
        let line = "lorem ipsum ".repeat(10);
        let text = vec![line.as_str(); 10_000].join("\n");
        let mut d = Document::new(&text);
        let mut ranges = Vec::new();
        for l in 0..10_000 {
            for k in 0..10 {
                ranges.push((c(l, k * 12), c(l, k * 12 + 5)));
            }
        }
        d.replace_many(&ranges, "LOREM");
        // About 30 bytes per match (it used to be ~140).
        assert!(d.history_bytes() < ranges.len() * 40, "{} bytes", d.history_bytes());
    }

    #[test]
    fn history_budget_drops_oldest_steps() {
        // Select all and paste, 40 times: each step keeps the text it replaced.
        let mb = 1024 * 1024;
        let chunk = |i: usize| ((b'a' + (i % 26) as u8) as char).to_string().repeat(4 * mb);
        let mut d = Document::new("");
        for i in 0..40 {
            d.replace(Cursor::new(0, 0), d.end(), &chunk(i), false);
        }
        assert!(d.history_bytes() <= UNDO_BUDGET + 4 * mb + 1024, "{} bytes", d.history_bytes());
        // Undo works for the steps that remain, then stops; the saved (empty)
        // state is no longer reachable, so the document stays modified.
        let mut steps = 0;
        while d.undo().is_some() {
            steps += 1;
            assert_eq!(d.to_string_eol("\n"), chunk(39 - steps));
        }
        assert!((2..=4).contains(&steps), "{steps} steps kept");
        assert!(d.is_dirty());
        // Redoing them all gets back to the last paste.
        while d.redo().is_some() {}
        assert_eq!(d.to_string_eol("\n"), chunk(39));
    }

    #[test]
    fn pasting_keeps_no_copy_and_earlier_steps_survive() {
        let mut d = Document::new("hello");
        for w in [" big", " wide", " world"] {
            d.replace(d.end(), d.end(), w, false);
        }
        let paste = "twenty megabytes of text\n".repeat(20 * 1024 * 1024 / 25);
        d.replace(d.end(), d.end(), &paste, false);
        // The pasted text is only in the document, not in the history.
        assert!(d.history_bytes() < 1024, "{} bytes", d.history_bytes());
        assert_eq!(history_total(), d.history_bytes());
        // Undo takes the paste out. Its text would be kept for redo, but that's
        // over budget, so it's the redo step that goes, not the earlier steps.
        d.undo();
        assert_eq!(d.to_string_eol("\n"), "hello big wide world");
        assert!(!d.can_redo());
        assert!(d.history_bytes() < 1024);
        for want in ["hello big wide", "hello big", "hello"] {
            d.undo();
            assert_eq!(d.to_string_eol("\n"), want);
        }
        assert!(!d.is_dirty());
        // A small paste can be redone after undoing it.
        d.replace(d.end(), d.end(), "\nsmall\npaste", false);
        d.undo();
        assert!(d.history_bytes() >= "\nsmall\npaste".len());
        d.redo();
        assert_eq!(d.to_string_eol("\n"), "hello\nsmall\npaste");
        assert!(d.history_bytes() < 1024);
    }

    #[test]
    fn undo_redo_restore_every_state() {
        // Pseudo-random edits of all shapes (typing merged into one step,
        // multi-line inserts and removals); undo then redo must pass through
        // every earlier state exactly.
        let mut seed = 12345u64;
        let mut rnd = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n.max(1)
        };
        let mut d = Document::new("first line\nsecond é line\nthird");
        let mut states = vec![d.to_string_eol("\n")];
        for _ in 0..300 {
            let text = d.to_string_eol("\n");
            let mut pos = || {
                let mut i = rnd(text.len() + 1);
                while !text.is_char_boundary(i) {
                    i -= 1;
                }
                let line = text[..i].matches('\n').count();
                Cursor::new(line, i - text[..i].rfind('\n').map_or(0, |n| n + 1))
            };
            let (a, b) = (pos(), pos());
            let insert = ["", "x", "ab\ncd", "\n", "é\n\nz", "long text here"][rnd(6)];
            d.replace(a, b, insert, rnd(3) == 0);
            if d.undo.len() == states.len() {
                states.push(d.to_string_eol("\n"));
            } else {
                // Merged into the previous step (or nothing changed): it now ends here.
                *states.last_mut().unwrap() = d.to_string_eol("\n");
            }
        }
        assert_eq!(d.undo.len(), states.len() - 1);
        for want in states.iter().rev().skip(1) {
            d.undo();
            assert_eq!(&d.to_string_eol("\n"), want);
        }
        for want in states.iter().skip(1) {
            d.redo();
            assert_eq!(&d.to_string_eol("\n"), want);
        }
    }

    #[test]
    fn dropped_redo_step_with_the_saved_state_leaves_it_modified() {
        let mut d = Document::new("small");
        d.replace(d.end(), d.end(), &"x".repeat(UNDO_BUDGET + 1), false);
        d.mark_saved();
        d.undo(); // the saved text is now only in a redo step, which is dropped
        assert!(!d.can_redo());
        assert!(d.is_dirty());
    }

    #[test]
    fn history_total_follows_every_document() {
        let mut a = Document::new("one two three");
        let mut b = Document::new("four five six");
        a.replace(Cursor::new(0, 0), Cursor::new(0, 3), "1", false);
        b.replace(Cursor::new(0, 0), b.end(), "", false);
        assert_eq!(history_total(), a.history_bytes() + b.history_bytes());
        b.undo();
        assert_eq!(history_total(), a.history_bytes() + b.history_bytes());
        drop(b);
        assert_eq!(history_total(), a.history_bytes());
        a = Document::new(""); // the old one is dropped
        assert_eq!(history_total(), a.history_bytes());
    }

    #[test]
    fn shared_budget_trims_background_documents_first() {
        let mb = 1024 * 1024;
        // Each step after the first replaces 3 MB, so keeps 3 MB.
        let doc = |steps: usize| {
            let mut d = Document::new("");
            for i in 0..steps {
                d.replace(Cursor::new(0, 0), d.end(), &i.to_string().repeat(3 * mb), false);
            }
            d
        };
        // 12 MB, 12 MB and 9 MB of history: 33 MB.
        let (mut current, mut big, mut small) = (doc(5), doc(5), doc(4));
        let before = current.history_bytes();
        assert!(history_total() > SHARED_UNDO_BUDGET);
        trim_shared(vec![&mut small, &mut big], vec![&mut current]);
        assert!(history_total() <= SHARED_UNDO_BUDGET, "{} MB", history_total() / mb);
        assert_eq!(current.history_bytes(), before, "the tab in use isn't trimmed while others can be");
        assert!(big.history_bytes() < before, "the document with the most history goes first");
        // With every document over budget on its own, each still keeps its latest step.
        let (mut a, mut b) = (doc(5), doc(5));
        trim_shared(vec![&mut a, &mut b], vec![&mut current, &mut big, &mut small]);
        for d in [&a, &b, &current, &big, &small] {
            assert!(d.can_undo() || d.can_redo());
        }
    }

    #[test]
    fn replace_all_undo_both_ways() {
        // Few matches in a long text are undone match by match; many in a short
        // one by rebuilding the rope. Both must restore the text exactly.
        for filler in ["", &"-".repeat(20_000)] {
            let text = format!("Ab ab{filler}\nx AB ab ab\n{filler}ab");
            let mut d = Document::new(&text);
            let abs: Vec<_> = text.match_indices(['a', 'A']).map(|(i, _)| i..i + 2).collect();
            let p = prepare_replace_all(d.rope(), &abs, "Q");
            assert_eq!(p.count(), 6);
            d.apply_prepared(p);
            let after = text.replace("Ab", "Q").replace("ab", "Q").replace("AB", "Q");
            assert_eq!(d.to_string_eol("\n"), after);
            assert_eq!(d.undo(), Some(c(0, 2)));
            assert_eq!(d.to_string_eol("\n"), text);
            d.redo();
            assert_eq!(d.to_string_eol("\n"), after);
        }
    }

    #[test]
    fn huge_edits_break_the_journal_without_being_copied() {
        let mut d = Document::new("x");
        d.replace(c(0, 1), c(0, 1), &"y".repeat(JOURNAL_CAP), false);
        assert!(d.journal.is_empty() && d.journal_broken && d.journal_bytes == 0);
        assert!(d.take_journal().ops.is_none(), "the whole text must be written");
        d.replace(c(0, 0), c(0, 0), "z", false);
        assert_eq!(d.take_journal().ops.unwrap().len(), 1, "journaling resumes after that");
    }

    #[test]
    fn line_get_checks_its_range() {
        let d = Document::new("ab日c\nxyz");
        assert_eq!(d.line_get(0, 1..5).as_deref(), Some("b日"));
        assert_eq!(d.line_get(1, 0..3).as_deref(), Some("xyz"));
        assert_eq!(d.line_get(0, 2..3), None, "inside a character");
        assert_eq!(d.line_get(0, 0..7), None, "past the line, into its newline");
        assert_eq!(d.line_get(2, 0..0), None, "no such line");
        #[allow(clippy::reversed_empty_ranges)]
        let backwards = 3..1;
        assert_eq!(d.line_get(0, backwards), None);
    }

    #[test]
    fn journal_replays_to_the_same_text() {
        let base = "héllo wörld\nsecond line\n日本語";
        let mut d = Document::new(base);
        let mut copy = Rope::from_str(base);
        let check = |d: &mut Document, copy: &mut Rope| {
            let j = d.take_journal();
            replay(copy, &j.ops.expect("journal intact")).unwrap();
            assert_eq!(*copy, d.rope);
        };
        d.replace(c(0, 1), c(0, 3), "E", false);
        d.replace(c(2, 3), c(2, 3), "\nnew", false);
        check(&mut d, &mut copy);
        d.undo();
        d.undo();
        d.redo();
        d.replace(c(1, 0), c(1, 6), "", false);
        check(&mut d, &mut copy);
        assert!(d.take_journal().ops.unwrap().is_empty());
        // Saving starts a new journal from the saved text.
        let e = d.epoch;
        d.mark_saved();
        let j = d.take_journal();
        assert!(j.epoch != e && j.from_saved && j.ops.unwrap().is_empty());
        // Replace All can't be journaled: the caller is told to write everything.
        let abs = vec![0..1];
        let p = prepare_replace_all(d.rope(), &abs, "Z");
        d.apply_prepared(p);
        let j = d.take_journal();
        assert!(j.ops.is_none() && !j.from_saved);
        assert!(d.take_journal().ops.unwrap().is_empty(), "journaling resumes after that");
        // A damaged journal is refused, not applied.
        let mut r = Rope::from_str("日本");
        assert!(replay(&mut r, &[JournalOp { at: 1, remove: 0, insert: "x".into() }]).is_err());
        assert!(replay(&mut r, &[JournalOp { at: 3, remove: 9, insert: "x".into() }]).is_err());
    }

    #[test]
    fn replace_many_is_one_step() {
        let mut d = Document::new("a b a\na");
        d.replace_many(&[(c(0, 0), c(0, 1)), (c(0, 4), c(0, 5)), (c(1, 0), c(1, 1))], "xyz");
        assert_eq!(d.to_string_eol("\n"), "xyz b xyz\nxyz");
        d.undo();
        assert_eq!(d.to_string_eol("\n"), "a b a\na");
    }

    #[test]
    fn navigation_on_long_lines() {
        let text = format!("{}é\u{301}x", "a".repeat(100_000));
        let d = Document::new(&text);
        let at = c(0, 100_000);
        assert_eq!(d.next_grapheme(at), c(0, 100_004)); // é + combining accent
        assert_eq!(d.prev_char(c(0, 100_004)), c(0, 100_002));
        assert_eq!(d.line_slice(0, 99_998, 100_004), "aaé\u{301}");
        assert_eq!(d.column(c(0, 100_004)), 100_003);
    }

    #[test]
    fn navigation() {
        let d = Document::new("e\u{301}x\nab cd");
        assert_eq!(d.next_grapheme(c(0, 0)), c(0, 3));
        assert_eq!(d.prev_char(c(0, 3)), c(0, 1));
        assert_eq!(d.prev_char(c(1, 0)), c(0, 4));
        assert_eq!(d.word_at(c(1, 4)), (c(1, 3), c(1, 5)));
        assert_eq!(d.chars_between(c(0, 0), c(1, 2)), 6);
        assert_eq!(d.clamp(c(9, 99)), c(1, 5));
        assert_eq!(d.word_at(c(1, 99)), (c(1, 5), c(1, 5)), "past the end of the line");
    }

    #[test]
    fn word_and_clamp_on_a_long_line() {
        // One 100 KB line: these look around the position instead of copying it.
        let d = Document::new(&format!("{}é b{}", "a".repeat(50_000), "c".repeat(50_000)));
        assert_eq!(d.clamp(c(0, 50_001)), c(0, 50_000), "inside 'é'");
        assert_eq!(d.word_at(c(0, 50_002)), (c(0, 50_002), c(0, 50_003)), "the space");
        // A word longer than the window is cut at its edges, on char boundaries.
        let (a, z) = d.word_at(c(0, 25_000));
        assert!(a.index < 25_000 && z.index > 25_000 && z.index - a.index <= 512, "{a:?} {z:?}");
        assert_eq!(d.word_at(c(0, 50_004)).0, c(0, 50_003), "'bcc…' starts after the space");
    }

    #[test]
    fn url_at_on_long_line() {
        let prefix = "a".repeat(50_000);
        let suffix = "b".repeat(50_000);
        let d = Document::new(&format!("{prefix} https://example.com/path nohttp://bad.com {suffix}"));
        let url_start = 50_001;
        assert_eq!(d.url_at(c(0, url_start + 5)).as_deref(), Some("https://example.com/path"));
        assert_eq!(d.url_at(c(0, 10_000)), None);
        // Even if the 2048-byte lookbehind lands right before "http://bad.com" inside "nohttp://bad.com",
        // the extra lookbehind byte prevents mistaking it for a word boundary.
        let bad_http = url_start + "https://example.com/path no".len();
        let d2 = Document::new(&format!("{}nohttp://bad.com{}", "x".repeat(bad_http), " ".repeat(5000)));
        assert_eq!(d2.url_at(c(0, bad_http + 2048)), None);
    }
}
