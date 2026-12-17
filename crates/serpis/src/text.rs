//! The shared text primitives.
//!
//! - [`TextSurface`]: the uniform view of any buffer's text. Motions, vim, search, yank and
//!   jump packages (avy/flash) are written against it, so they work the same in text
//!   buffers, chat transcripts and terminals.
//! - [`Doc`]: editable lines with grouped undo/redo.
//! - [`DocView`]: renders styled lines with cursor, selection, wrapping and scrolling, and maps
//!   between text positions and screen rectangles.

use std::ops::Range;
use std::sync::Arc;

use egui::text::{CCursor, LayoutJob};
use egui::{Color32, Galley, Pos2, Rect, Sense, Stroke, Vec2};

use crate::theme::{Face, Theme};

/// A position in text: line index and column in characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Pos {
    pub line: usize,
    pub col: usize,
}

impl Pos {
    pub const ZERO: Pos = Pos { line: 0, col: 0 };
    pub fn new(line: usize, col: usize) -> Self {
        Pos { line, col }
    }
}

/// Order two positions.
pub fn ordered(a: Pos, b: Pos) -> (Pos, Pos) {
    if a <= b { (a, b) } else { (b, a) }
}

pub fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// Byte index of the `col`-th char (clamped to the end).
pub fn byte_idx(s: &str, col: usize) -> usize {
    s.char_indices().nth(col).map(|(i, _)| i).unwrap_or(s.len())
}

/// How the cursor is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorShape {
    #[default]
    Bar,
    Block,
    Underline,
    Hollow,
}

/// The uniform text interface every text-like buffer exposes.
pub trait TextSurface {
    fn line_count(&self) -> usize;
    fn line(&self, i: usize) -> String;
    fn cursor(&self) -> Pos;
    fn set_cursor(&mut self, p: Pos);
    /// Selection anchor (mark). The selection is `anchor..cursor` when set.
    fn anchor(&self) -> Option<Pos>;
    fn set_anchor(&mut self, a: Option<Pos>);
    /// Whether text at `p` may be edited.
    fn editable_at(&self, _p: Pos) -> bool {
        false
    }
    fn supports_newlines(&self) -> bool {
        true
    }
    /// Insert text, returning the position after it. Read-only surfaces ignore it.
    fn insert(&mut self, at: Pos, _text: &str) -> Pos {
        at
    }
    /// Delete `from..to`, returning the removed text.
    fn delete(&mut self, _from: Pos, _to: Pos) -> String {
        String::new()
    }
    fn undo(&mut self) -> bool {
        false
    }
    fn redo(&mut self) -> bool {
        false
    }
    /// Start a new undo group (called before each command).
    fn undo_boundary(&mut self) {}
    /// Column where the user's text starts on `line`: past a terminal prompt, else 0.
    fn text_start(&self, _line: usize) -> usize {
        0
    }
    /// Lines currently on screen.
    fn visible_lines(&self) -> Range<usize>;
    /// Screen rectangle of the character at `p`, if visible. Used by overlays such as jump labels.
    fn screen_rect(&self, p: Pos) -> Option<Rect>;
    /// Screen rectangles covering chars `s..e` of `line` (one per screen row): the first and
    /// last characters' cells joined, unless the surface knows its rows.
    fn range_rects(&self, line: usize, s: usize, e: usize) -> Vec<Rect> {
        let Some(a) = self.screen_rect(Pos::new(line, s)) else { return Vec::new() };
        let r = if e > s { self.screen_rect(Pos::new(line, e - 1)).map(|b| a.union(b)).unwrap_or(a) } else { a };
        vec![r]
    }
    /// Inline code on line `i` shown without its backticks (a chat's rendered markdown), as
    /// (start, end) character columns. Text that keeps its backticks returns none.
    fn code_spans(&self, _i: usize) -> Vec<(usize, usize)> {
        Vec::new()
    }
    /// `p` moved by `rows` screen rows (a wrapped line has several) at screen x `goal_x` (the
    /// cursor's when None), with the x used: vim's gj/gk. None when the surface doesn't wrap or
    /// the row isn't on screen; callers fall back to whole lines.
    fn display_move(&self, _p: Pos, _rows: isize, _goal_x: Option<f32>) -> Option<(Pos, f32)> {
        None
    }
    /// Ask the view to scroll the cursor into view on the next frame.
    fn reveal_cursor(&mut self);
    /// Lines per page, for paging motions.
    fn page_lines(&self) -> usize {
        let r = self.visible_lines();
        (r.end - r.start).max(1)
    }

    // Provided helpers.

    fn line_len(&self, i: usize) -> usize {
        char_len(&self.line(i))
    }
    fn clamp(&self, p: Pos) -> Pos {
        let n = self.line_count();
        if n == 0 {
            return Pos::ZERO;
        }
        let line = p.line.min(n - 1);
        Pos::new(line, p.col.min(self.line_len(line)))
    }
    fn selection(&self) -> Option<(Pos, Pos)> {
        self.anchor().map(|a| ordered(a, self.cursor()))
    }
    fn text_range(&self, from: Pos, to: Pos) -> String {
        surface_text_range(self, from, to)
    }
    fn char_at(&self, p: Pos) -> Option<char> {
        let s = self.line(p.line);
        s.chars().nth(p.col).or(if p.line + 1 < self.line_count() && p.col == char_len(&s) { Some('\n') } else { None })
    }
    /// Move to an editable part, if this surface has one elsewhere (a chat's prompt when its
    /// transcript has focus). Returns whether it did.
    fn focus_editable(&mut self) -> bool {
        false
    }

    fn all_text(&self) -> String {
        (0..self.line_count()).map(|i| self.line(i)).collect::<Vec<_>>().join("\n")
    }
}

pub(crate) fn surface_text_range(s: &(impl TextSurface + ?Sized), from: Pos, to: Pos) -> String {
    let (a, b) = ordered(from, to);
    let mut out = String::new();
    for l in a.line..=b.line.min(s.line_count().saturating_sub(1)) {
        let line = s.line(l);
        let start = if l == a.line { byte_idx(&line, a.col) } else { 0 };
        let end = if l == b.line { byte_idx(&line, b.col) } else { line.len() };
        out.push_str(&line[start.min(end)..end]);
        if l != b.line {
            out.push('\n');
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Doc: editable lines with undo
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Op {
    Insert { at: Pos, text: String },
    Delete { at: Pos, text: String },
}

#[derive(Debug, Clone, Default)]
struct Group {
    ops: Vec<Op>,
    cursor_before: Pos,
}

#[derive(Debug, Clone)]
pub struct Doc {
    pub lines: Vec<String>,
    undo: Vec<Group>,
    redo: Vec<Group>,
    open_group: bool,
    pub version: u64,
    pub modified: bool,
}

impl Default for Doc {
    fn default() -> Self {
        Doc {
            lines: vec![String::new()],
            undo: Vec::new(),
            redo: Vec::new(),
            open_group: false,
            version: 0,
            modified: false,
        }
    }
}

/// Position after inserting `text` at `at`.
fn end_of_insert(at: Pos, text: &str) -> Pos {
    let mut parts = text.split('\n');
    let first = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();
    match rest.last() {
        None => Pos::new(at.line, at.col + char_len(first)),
        Some(last) => Pos::new(at.line + rest.len(), char_len(last)),
    }
}

impl Doc {
    pub fn from_text(text: &str) -> Self {
        Doc {
            lines: text.split('\n').map(str::to_string).collect(),
            ..Default::default()
        }
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn set_text(&mut self, text: &str) {
        self.lines = text.split('\n').map(str::to_string).collect();
        self.undo.clear();
        self.redo.clear();
        self.version += 1;
    }

    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    pub fn clamp(&self, p: Pos) -> Pos {
        let line = p.line.min(self.lines.len() - 1);
        Pos::new(line, p.col.min(char_len(&self.lines[line])))
    }

    pub fn boundary(&mut self) {
        self.open_group = false;
    }

    fn record(&mut self, op: Op, cursor: Pos) {
        self.redo.clear();
        if !self.open_group || self.undo.is_empty() {
            self.undo.push(Group {
                ops: Vec::new(),
                cursor_before: cursor,
            });
            self.open_group = true;
            if self.undo.len() > 1000 {
                self.undo.remove(0);
            }
        }
        self.undo.last_mut().unwrap().ops.push(op);
    }

    fn raw_insert(&mut self, at: Pos, text: &str) -> Pos {
        let at = self.clamp(at);
        let line = &self.lines[at.line];
        let bi = byte_idx(line, at.col);
        let tail = line[bi..].to_string();
        let head = line[..bi].to_string();
        let mut new_lines: Vec<String> = text.split('\n').map(str::to_string).collect();
        let end = end_of_insert(at, text);
        new_lines[0] = head + &new_lines[0];
        new_lines.last_mut().unwrap().push_str(&tail);
        self.lines.splice(at.line..=at.line, new_lines);
        self.version += 1;
        self.modified = true;
        end
    }

    fn raw_delete(&mut self, from: Pos, to: Pos) -> String {
        let (a, b) = ordered(self.clamp(from), self.clamp(to));
        if a == b {
            return String::new();
        }
        let first = &self.lines[a.line];
        let last = &self.lines[b.line];
        let head = first[..byte_idx(first, a.col)].to_string();
        let tail = last[byte_idx(last, b.col)..].to_string();
        let mut removed = String::new();
        for l in a.line..=b.line {
            let s = &self.lines[l];
            let st = if l == a.line { byte_idx(s, a.col) } else { 0 };
            let en = if l == b.line { byte_idx(s, b.col) } else { s.len() };
            removed.push_str(&s[st..en]);
            if l != b.line {
                removed.push('\n');
            }
        }
        self.lines.splice(a.line..=b.line, [head + &tail]);
        self.version += 1;
        self.modified = true;
        removed
    }

    pub fn insert(&mut self, at: Pos, text: &str, cursor: Pos) -> Pos {
        let at = self.clamp(at);
        self.record(Op::Insert { at, text: text.to_string() }, cursor);
        self.raw_insert(at, text)
    }

    pub fn delete(&mut self, from: Pos, to: Pos, cursor: Pos) -> String {
        let (a, _) = ordered(self.clamp(from), self.clamp(to));
        let removed = self.raw_delete(from, to);
        if !removed.is_empty() {
            self.record(Op::Delete { at: a, text: removed.clone() }, cursor);
        }
        removed
    }

    /// Undo the last group; returns the cursor to restore.
    pub fn undo(&mut self) -> Option<Pos> {
        self.open_group = false;
        let g = self.undo.pop()?;
        for op in g.ops.iter().rev() {
            match op {
                Op::Insert { at, text } => {
                    let end = end_of_insert(*at, text);
                    self.raw_delete(*at, end);
                }
                Op::Delete { at, text } => {
                    self.raw_insert(*at, text);
                }
            }
        }
        let c = g.cursor_before;
        self.redo.push(g);
        Some(c)
    }

    pub fn redo(&mut self) -> Option<Pos> {
        self.open_group = false;
        let g = self.redo.pop()?;
        let mut cursor = g.cursor_before;
        for op in &g.ops {
            cursor = match op {
                Op::Insert { at, text } => self.raw_insert(*at, text),
                Op::Delete { at, text } => {
                    self.raw_delete(*at, end_of_insert(*at, text));
                    *at
                }
            };
        }
        self.undo.push(g);
        Some(cursor)
    }
}

// ---------------------------------------------------------------------------
// Styled lines and the view
// ---------------------------------------------------------------------------

/// A card behind consecutive lines (messages, tool calls, code, tables), like a CSS box: the
/// first line has `top`, the last `bottom`; lines in between continue it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Block {
    pub bg: Color32,
    /// A colored strip on the left edge.
    pub bar: Option<Color32>,
    pub top: bool,
    pub bottom: bool,
    /// A 1px outline around the whole card.
    pub border: Option<Color32>,
    /// Shrink to the widest line and sit at the right edge (chat bubbles), at most this
    /// fraction of the column.
    pub shrink: Option<f32>,
}

impl Block {
    pub fn new(bg: Color32) -> Self {
        Block { bg, bar: None, top: false, bottom: false, border: None, shrink: None }
    }
    pub fn bar(self, c: Color32) -> Self {
        Block { bar: Some(c), ..self }
    }
    pub fn border(self, c: Color32) -> Self {
        Block { border: Some(c), ..self }
    }
    pub fn shrink(self, frac: f32) -> Self {
        Block { shrink: Some(frac), ..self }
    }
    /// This block as line `i` of `n`.
    pub fn nth(self, i: usize, n: usize) -> Self {
        Block { top: i == 0, bottom: i + 1 == n, ..self }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StyledLine {
    pub text: String,
    pub face: Face,
    /// Byte ranges overriding `face`.
    pub spans: Vec<(Range<usize>, Face)>,
    pub block: Option<Block>,
    /// Left inset in points (inside a block: the padding; a block's right padding matches it).
    pub indent: f32,
    /// Space above the line, outside its block.
    pub gap_above: f32,
    /// Never wrap: shrink the text to fit the width instead.
    pub fit: bool,
    /// Padding above and below the text, inside its block.
    pub pad_top: f32,
    pub pad_bottom: f32,
    /// A hairline under the line, inside its block (table rows, card headers).
    pub rule_below: Option<Color32>,
    /// Extra horizontal space before byte offsets (table columns).
    pub pads: Vec<(usize, f32)>,
    /// A marker hanging left of the text (list bullets and numbers).
    pub marker: Option<(String, Face)>,
    /// An image shown instead of text: store id (`crate::images`) and size in points.
    pub image: Option<(u64, egui::Vec2)>,
    /// A spinner of this color over the line's first character, turning while it is on screen.
    pub spinner: Option<Color32>,
    /// What hovering these characters of the line says (character columns, as `links`).
    pub hint: Option<(Range<usize>, String)>,
    /// The widest it wraps at, in points, however wide the column (prose kept to a readable
    /// line length while code and cards use the whole column).
    pub measure: Option<f32>,
    /// Text drawn this much larger than its face (an agent's report reads a size up).
    pub scale: Option<f32>,
    /// A surface behind the line's whole slot, under its card, a little wider than the column:
    /// successive lines with one join into a single rounded panel (an agent's report).
    pub backdrop: Option<Block>,
    /// Parts of the line that are links: character columns and what they point at (a code
    /// reference such as `src/main.rs:12`). Hovered, they underline; clicked, the view says so.
    pub links: Vec<(Range<usize>, String)>,
    /// Parts of the line marked with a color behind them and a line under them (character
    /// columns): text a review comment is about.
    pub marks: Vec<(Range<usize>, Color32)>,
    /// A diagram drawn instead of text (a Mermaid block in a chat): its text stays for copying.
    pub diagram: Option<crate::diagram::Placed>,
}

impl StyledLine {
    pub fn new(text: impl Into<String>, face: Face) -> Self {
        StyledLine {
            text: text.into(),
            face,
            ..Default::default()
        }
    }
    pub fn block(mut self, b: Block) -> Self {
        self.block = Some(b);
        self
    }
    pub fn indent(mut self, i: f32) -> Self {
        self.indent = i;
        self
    }
    pub fn gap(mut self, g: f32) -> Self {
        self.gap_above = g;
        self
    }
    pub fn pad(mut self, top: f32, bottom: f32) -> Self {
        self.pad_top = top;
        self.pad_bottom = bottom;
        self
    }
    pub fn rule(mut self, c: Color32) -> Self {
        self.rule_below = Some(c);
        self
    }
    pub fn marker(mut self, m: impl Into<String>, face: Face) -> Self {
        self.marker = Some((m.into(), face));
        self
    }
    pub fn spans(mut self, spans: Vec<(Range<usize>, Face)>) -> Self {
        self.spans = spans;
        self
    }
    pub fn links(mut self, links: Vec<(Range<usize>, String)>) -> Self {
        self.links = links;
        self
    }
    pub fn measure(mut self, w: f32) -> Self {
        self.measure = Some(w);
        self
    }
    /// A line that shows a diagram, laid out and placed (`crate::diagram::layout`).
    pub fn diagram(mut self, d: crate::diagram::Placed) -> Self {
        self.diagram = Some(d);
        self
    }
    /// A line that shows image `id` at `size` (points); its text stays for copying.
    pub fn image(mut self, id: u64, size: egui::Vec2) -> Self {
        self.image = Some((id, size));
        self
    }

    /// Hash of everything that affects layout and paint.
    pub fn layout_hash(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.text.hash(&mut h);
        (self.face as u8).hash(&mut h);
        for (r, f) in &self.spans {
            (r.start, r.end, *f as u8).hash(&mut h);
        }
        for v in [self.indent, self.gap_above, self.pad_top, self.pad_bottom] {
            v.to_bits().hash(&mut h);
        }
        self.fit.hash(&mut h);
        self.rule_below.map(|c| c.to_array()).hash(&mut h);
        for (o, w) in &self.pads {
            (*o, w.to_bits()).hash(&mut h);
        }
        self.marker.as_ref().map(|(m, f)| (m, *f as u8)).hash(&mut h);
        self.image.map(|(id, s)| (id, s.x.to_bits(), s.y.to_bits())).hash(&mut h);
        self.spinner.map(|c| c.to_array()).hash(&mut h);
        self.measure.map(f32::to_bits).hash(&mut h);
        self.scale.map(f32::to_bits).hash(&mut h);
        self.backdrop.map(|b| (b.bg.to_array(), b.top, b.bottom, b.border.map(|c| c.to_array()))).hash(&mut h);
        for (r, target) in &self.links {
            (r.start, r.end, target).hash(&mut h);
        }
        for (r, c) in &self.marks {
            (r.start, r.end, c.to_array()).hash(&mut h);
        }
        self.diagram.as_ref().map(|d| (Arc::as_ptr(&d.diagram) as usize, d.scale.to_bits(), d.text.to_bits())).hash(&mut h);
        if let Some(b) = &self.block {
            (b.bg.to_array(), b.bar.map(|c| c.to_array()), b.top, b.bottom, b.border.map(|c| c.to_array()), b.shrink.map(f32::to_bits)).hash(&mut h);
        }
        h.finish()
    }
}

pub fn layout_job(line: &StyledLine, theme: &Theme, wrap_width: f32) -> LayoutJob {
    layout_job_scaled(line, theme, wrap_width, 1.0)
}

/// Lay out a line; a `fit` line is shrunk (to half size at most) rather than wrapped.
pub fn layout_line(painter: &egui::Painter, line: &StyledLine, theme: &Theme, wrap_width: f32) -> std::sync::Arc<Galley> {
    if !line.fit {
        return painter.layout_job(layout_job_scaled(line, theme, wrap_width, line.scale.unwrap_or(1.0)));
    }
    let g = painter.layout_job(layout_job(line, theme, f32::INFINITY));
    if g.size().x <= wrap_width || !wrap_width.is_finite() {
        return g;
    }
    let k = (wrap_width / g.size().x).max(0.5);
    painter.layout_job(layout_job_scaled(line, theme, f32::INFINITY, k))
}

/// [`layout_job`] with every font scaled by `scale`.
pub fn layout_job_scaled(line: &StyledLine, theme: &Theme, wrap_width: f32, scale: f32) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_width;
    job.halign = egui::Align::LEFT;
    // Spans share the line's line height, so bold and inline code sit on its baseline.
    let base_height = theme.format(line.face).line_height;
    // In a line set larger than the reading text (a heading), its code, bold and links grow
    // with it.
    let grow = (theme.format(line.face).font_id.size / theme.format(Face::AssistantText).font_id.size).max(1.0);
    let fmt = |face: Face| {
        let mut f = theme.format(face);
        if base_height.is_some() {
            f.line_height = base_height;
        }
        if face == Face::InlineCode {
            // Its chip is painted by the view (code_chips), centered on the code.
            f.background = Color32::TRANSPARENT;
        }
        if matches!(face, Face::InlineCode | Face::Bold | Face::Italic | Face::BoldItalic | Face::Strike | Face::Link) && face != line.face {
            f.font_id.size *= grow;
        }
        f.font_id.size *= scale;
        f.extra_letter_spacing *= scale;
        f.line_height = f.line_height.map(|h| h * scale);
        f
    };
    if line.spans.is_empty() && line.pads.is_empty() {
        job.append(&line.text, 0.0, fmt(line.face));
        return job;
    }
    // Faces per byte range, then cut at the pad offsets (each pad leads its section).
    let mut runs: Vec<(Range<usize>, Face)> = Vec::new();
    let mut spans = line.spans.clone();
    spans.sort_by_key(|(r, _)| r.start);
    let mut at = 0;
    for (r, face) in spans {
        let (s, e) = (r.start.min(line.text.len()), r.end.min(line.text.len()));
        if s < at || !line.text.is_char_boundary(s) || !line.text.is_char_boundary(e) {
            continue;
        }
        if s > at {
            runs.push((at..s, line.face));
        }
        runs.push((s..e, face));
        at = e;
    }
    if at < line.text.len() || runs.is_empty() {
        runs.push((at..line.text.len(), line.face));
    }
    let pad_at = |o: usize| line.pads.iter().filter(|(p, _)| *p == o).map(|(_, w)| *w).sum::<f32>() * scale;
    // Room on either side of inline code for its chip.
    let mut room = 0.0;
    for (r, face) in runs {
        let code = face == Face::InlineCode;
        let lead = std::mem::replace(&mut room, if code { CHIP_PAD * scale } else { 0.0 }) + if code { CHIP_PAD * scale } else { 0.0 };
        let mut cuts: Vec<usize> = line.pads.iter().map(|(o, _)| *o).filter(|o| *o > r.start && *o < r.end && line.text.is_char_boundary(*o)).collect();
        cuts.sort_unstable();
        cuts.dedup();
        let mut from = r.start;
        for c in cuts.into_iter().chain(std::iter::once(r.end)) {
            job.append(&line.text[from..c], pad_at(from) + if from == r.start { lead } else { 0.0 }, fmt(face));
            from = c;
        }
    }
    job
}

/// How far an inline code chip reaches past its code on either side.
pub const CHIP_PAD: f32 = 3.0;

/// Inline code's chips, in galley coordinates: a box a little wider than the code and as tall
/// as its font, on its letters. (egui's own section background fills the line's whole height,
/// half again the font's, so the code sat at the top of a tall box.)
fn code_chips(g: &Galley, line: &StyledLine) -> Vec<Rect> {
    let ranges: Vec<Range<usize>> = line
        .spans
        .iter()
        .filter(|(_, f)| *f == Face::InlineCode)
        .map(|(r, _)| {
            let s = line.text.get(..r.start).map_or(0, |t| t.chars().count());
            s..s + line.text.get(r.clone()).map_or(0, |t| t.chars().count())
        })
        .collect();
    let mut out = Vec::new();
    if ranges.is_empty() {
        return out;
    }
    let mut idx = 0;
    for row in &g.rows {
        // The range being covered on this row, and its box so far.
        let mut cur: Option<(usize, Rect)> = None;
        for gl in &row.row.glyphs {
            match ranges.iter().position(|r| r.contains(&idx)) {
                Some(k) => {
                    let (x, base) = (row.pos.x + gl.pos.x, row.pos.y + gl.pos.y);
                    let r = Rect::from_min_max(egui::pos2(x, base - gl.font_ascent), egui::pos2(x + gl.advance_width, base - gl.font_ascent + gl.font_height));
                    cur = match cur {
                        Some((j, a)) if j == k => Some((j, a.union(r))),
                        prev => {
                            out.extend(prev.map(|(_, a)| a));
                            Some((k, r))
                        }
                    };
                }
                None => out.extend(cur.take().map(|(_, a)| a)),
            }
            idx += 1;
        }
        out.extend(cur.take().map(|(_, a)| a));
        if row.ends_with_newline {
            idx += 1;
        }
    }
    // As much as the room left for it beside the code (layout_job_scaled).
    let pad = CHIP_PAD * line.scale.unwrap_or(1.0);
    out.into_iter().map(|r| r.expand2(egui::vec2(pad, 0.0))).collect()
}

/// Source of styled lines for a [`DocView`].
pub trait LineSource {
    fn len(&self) -> usize;
    fn styled(&self, i: usize) -> StyledLine;
    /// Cheap per-line content hash used to invalidate cached heights.
    fn hash(&self, i: usize) -> u64;
}

/// Plain monospace text from a [`Doc`].
pub struct PlainLines<'a> {
    pub lines: &'a [String],
    pub face: Face,
}

fn hash_str(s: &str, extra: u64) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    extra.hash(&mut h);
    h.finish()
}

impl LineSource for PlainLines<'_> {
    fn len(&self) -> usize {
        self.lines.len()
    }
    fn styled(&self, i: usize) -> StyledLine {
        StyledLine::new(self.lines[i].clone(), self.face)
    }
    fn hash(&self, i: usize) -> u64 {
        hash_str(&self.lines[i], self.face as u64)
    }
}

impl LineSource for [StyledLine] {
    fn len(&self) -> usize {
        <[StyledLine]>::len(self)
    }
    fn styled(&self, i: usize) -> StyledLine {
        self[i].clone()
    }
    fn hash(&self, i: usize) -> u64 {
        self[i].layout_hash()
    }
}

#[derive(Clone)]
struct Placed {
    line: usize,
    origin: Pos2,
    galley: Arc<Galley>,
    rect: Rect,
}

/// View state for a document: cursor, selection, scroll and the last layout.
#[derive(Clone)]
pub struct DocView {
    pub cursor: Pos,
    pub anchor: Option<Pos>,
    pub scroll_y: f32,
    /// Keep the view pinned to the end while new lines arrive (chat streaming).
    pub follow_tail: bool,
    pub wrap: bool,
    pub padding: Vec2,
    /// Content column width; wider views center it (like a max-width page).
    pub max_width: f32,
    reveal: bool,
    /// Per line: (layout hash, slot height, natural text width plus insets, card).
    heights: Vec<(u64, f32, f32, Option<Block>)>,
    width_key: f32,
    /// [`Theme::layout_key`] the cached heights were measured with.
    style_key: u64,
    placed: Vec<Placed>,
    viewport: Rect,
    /// Preferred column for vertical motion.
    pub goal_col: Option<usize>,
    /// Where the scrollbar thumb was grabbed (offset from its top) during a drag.
    bar_grab: Option<f32>,
    drag_anchor: Option<Pos>,
    /// Clicks in a row at about one place, and when and where the last was: two select a
    /// word, three a line, four everything.
    clicks: u32,
    last_click: Option<(f64, Pos2)>,
    /// Where keyboard scrolling is heading; `scroll_y` follows on a spring.
    scroll_target: Option<f32>,
    /// Where the block cursor was last drawn (tests read it).
    pub block: Option<Rect>,
    /// The spring's velocity (points per second). Kept when the target moves again, so a held
    /// key glides at a steady speed instead of surging on every repeat.
    scroll_vel: f32,
}

/// How long keyboard scrolling takes to settle, in seconds (0: jump). Set from the
/// `scroll-animation-time` setting.
static SCROLL_TIME: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3e4c_cccd); // 0.2

/// Debug: when on, every view records (time, scroll) each time it is drawn (scroll tests).
pub static SCROLL_TRACE: std::sync::Mutex<Option<Vec<(f64, f32)>>> = std::sync::Mutex::new(None);

pub fn set_scroll_time(v: f32) {
    SCROLL_TIME.store(v.max(0.0).to_bits(), std::sync::atomic::Ordering::Relaxed);
}

fn scroll_time() -> f32 {
    f32::from_bits(SCROLL_TIME.load(std::sync::atomic::Ordering::Relaxed))
}

/// Rows kept between the cursor and the view's top or bottom edge (vim's `scrolloff`). Set from
/// the `scroll-margin` setting.
static SCROLL_MARGIN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(10);

pub fn set_scroll_margin(rows: u32) {
    SCROLL_MARGIN.store(rows, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the block cursor is one width over proportional text (an "n" of its font), rather
/// than its character's. Set from the `cursor-block-fixed-width` setting.
static BLOCK_FIXED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_block_fixed(on: bool) {
    BLOCK_FIXED.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// The block cursor's span over a character at `x`, `advance` wide, in `format`: in a
/// proportional font with `cursor-block-fixed-width`, an "n" wide, centered on it.
pub fn block_span(painter: &egui::Painter, format: &egui::TextFormat, x: f32, advance: f32) -> (f32, f32) {
    if !BLOCK_FIXED.load(std::sync::atomic::Ordering::Relaxed) || format.font_id.family != egui::FontFamily::Proportional {
        return (x, advance);
    }
    let mut job = LayoutJob::default();
    job.append("n", 0.0, format.clone());
    let w = painter.layout_job(job).size().x;
    (x + (advance - w) / 2.0, w)
}

/// `c` drawn again in `format` with its glyph's baseline at (`x`, `baseline`), in `color` and
/// without its background or lines: a character over a block cursor.
pub fn redraw_char(painter: &egui::Painter, c: char, mut format: egui::TextFormat, x: f32, baseline: f32, color: Color32) {
    format.color = color;
    format.background = Color32::TRANSPARENT;
    format.underline = Stroke::NONE;
    format.strikethrough = Stroke::NONE;
    let mut job = LayoutJob::default();
    job.append(&c.to_string(), 0.0, format);
    let g = painter.layout_job(job);
    if let Some((row_pos, glyph_pos)) = g.rows.first().and_then(|r| r.glyphs.first().map(|gl| (r.pos, gl.pos))) {
        painter.galley(egui::pos2(x - row_pos.x - glyph_pos.x, baseline - row_pos.y - glyph_pos.y), g, color);
    }
}

/// One step of a critically damped spring from `pos` (velocity `vel`) toward `target`: smooth
/// even when the target keeps moving ("SmoothCD", Game Programming Gems 4).
fn spring(pos: f32, vel: f32, target: f32, settle: f32, dt: f32) -> (f32, f32) {
    // Settled (within ~1%) after `settle` seconds.
    let omega = 6.6 / settle.max(0.001);
    let x = omega * dt;
    let exp = 1.0 / (1.0 + x + 0.48 * x * x + 0.235 * x * x * x);
    let delta = pos - target;
    let temp = (vel + omega * delta) * dt;
    (target + (delta + temp) * exp, (vel - omega * temp) * exp)
}

impl Default for DocView {
    fn default() -> Self {
        DocView {
            cursor: Pos::ZERO,
            anchor: None,
            scroll_y: 0.0,
            follow_tail: false,
            wrap: true,
            padding: egui::vec2(12.0, 8.0),
            max_width: f32::INFINITY,
            reveal: false,
            heights: Vec::new(),
            width_key: 0.0,
            style_key: 0,
            placed: Vec::new(),
            viewport: Rect::NOTHING,
            goal_col: None,
            bar_grab: None,
            drag_anchor: None,
            clicks: 0,
            last_click: None,
            scroll_target: None,
            scroll_vel: 0.0,
            block: None,
        }
    }
}

pub struct ViewOptions {
    pub focused: bool,
    pub cursor: CursorShape,
    pub show_cursor: bool,
    pub selection: SelectionKind,
}

/// How the anchor-to-cursor selection is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionKind {
    /// Up to the cursor (mouse and Emacs regions).
    #[default]
    Exclusive,
    /// Including the character under the cursor (vim visual).
    Inclusive,
    /// Whole lines (vim visual-line).
    Lines,
}

#[derive(Default)]
pub struct ViewResponse {
    /// A line was clicked (single click, no drag).
    pub clicked_line: Option<usize>,
    pub clicked: bool,
    /// A drag over the text began this frame (a mouse selection).
    pub drag_started: bool,
    /// The user scrolled up away from the tail.
    pub scrolled: bool,
    /// A link was clicked: what it points at.
    pub link: Option<String>,
    pub hovered_link: Option<String>,
}

impl DocView {
    pub fn reveal_cursor(&mut self) {
        self.reveal = true;
    }

    pub fn visible_lines(&self) -> Range<usize> {
        match (self.placed.first(), self.placed.last()) {
            (Some(a), Some(b)) => a.line..b.line + 1,
            _ => 0..0,
        }
    }

    pub fn viewport(&self) -> Rect {
        self.viewport
    }

    pub fn screen_rect(&self, p: Pos) -> Option<Rect> {
        let pl = self.placed.iter().find(|pl| pl.line == p.line)?;
        let r = pl.galley.pos_from_cursor(CCursor::new(p.col));
        // As wide as the character: to where the next one starts on the same row.
        let next = pl.galley.pos_from_cursor(CCursor::new(p.col + 1));
        let w = if (next.min.y - r.min.y).abs() < 1.0 && next.min.x > r.min.x + 0.5 { next.min.x - r.min.x } else { 7.0 };
        Some(Rect::from_min_size(pl.origin + r.min.to_vec2(), egui::vec2(w, r.height())))
    }

    /// The screen rectangles covering chars `s..e` of `line`, one per row it wraps over, as a
    /// selection is painted; none when the line isn't on screen.
    pub fn range_rects(&self, line: usize, s: usize, e: usize) -> Vec<Rect> {
        let Some(pl) = self.placed.iter().find(|pl| pl.line == line) else { return Vec::new() };
        range_rects(&pl.galley, s, e, false).into_iter().map(|r| r.translate(pl.origin.to_vec2())).collect()
    }

    /// What the block cursor covers at `p`, by the line laid out last frame: the cell (its
    /// glyph's advance wide, its font's height tall, on its baseline), the baseline's screen y,
    /// and the character with the format it was laid out in. A line's end gets half a space of
    /// the font before it; an empty line, nothing.
    fn glyph_band(&self, painter: &egui::Painter, p: Pos) -> Option<(f32, f32)> {
        if let Some((cell, _, _)) = self.cursor_cell(painter, p) {
            return Some((cell.top(), cell.height()));
        }
        let pl = self.placed.iter().find(|pl| pl.line == p.line)?;
        let mut job = LayoutJob::default();
        job.append("X", 0.0, pl.galley.job.sections.first()?.format.clone());
        let g = painter.layout_job(job);
        let row = g.rows.first()?;
        let gl = row.glyphs.first()?;
        Some((pl.origin.y + row.pos.y + gl.pos.y - gl.font_ascent, gl.font_height))
    }

    /// What the block cursor covers at `p`, by the line laid out last frame: the cell (see
    /// [`block_span`]; its font's height tall, on its baseline), the baseline's screen y, and the
    /// characters under it (their screen x and format), drawn again over it. A line's end gets
    /// half a space of the font; an empty line, nothing.
    fn cursor_cell(&self, painter: &egui::Painter, p: Pos) -> Option<(Rect, f32, Vec<(f32, char, egui::TextFormat)>)> {
        let pl = self.placed.iter().find(|pl| pl.line == p.line)?;
        let job = &pl.galley.job;
        let format_at = |col: usize| {
            let byte = job.text.char_indices().nth(col).map(|(b, _)| b)?;
            job.sections.iter().find(|s| s.byte_range.contains(&egui::epaint::text::ByteIndex(byte))).map(|s| s.format.clone())
        };
        let rows = &pl.galley.rows;
        let mut start = 0;
        for (ri, row) in rows.iter().enumerate() {
            let n = row.char_count_excluding_newline().0;
            if p.col < start + n || ri + 1 == rows.len() {
                let at = row.glyphs.get(p.col - start.min(p.col));
                let g = at.or(row.glyphs.last())?;
                let top_left = pl.origin + row.pos.to_vec2();
                let baseline = top_left.y + g.pos.y;
                let (x, w) = match at.and_then(|g| Some((g, format_at(p.col)?))) {
                    Some((g, format)) => block_span(painter, &format, top_left.x + g.pos.x, g.advance_width),
                    None => (top_left.x + g.pos.x + if at.is_some() { 0.0 } else { g.advance_width }, if at.is_some() { g.advance_width } else { g.font_height * 0.45 }),
                };
                let cell = Rect::from_min_size(egui::pos2(x, baseline - g.font_ascent), egui::vec2(w.max(2.0), g.font_height));
                let under = row
                    .glyphs
                    .iter()
                    .enumerate()
                    .filter(|(_, g)| top_left.x + g.pos.x < cell.right() && top_left.x + g.pos.x + g.advance_width > cell.left() && !g.chr.is_whitespace())
                    .filter_map(|(i, g)| Some((top_left.x + g.pos.x, g.chr, format_at(start + i)?)))
                    .collect();
                return Some((cell, baseline, under));
            }
            start += row.char_count_including_newline().0;
        }
        None
    }

    /// `p` moved by `rows` screen rows over the lines laid out last frame (see
    /// `TextSurface::display_move`).
    pub fn display_move(&self, p: Pos, rows: isize, goal_x: Option<f32>) -> Option<(Pos, f32)> {
        // Every row on screen: (placed line, row, its first char, last row of its line).
        let mut vis: Vec<(usize, usize, usize, bool)> = Vec::new();
        for (pi, pl) in self.placed.iter().enumerate() {
            let n = pl.galley.rows.len();
            let mut start = 0;
            for (ri, row) in pl.galley.rows.iter().enumerate() {
                vis.push((pi, ri, start, ri + 1 == n));
                start += row.char_count_including_newline().0;
            }
        }
        let cur = vis.iter().position(|&(pi, ri, s, last)| {
            let pl = &self.placed[pi];
            let n = pl.galley.rows[ri].char_count_excluding_newline().0;
            pl.line == p.line && p.col >= s && (p.col < s + n || last)
        })?;
        let (pi, ri, s, _) = vis[cur];
        let (pl, row) = (&self.placed[pi], &self.placed[pi].galley.rows[ri]);
        let x = goal_x.unwrap_or_else(|| pl.origin.x + row.pos.x + row.x_offset(egui::epaint::text::CharIndex(p.col - s)));
        let target = usize::try_from(cur as isize + rows).ok().filter(|t| *t < vis.len())?;
        let (tpi, tri, ts, tlast) = vis[target];
        let (tpl, trow) = (&self.placed[tpi], &self.placed[tpi].galley.rows[tri]);
        let n = trow.char_count_excluding_newline().0;
        let c = trow.char_at(x - tpl.origin.x - trow.pos.x).0;
        // A wrapped row ends where the next begins: stay on this row's last character.
        let c = if tlast { c.min(n) } else { c.min(n.saturating_sub(1)) };
        Some((Pos::new(tpl.line, ts + c), x))
    }

    /// Text position under a screen point, if over the text.
    pub fn line_origin(&self, line: usize) -> Option<Pos2> {
        self.placed.iter().find(|p| p.line == line).map(|p| p.origin)
    }

    pub fn pos_at(&self, pt: Pos2) -> Option<Pos> {
        let pl = self
            .placed
            .iter()
            .find(|pl| pt.y >= pl.rect.top() && pt.y < pl.rect.bottom())
            .or_else(|| if pt.y < self.viewport.top() { self.placed.first() } else { self.placed.last() })?;
        let c = pl.galley.cursor_from_pos(pt - pl.origin);
        Some(Pos::new(pl.line, c.index.0))
    }

    /// Paint `src` into `rect`. Handles wheel scrolling and mouse cursor placement/selection.
    /// The content column for a view `width` wide: (left inset, column width).
    fn column(&self, width: f32) -> (f32, f32) {
        let side = self.padding.x.max((width - self.max_width) / 2.0);
        (side, (width - 2.0 * side).max(20.0))
    }

    fn wrap_width(&self, line: &StyledLine, col_w: f32) -> f32 {
        wrap_width(self.wrap, line, col_w)
    }
}

/// The wrap width of `line` in a column `col_w` wide (cards and indents take their share).
fn wrap_width(wrap: bool, line: &StyledLine, col_w: f32) -> f32 {
    {
        if !wrap {
            return f32::INFINITY;
        }
        let w = match &line.block {
            Some(b) => col_w * b.shrink.unwrap_or(1.0) - 2.0 * line.indent,
            None => col_w - line.indent,
        };
        w.min(line.measure.unwrap_or(f32::INFINITY)).max(20.0)
    }
}

impl DocView {
    /// Lay out lines whose content or width changed (cached by layout hash, column width and
    /// theme); returns the content height including padding.
    fn update_heights(&mut self, painter: &egui::Painter, col_w: f32, src: &dyn LineSource, theme: &Theme) -> f32 {
        if (self.width_key - col_w).abs() > 0.5 || self.style_key != theme.layout_key() {
            self.heights.clear();
            self.width_key = col_w;
            self.style_key = theme.layout_key();
        }
        let n = src.len();
        self.heights.resize(n, (u64::MAX, 0.0, 0.0, None));
        for i in 0..n {
            let h = src.hash(i);
            if self.heights[i].0 != h {
                let line = src.styled(i);
                let size = match (&line.diagram, line.image) {
                    (Some(d), _) => d.size(),
                    (None, Some((_, s))) => s,
                    (None, None) => layout_line(painter, &line, theme, self.wrap_width(&line, col_w)).size(),
                };
                self.heights[i] = (h, size.y.max(1.0) + line.gap_above + line.pad_top + line.pad_bottom, size.x + 2.0 * line.indent, line.block);
            }
        }
        self.heights.iter().map(|h| h.1).sum::<f32>() + 2.0 * self.padding.y
    }

    /// The height `src` needs at `width`, wrapped lines included (to size a view to its text).
    pub fn measure(&mut self, ui: &egui::Ui, width: f32, src: &dyn LineSource, theme: &Theme) -> f32 {
        let (_, col_w) = self.column(width);
        self.update_heights(ui.painter(), col_w, src, theme)
    }

    pub fn show(&mut self, ui: &mut egui::Ui, rect: Rect, src: &dyn LineSource, theme: &Theme, opts: &ViewOptions) -> ViewResponse {
        let mut resp = ViewResponse::default();
        let painter = ui.painter_at(rect);
        let n = src.len();
        // The content column: centered when the view is wider than `max_width`.
        let (side, col_w) = self.column(rect.width());
        let col_left = rect.left() + side;
        let col_right = col_left + col_w;
        let wrap = self.wrap;
        let wrap_of = move |line: &StyledLine| -> f32 { wrap_width(wrap, line, col_w) };
        let total = self.update_heights(&painter, col_w, src, theme);
        let view_h = rect.height();
        let max_scroll = (total - view_h).max(0.0);

        // The scrollbar: drag the thumb, or click the track to jump there.
        let scrollable = max_scroll > 1.0;
        let track = Rect::from_min_max(egui::pos2(rect.right() - 12.0, rect.top()), rect.max);
        let bar_h = (view_h * view_h / total.max(1.0)).max(28.0).min(view_h);
        let thumb_top = |scroll: f32| rect.top() + if max_scroll > 0.0 { scroll / max_scroll } else { 0.0 } * (view_h - bar_h);
        let mut bar_active = false;
        if scrollable {
            let bresp = ui.interact(track, ui.scope_id().with(("docview-bar", rect.min.x as i32, rect.min.y as i32)), Sense::click_and_drag());
            bar_active = bresp.hovered() || bresp.dragged();
            if let Some(p) = bresp.interact_pointer_pos() {
                let top = thumb_top(self.scroll_y);
                if bresp.drag_started() || (bresp.clicked() && self.bar_grab.is_none()) {
                    // Grabbing the thumb keeps its offset; the track centers the thumb on the pointer.
                    self.bar_grab = Some(if (top..top + bar_h).contains(&p.y) { p.y - top } else { bar_h / 2.0 });
                }
                if let Some(grab) = self.bar_grab.filter(|_| bresp.dragged() || bresp.clicked() || bresp.drag_started()) {
                    let t = ((p.y - grab - rect.top()) / (view_h - bar_h).max(1.0)).clamp(0.0, 1.0);
                    self.scroll_y = t * max_scroll;
                    self.scroll_target = None;
                    self.scroll_vel = 0.0;
                    self.follow_tail = t >= 0.999;
                    resp.scrolled = true;
                }
            }
            if bresp.drag_stopped() || bresp.clicked() {
                self.bar_grab = None;
            }
            if bar_active {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Default);
            }
        }

        // Input: wheel and mouse (the scrollbar strip belongs to the scrollbar).
        let text_rect = if scrollable { Rect::from_min_max(rect.min, egui::pos2(track.left(), rect.bottom())) } else { rect };
        let response = ui.interact(text_rect, ui.scope_id().with(("docview", rect.min.x as i32, rect.min.y as i32)), Sense::click_and_drag());
        if response.hovered() {
            let dy = ui.input(|i| i.smooth_scroll_delta.y);
            if dy != 0.0 {
                // The wheel is smoothed already; it takes over from keyboard scrolling.
                self.scroll_y = self.scroll_target.take().unwrap_or(self.scroll_y) - dy;
                self.scroll_vel = 0.0;
                if dy > 0.0 {
                    // With nowhere to scroll to, a nudge up doesn't let go of the end.
                    self.follow_tail &= max_scroll <= 0.0;
                    resp.scrolled = true;
                } else if self.scroll_y >= max_scroll - 1.0 {
                    // Scrolling back to the end picks following up again.
                    self.follow_tail = true;
                }
            }
        }
        if self.reveal {
            self.reveal = false;
            let c = self.cursor.line.min(n.saturating_sub(1));
            let line_top: f32 = self.padding.y + self.heights[..c].iter().map(|h| h.1).sum::<f32>();
            // Keep the cursor's row in view, not its whole line: a wrapped paragraph can be taller
            // than the window. Rows come from last frame's layout when the line was on screen.
            // `row`: a row's share of its line's slot, spacing included (a margin row's height).
            let slot = self.heights.get(c).map(|h| h.1).unwrap_or(16.0);
            let (top, h, row) = match self.placed.iter().find(|pl| pl.line == c) {
                Some(pl) => {
                    let r = pl.galley.pos_from_cursor(CCursor::new(self.cursor.col));
                    (line_top + (pl.origin.y - pl.rect.top()) + r.min.y, r.height().max(1.0), slot / pl.galley.rows.len().max(1) as f32)
                }
                None => (line_top, slot.min(view_h / 2.0), slot.min(view_h / 2.0)),
            };
            // At most half the view, so the cursor can still reach every row.
            let margin = (SCROLL_MARGIN.load(std::sync::atomic::Ordering::Relaxed) as f32 * row).min(((view_h - h) / 2.0).max(0.0));
            // Successive moves aim from where the view is heading, not where it is now.
            let base = self.scroll_target.unwrap_or(self.scroll_y);
            let goal = if top < base + margin {
                Some(top - margin)
            } else if top + h > base + view_h - margin {
                Some(top + h - view_h + margin)
            } else {
                None
            };
            if let Some(goal) = goal {
                let goal = goal.clamp(0.0, max_scroll);
                if scroll_time() <= 0.0 {
                    self.scroll_y = goal;
                    self.scroll_target = None;
                } else {
                    // Long jumps (gg, G) skip most of the way, so they don't take long.
                    let far = view_h * 1.5;
                    if (goal - self.scroll_y).abs() > far {
                        self.scroll_y = goal - far.copysign(goal - self.scroll_y);
                    }
                    self.scroll_target = Some(goal);
                }
            }
        }
        if self.follow_tail {
            self.scroll_y = max_scroll;
            self.scroll_target = None;
            self.scroll_vel = 0.0;
        }
        if let Some(t) = self.scroll_target {
            let t = t.clamp(0.0, max_scroll);
            let dt = ui.input(|i| i.stable_dt).clamp(0.001, 0.05);
            (self.scroll_y, self.scroll_vel) = spring(self.scroll_y, self.scroll_vel, t, scroll_time(), dt);
            if (t - self.scroll_y).abs() < 0.3 && self.scroll_vel.abs() < 5.0 {
                self.scroll_y = t;
                self.scroll_target = None;
                self.scroll_vel = 0.0;
            } else {
                ui.ctx().request_repaint();
            }
        }
        self.scroll_y = self.scroll_y.clamp(0.0, max_scroll);
        if let Some(t) = SCROLL_TRACE.lock().unwrap().as_mut() {
            t.push((ui.input(|i| i.time), self.scroll_y));
        }

        // Layout visible lines.
        self.viewport = rect;
        self.placed.clear();
        let mut y = rect.top() + self.padding.y - self.scroll_y;
        let selection = self.anchor.map(|a| ordered(a, self.cursor));
        let radius = theme.radius + 4;
        // Outline of the card being drawn: top edge and horizontal extent.
        let mut outline: Option<(f32, f32, f32, Color32)> = None;
        // Outline of the backdrop panel being drawn: top edge, extent, color, edge to edge.
        let mut panel: Option<(f32, f32, f32, Color32, bool)> = None;
        let stroke_panel = |painter: &egui::Painter, (top, x0, x1, c, band): (f32, f32, f32, Color32, bool), bottom: f32| {
            let stroke = Stroke::new(1.0, c);
            if band {
                painter.hline(x0..=x1, top + 0.5, stroke);
                painter.hline(x0..=x1, bottom - 0.5, stroke);
            } else {
                painter.rect_stroke(Rect::from_min_max(egui::pos2(x0, top), egui::pos2(x1, bottom)), radius, stroke, egui::StrokeKind::Inside);
            }
        };
        // Width of the shrink-to-fit card a line belongs to.
        let mut shrink_w: Option<f32> = None;
        for i in 0..n {
            let h = self.heights[i].1;
            let below = y > rect.bottom();
            if below && outline.is_none() {
                break;
            }
            let line = if y + h < rect.top() || below { None } else { Some(src.styled(i)) };
            let block = self.heights[i].3;
            // A shrinking card is as wide as its widest line (measured across the group).
            if let Some(b) = block.filter(|b| b.shrink.is_some()) {
                if b.top || shrink_w.is_none() {
                    let first = (0..=i).rev().find(|j| self.heights[*j].3.is_none_or(|lb| lb.top)).unwrap_or(i);
                    let last = (i..n).find(|j| self.heights[*j].3.is_none_or(|lb| lb.bottom)).unwrap_or(n - 1);
                    let w = self.heights[first..=last].iter().map(|h| h.2).fold(0.0, f32::max);
                    shrink_w = Some(w.min(col_w * b.shrink.unwrap_or(1.0)));
                }
            }
            let (bx0, bx1) = match block {
                Some(b) if b.shrink.is_some() => (col_right - shrink_w.unwrap_or(col_w), col_right),
                _ => (col_left, col_right),
            };
            let Some(line) = line else {
                if let Some(b) = block {
                    if let (Some(c), None, false) = (b.border, outline, b.top) {
                        outline = Some((rect.top() - 40.0, bx0, bx1, c));
                    }
                    if b.bottom {
                        if let Some((top, x0, x1, c)) = outline.take() {
                            if below {
                                painter.rect_stroke(Rect::from_min_max(egui::pos2(x0, top), egui::pos2(x1, y)), radius, Stroke::new(1.0, c), egui::StrokeKind::Inside);
                            }
                        }
                        shrink_w = None;
                    }
                }
                y += h;
                if below && outline.is_none() {
                    break;
                }
                continue;
            };
            let g = layout_line(&painter, &line, theme, wrap_of(&line));
            let slot_top = y + line.gap_above;
            if let Some(b) = line.backdrop {
                // A rounded panel 20pt out past the column, from the first line's text down
                // through the last line's slot; where the view's margin has no room for that, a
                // band from edge to edge (a panel crammed against the edges looks like a mistake).
                let band = side < 28.0;
                let (x0, x1) = if band { (rect.left(), rect.right()) } else { (col_left - 20.0, col_right + 20.0) };
                let r = Rect::from_min_max(egui::pos2(x0, if b.top { slot_top } else { y }), egui::pos2(x1, y + h));
                let round = |edge: bool| if edge && !band { radius } else { 0 };
                let cr = egui::CornerRadius { nw: round(b.top), ne: round(b.top), sw: round(b.bottom), se: round(b.bottom) };
                painter.rect_filled(r, cr, b.bg);
                if let Some(c) = b.border {
                    if b.top || panel.is_none() {
                        panel = Some((if b.top { slot_top } else { rect.top() - 40.0 }, x0, x1, c, band));
                    }
                }
            }
            let origin = egui::pos2(if block.is_some() { bx0 + line.indent } else { col_left + line.indent }, slot_top + line.pad_top);
            let line_rect = Rect::from_min_max(egui::pos2(rect.left(), y), egui::pos2(rect.right(), y + h));
            if let Some(b) = block {
                let block_rect = Rect::from_min_max(egui::pos2(bx0, if b.top { slot_top } else { y }), egui::pos2(bx1, y + h));
                let cr = egui::CornerRadius {
                    nw: if b.top { radius } else { 0 },
                    ne: if b.top { radius } else { 0 },
                    sw: if b.bottom { radius } else { 0 },
                    se: if b.bottom { radius } else { 0 },
                };
                painter.rect_filled(block_rect, cr, b.bg);
                if let Some(bar) = b.bar {
                    painter.rect_filled(
                        Rect::from_min_size(block_rect.min, egui::vec2(3.0, block_rect.height())),
                        egui::CornerRadius { nw: cr.nw, sw: cr.sw, ne: 0, se: 0 },
                        bar,
                    );
                }
                if let Some(c) = b.border {
                    if b.top || outline.is_none() {
                        outline = Some((if b.top { slot_top } else { rect.top() - 40.0 }, bx0, bx1, c));
                    }
                }
            }
            if let (Some(c), false) = (line.rule_below, block.is_some_and(|b| b.bottom)) {
                painter.hline(bx0..=bx1, (y + h).round() - 0.5, Stroke::new(1.0, c));
            }
            if let Some((m, face)) = &line.marker {
                let mg = painter.layout_job(layout_job(&StyledLine::new(m.clone(), *face), theme, f32::INFINITY));
                let first_row = g.rows.first().map(|r| r.rect().height()).unwrap_or(mg.size().y);
                painter.galley(egui::pos2(origin.x - 8.0 - mg.size().x, origin.y + (first_row - mg.size().y) / 2.0), mg, theme.fg);
            }
            // Marks: a tint behind, a line under.
            for (range, color) in &line.marks {
                for r in row_rects(&g, range.start, range.end) {
                    let r = r.translate(origin.to_vec2());
                    painter.rect_filled(r, 2.0, color.gamma_multiply(0.22));
                    painter.hline(r.x_range(), r.bottom() - 1.0, Stroke::new(1.5, color.gamma_multiply(0.8)));
                }
            }
            // Inline code's chips, under any selection.
            for r in code_chips(&g, &line) {
                painter.rect_filled(r.translate(origin.to_vec2()), (r.height() * 0.2).min(4.0), theme.chip());
            }
            // Selection.
            if let Some((a, b)) = selection {
                if i >= a.line && i <= b.line {
                    let len = char_len(&line.text);
                    let (s, e) = match opts.selection {
                        SelectionKind::Lines => (0, len + 1),
                        kind => {
                            let end = if kind == SelectionKind::Inclusive { b.col + 1 } else { b.col };
                            (if i == a.line { a.col } else { 0 }, if i == b.line { end } else { len + 1 })
                        }
                    };
                    match &line.diagram {
                        // A diagram is selected whole: tinted behind it.
                        Some(d) => {
                            painter.rect_filled(Rect::from_min_size(origin, d.size()).expand(4.0), 6.0, theme.selection);
                        }
                        None => paint_range(&painter, &g, origin, s, e.min(len), e > len, theme.selection),
                    }
                }
            }
            if let Some(d) = &line.diagram {
                // On whatever is behind it: its card, the report's surface, or the page.
                let surface = line.block.map(|b| b.bg).filter(|c| *c != Color32::TRANSPARENT).or(line.backdrop.map(|b| b.bg)).unwrap_or(theme.bg);
                if crate::diagram::paint(&painter, origin, d, theme, surface, response.hover_pos()).is_some() {
                    ui.ctx().request_repaint();
                }
            } else {
            match line.image {
                Some((id, size)) => {
                    let r = Rect::from_min_size(origin, size);
                    crate::images::paint(&painter, id, r, 6.0, theme.bg_alt);
                    painter.rect_stroke(r, 6.0, Stroke::new(1.0, theme.border), egui::StrokeKind::Inside);
                }
                None => {
                    painter.galley(origin, g.clone(), theme.fg);
                }
            }
            }
            if let (Some(color), Some(row)) = (line.spinner, g.rows.first()) {
                let width = row.glyphs.first().map_or(row.rect().height(), |g| g.advance_width);
                let time = painter.ctx().input(|i| i.time);
                crate::chrome::spinner(&painter, origin + egui::vec2(width / 2.0, row.rect().height() / 2.0), row.rect().height() * 0.26, time, color);
                // Only asked for while it is on screen.
                painter.ctx().request_repaint_after(std::time::Duration::from_millis(50));
            }
            // Links: a pointing hand and an underline under the pointer, and the click reported.
            for (range, target) in &line.links {
                for r in range_rects(&g, range.start, range.end, false) {
                    let r = r.translate(origin.to_vec2());
                    let over = response.hover_pos().is_some_and(|p| r.expand2(egui::vec2(1.0, 2.0)).contains(p));
                    if over {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        painter.hline(r.x_range(), r.bottom() - 1.0, Stroke::new(1.0, theme.format(Face::InlineCode).color));
                        if target.starts_with("https://") || target.starts_with("http://") {
                            egui::Popup::new(ui.scope_id().with("link-url"), ui.ctx().clone(), r, response.layer_id).kind(egui::PopupKind::Tooltip).show(|ui| ui.label(target.as_str()));
                        }
                        resp.hovered_link = Some(target.clone());
                    }
                    if response.clicked() && response.interact_pointer_pos().is_some_and(|p| r.expand2(egui::vec2(1.0, 2.0)).contains(p)) {
                        resp.link = Some(target.clone());
                    }
                }
            }
            if let Some((range, text)) = &line.hint {
                for r in range_rects(&g, range.start, range.end, false) {
                    let area = r.translate(origin.to_vec2()).expand(4.0).intersect(rect);
                    if area.is_positive() {
                        ui.interact(area, ui.scope_id().with(("line-hint", i)), egui::Sense::hover()).on_hover_text(text);
                    }
                }
            }
            if let Some(b) = block {
                if b.bottom {
                    if let Some((top, x0, x1, c)) = outline.take() {
                        painter.rect_stroke(Rect::from_min_max(egui::pos2(x0, top), egui::pos2(x1, y + h)), radius, Stroke::new(1.0, c), egui::StrokeKind::Inside);
                    }
                    shrink_w = None;
                }
            }
            if line.backdrop.is_some_and(|b| b.bottom) {
                if let Some(p) = panel.take() {
                    stroke_panel(&painter, p, y + h);
                }
            }
            self.placed.push(Placed {
                line: i,
                origin,
                galley: g,
                rect: line_rect,
            });
            y += h;
        }
        // A panel running past the bottom edge.
        if let Some(p) = panel {
            stroke_panel(&painter, p, rect.bottom() + 40.0);
        }
        // A card running past the bottom edge.
        if let Some((top, x0, x1, c)) = outline {
            painter.rect_stroke(Rect::from_min_max(egui::pos2(x0, top), egui::pos2(x1, rect.bottom() + 40.0)), radius, Stroke::new(1.0, c), egui::StrokeKind::Inside);
        }

        // Cursor.
        self.block = None;
        if opts.show_cursor {
            if let Some(r) = self.screen_rect(self.cursor) {
                let r = self.glyph_band(&painter, self.cursor).map_or(r, |(top, h)| Rect::from_min_size(egui::pos2(r.left(), top), egui::vec2(r.width(), h)));
                let color = if opts.focused { theme.cursor } else { theme.fg_faint };
                let drawn = match (opts.cursor, opts.focused) {
                    (_, false) | (CursorShape::Hollow, _) => {
                        painter.rect_stroke(r, 1.0, Stroke::new(1.0, color), egui::StrokeKind::Inside);
                        r
                    }
                    (CursorShape::Block, true) => match self.cursor_cell(&painter, self.cursor) {
                        // The characters under the block are drawn again over it, in the
                        // background color, as they were laid out.
                        Some((cell, baseline, under)) => {
                            painter.rect_filled(cell, 1.5, color.gamma_multiply(0.85));
                            self.block = Some(cell);
                            let over = painter.with_clip_rect(cell.intersect(painter.clip_rect()));
                            for (x, c, format) in under {
                                redraw_char(&over, c, format, x, baseline, theme.bg);
                            }
                            cell
                        }
                        None => {
                            painter.rect_filled(r, 1.0, color.gamma_multiply(0.85));
                            r
                        }
                    },
                    (CursorShape::Bar, true) => {
                        let bar = Rect::from_min_size(r.min, egui::vec2(2.0, r.height()));
                        painter.rect_filled(bar, 0.0, color);
                        bar
                    }
                    (CursorShape::Underline, true) => {
                        let ul = Rect::from_min_max(egui::pos2(r.left(), r.bottom() - 2.0), r.max);
                        painter.rect_filled(ul, 0.0, color);
                        ul
                    }
                };
                if opts.focused {
                    let clipped = drawn.intersect(painter.clip_rect());
                    if clipped.is_positive() {
                        crate::cursor_trail::report(clipped, r.size(), color, ui.scope_id().with(self as *const Self as usize));
                    }
                }
            }
        }

        // Mouse placement and drag selection.
        if let Some(pt) = response.interact_pointer_pos() {
            resp.drag_started |= response.drag_started();
            if response.drag_started() || response.clicked() {
                // A drag starts where the button went down, not where it was noticed (a few
                // points on, or more for a quick one).
                let pt = if response.drag_started() { ui.input(|i| i.pointer.press_origin()).unwrap_or(pt) } else { pt };
                if let Some(p) = self.pos_at(pt) {
                    self.drag_anchor = Some(p);
                    self.cursor = p;
                    self.anchor = None;
                    self.goal_col = None;
                }
            } else if response.dragged() {
                if let (Some(a), Some(p)) = (self.drag_anchor, self.pos_at(pt)) {
                    if p != a {
                        self.anchor = Some(a);
                    }
                    self.cursor = p;
                }
            }
        }
        if response.clicked() {
            resp.clicked = true;
            resp.clicked_line = response.interact_pointer_pos().and_then(|pt| self.pos_at(pt)).map(|p| p.line);
            // Several clicks in a row: a word, its line, everything.
            let now = ui.input(|i| i.time);
            let at = response.interact_pointer_pos();
            let again = matches!((self.last_click, at), (Some((t, last)), Some(p)) if now - t < 0.5 && last.distance(p) < 6.0);
            self.clicks = if again { self.clicks + 1 } else { 1 };
            self.last_click = at.map(|p| (now, p));
            if let Some(p) = at.and_then(|pt| self.pos_at(pt)).filter(|_| self.clicks >= 2) {
                let line = |l: usize| src.styled(l).text.clone();
                let (from, to) = match self.clicks {
                    2 => {
                        let (a, b) = word_at(&line(p.line), p.col);
                        (Pos::new(p.line, a), Pos::new(p.line, b))
                    }
                    3 => (Pos::new(p.line, 0), Pos::new(p.line, line(p.line).chars().count())),
                    _ => {
                        let last = src.len().saturating_sub(1);
                        (Pos::ZERO, Pos::new(last, line(last).chars().count()))
                    }
                };
                // Vim's visual selection includes the character under the cursor.
                let to = if opts.selection == SelectionKind::Inclusive && to.col > 0 && to != from { Pos::new(to.line, to.col - 1) } else { to };
                self.anchor = Some(from);
                self.cursor = to;
                self.drag_anchor = None;
            }
        }

        // Scrollbar: a thin thumb that widens under the pointer.
        if scrollable {
            let w = if bar_active { 7.0 } else { 4.0 };
            let bar = Rect::from_min_size(egui::pos2(rect.right() - w - 3.0, thumb_top(self.scroll_y)), egui::vec2(w, bar_h));
            let alpha = if bar_active { 0.9 } else if response.hovered() { 0.6 } else { 0.35 };
            painter.rect_filled(bar, w / 2.0, theme.fg_faint.gamma_multiply(alpha));
        }
        resp
    }
}

/// The word around char column `col` of `line` as a char range: letters, digits and `_`, or a
/// run of spaces, or a run of the same punctuation.
pub fn word_at(line: &str, col: usize) -> (usize, usize) {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() {
        return (0, 0);
    }
    let col = col.min(chars.len() - 1);
    let class = |c: char| if c.is_alphanumeric() || c == '_' { 0 } else if c.is_whitespace() { 1 } else { 2 };
    let k = class(chars[col]);
    let same = |c: char| class(c) == k && (k != 2 || c == chars[col]);
    let mut a = col;
    while a > 0 && same(chars[a - 1]) {
        a -= 1;
    }
    let mut b = col + 1;
    while b < chars.len() && same(chars[b]) {
        b += 1;
    }
    (a, b)
}

fn paint_range(painter: &egui::Painter, g: &Galley, origin: Pos2, s: usize, e: usize, to_eol: bool, color: Color32) {
    for r in range_rects(g, s, e, to_eol) {
        painter.rect_filled(r.translate(origin.to_vec2()), 2.0, color);
    }
}

/// The rectangles (one per row it spans, in galley coordinates) covering chars `s..e` of a
/// laid-out line; `to_eol` reaches a little past the end, for a selection that goes on.
/// Characters `s..e` of a galley as one box per row they cover, each as wide as the text it
/// holds on that row (a wrapped row's trailing space left out): what a review's comment is
/// about, marked without spilling past the words.
fn row_rects(g: &Galley, s: usize, e: usize) -> Vec<Rect> {
    use egui::epaint::text::CharIndex;
    let mut out = Vec::new();
    let mut start = 0;
    for row in &g.rows {
        let n = row.char_count_excluding_newline().0;
        let (a, mut b) = (s.max(start), e.min(start + n));
        while b > a && row.glyphs.get(b - 1 - start).is_some_and(|gl| gl.chr.is_whitespace()) {
            b -= 1;
        }
        if a < b {
            let r = row.rect();
            let x0 = row.pos.x + row.x_offset(CharIndex(a - start));
            let x1 = row.pos.x + row.x_offset(CharIndex(b - start));
            out.push(Rect::from_min_max(egui::pos2(x0, r.min.y), egui::pos2(x1, r.max.y)));
        }
        start += row.char_count_including_newline().0;
        if start >= e {
            break;
        }
    }
    out
}

fn range_rects(g: &Galley, s: usize, e: usize, to_eol: bool) -> Vec<Rect> {
    let a = g.pos_from_cursor(CCursor::new(s));
    let b = g.pos_from_cursor(CCursor::new(e));
    let tail = if to_eol { 6.0 } else { 0.0 };
    let right_edge = g.rect.width().max(b.max.x) + tail;
    if (a.min.y - b.min.y).abs() < 1.0 {
        return vec![Rect::from_min_max(a.min, egui::pos2(b.min.x + tail, a.max.y))];
    }
    let mut out = vec![Rect::from_min_max(a.min, egui::pos2(right_edge, a.max.y))];
    if b.min.y > a.max.y + 0.5 {
        out.push(Rect::from_min_max(egui::pos2(0.0, a.max.y), egui::pos2(right_edge, b.min.y)));
    }
    out.push(Rect::from_min_max(egui::pos2(0.0, b.min.y), egui::pos2(b.min.x + tail, b.max.y)));
    out
}

/// A [`Doc`] plus its [`DocView`]: the editable text surface used by text buffers,
/// the chat prompt and the minibuffer.
#[derive(Clone, Default)]
pub struct TextArea {
    pub doc: Doc,
    pub view: DocView,
    pub read_only: bool,
}

impl TextArea {
    pub fn new(text: &str) -> Self {
        TextArea {
            doc: Doc::from_text(text),
            view: DocView::default(),
            read_only: false,
        }
    }
    pub fn text(&self) -> String {
        self.doc.text()
    }
    pub fn set_text(&mut self, text: &str) {
        self.doc.set_text(text);
        self.view.cursor = self.doc.clamp(self.view.cursor);
        self.view.anchor = None;
    }
    pub fn clear(&mut self) {
        self.set_text("");
        self.view.cursor = Pos::ZERO;
    }
    pub fn move_to_end(&mut self) {
        let l = self.doc.lines.len() - 1;
        self.view.cursor = Pos::new(l, char_len(&self.doc.lines[l]));
    }
}

impl TextSurface for TextArea {
    fn line_count(&self) -> usize {
        self.doc.lines.len()
    }
    fn line(&self, i: usize) -> String {
        self.doc.lines.get(i).cloned().unwrap_or_default()
    }
    fn cursor(&self) -> Pos {
        self.view.cursor
    }
    fn set_cursor(&mut self, p: Pos) {
        self.view.cursor = self.doc.clamp(p);
        self.view.reveal_cursor();
    }
    fn anchor(&self) -> Option<Pos> {
        self.view.anchor
    }
    fn set_anchor(&mut self, a: Option<Pos>) {
        self.view.anchor = a.map(|a| self.doc.clamp(a));
    }
    fn editable_at(&self, _p: Pos) -> bool {
        !self.read_only
    }
    fn insert(&mut self, at: Pos, text: &str) -> Pos {
        if self.read_only {
            return at;
        }
        let c = self.view.cursor;
        self.doc.insert(at, text, c)
    }
    fn delete(&mut self, from: Pos, to: Pos) -> String {
        if self.read_only {
            return String::new();
        }
        let c = self.view.cursor;
        self.doc.delete(from, to, c)
    }
    fn undo(&mut self) -> bool {
        match self.doc.undo() {
            Some(c) => {
                self.set_cursor(c);
                true
            }
            None => false,
        }
    }
    fn redo(&mut self) -> bool {
        match self.doc.redo() {
            Some(c) => {
                self.set_cursor(c);
                true
            }
            None => false,
        }
    }
    fn undo_boundary(&mut self) {
        self.doc.boundary();
    }
    fn visible_lines(&self) -> Range<usize> {
        self.view.visible_lines()
    }
    fn screen_rect(&self, p: Pos) -> Option<Rect> {
        self.view.screen_rect(p)
    }
    fn range_rects(&self, line: usize, s: usize, e: usize) -> Vec<Rect> {
        self.view.range_rects(line, s, e)
    }
    fn display_move(&self, p: Pos, rows: isize, goal_x: Option<f32>) -> Option<(Pos, f32)> {
        self.view.display_move(p, rows, goal_x)
    }
    fn reveal_cursor(&mut self) {
        self.view.reveal_cursor();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prose_wraps_at_its_measure_however_wide_the_column() {
        let prose = StyledLine::new("text", Face::AssistantText).measure(500.0);
        assert_eq!(wrap_width(true, &prose, 860.0), 500.0);
        // A narrower column still wins.
        assert_eq!(wrap_width(true, &prose, 400.0), 400.0);
        // Code and cards (no measure) use the whole column.
        assert_eq!(wrap_width(true, &StyledLine::new("code", Face::Code), 860.0), 860.0);
        assert_eq!(wrap_width(false, &prose, 860.0), f32::INFINITY);
    }

    #[test]
    fn doc_insert_delete_undo() {
        let mut d = Doc::from_text("hello\nworld");
        let end = d.insert(Pos::new(0, 5), " there\nbig", Pos::ZERO);
        assert_eq!(d.text(), "hello there\nbig\nworld");
        assert_eq!(end, Pos::new(1, 3));
        d.boundary();
        let removed = d.delete(Pos::new(0, 5), Pos::new(1, 3), end);
        assert_eq!(removed, " there\nbig");
        assert_eq!(d.text(), "hello\nworld");
        d.undo();
        assert_eq!(d.text(), "hello there\nbig\nworld");
        d.undo();
        assert_eq!(d.text(), "hello\nworld");
        d.redo();
        assert_eq!(d.text(), "hello there\nbig\nworld");
    }
}
