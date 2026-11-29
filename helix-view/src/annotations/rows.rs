//! Virtual rows a view reserves below document lines.
//!
//! Diff alignment spacers and inline review comments both want rows on the same
//! lines. They are computed once into a single [`VirtualRowPlan`], which the
//! reserving [`LineAnnotation`] and the painting `Decoration` share by `Rc` and
//! walk as the same slice. Keeping them in agreement matters: the formatter lays
//! text out around the reserved count, so a decoration that paints more rows
//! than were reserved overwrites real text, and the damage shows up wherever the
//! rows are rather than where the mistake was made.

use helix_core::doc_formatter::{DocumentFormatter, TextFormat};
use helix_core::text_annotations::{LineAnnotation, TextAnnotations};
use helix_core::{Position, Rope};
use helix_vcs::DiffHandle;
use std::{cell::Cell, collections::BTreeMap, ops::Range, rc::Rc};

use crate::graphics::Style;
use crate::review::ThreadId;

/// One styled piece of a comment row.
///
/// Markdown rendering produces these. A default [`Style`] means "use the row's
/// own comment style" — the painter then keeps the role colour and the focus
/// background.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentSpan {
    pub text: String,
    pub style: Style,
}

/// A markdown link as it landed on one row: the text it shows, in display
/// columns of that row, and where it points.
///
/// Kept because the row only shows the link's text. `the helper](a.py#L12)`
/// draws as `the helper`, so the destination cannot be found again by reading
/// the row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentLink {
    /// Display columns `[start, end)` of the link text on the row.
    pub start: usize,
    pub end: usize,
    pub dest: String,
}

/// One screen row of a comment body, already wrapped to the pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentLine {
    pub spans: Vec<CommentSpan>,
    pub links: Vec<CommentLink>,
}

impl CommentLine {
    pub fn plain(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            spans: vec![CommentSpan {
                text,
                style: Style::default(),
            }],
            links: Vec::new(),
        }
    }

    /// The row with its styling stripped, which is what a copy of that row is.
    pub fn text(&self) -> String {
        self.spans.iter().map(|span| span.text.as_str()).collect()
    }
}

/// How much attention a thread currently has.
///
/// Two levels, because the cursor merely passing a line is a weaker statement
/// than stopping on its box. Only the stronger one takes the keys that walk a
/// thread's history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attention {
    /// Elsewhere in the buffer.
    Idle,
    /// The cursor is on the line this thread is anchored to.
    UnderCursor,
    /// The cursor has stopped on the box itself.
    Focused,
}

/// How a comment row should be painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentRowKind {
    /// The single row a collapsed thread occupies.
    Summary,
    /// Text the user wrote.
    User,
    /// Text the agent replied.
    Agent,
    /// A draft that has not been sent yet.
    Pending,
    /// The anchored line is gone.
    Orphaned,
}

/// What the in-box cursor and its selection do to one row.
///
/// The cursor cannot land in virtual rows, so a box that wants a selection has
/// to draw its own. Only a focused box marks anything: an idle one has no
/// cursor to show.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RowMark {
    #[default]
    None,
    /// Within the selection being made inside the box.
    Selected,
    /// The row the in-box cursor is on. `col` is the display column it points
    /// at, drawn as a single cell so it is visible what `gf` will look at.
    Cursor { col: u16 },
    /// Display columns `[start, end)` picked out on an otherwise plain row,
    /// such as the conversation id just copied from a header.
    Span { start: u16, end: u16 },
}

/// One virtual row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VirtualRow {
    /// Alignment padding on the short side of a side-by-side diff.
    Spacer,
    /// Space held for a comment box that is currently being typed into. The
    /// input draws over these, so they only have to exist and be the right
    /// number for the code below to sit in the right place.
    Composing,
    /// One screen row of a review thread, already wrapped to the pane width.
    Comment {
        thread: ThreadId,
        kind: CommentRowKind,
        text: String,
        /// Markdown styling for `text`. Empty means paint `text` with the row
        /// style. When set, the pieces concatenate to `text`.
        spans: Vec<CommentSpan>,
        attention: Attention,
        mark: RowMark,
        /// Which wrapped line of the entry this row shows, if it shows one at
        /// all: a header or a collapsed summary is not part of the body. This
        /// is what the mouse lands on, so it has to come from the same place
        /// the text did.
        body: Option<usize>,
    },
}

/// Every virtual row a view wants, computed once per frame.
#[derive(Debug, Default)]
pub struct VirtualRowPlan {
    /// Sorted by document line. Rows are emitted after their line, in slice order.
    rows: Vec<(usize, Vec<VirtualRow>)>,
    /// Alignment spacers to reserve *before* document line 0 (for top-of-file
    /// insertions on the opposite pane).
    leading_spacers: usize,
}

impl VirtualRowPlan {
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.leading_spacers == 0
    }

    pub fn leading_spacers(&self) -> usize {
        self.leading_spacers
    }

    /// The rows to emit after `doc_line`, in render order.
    pub fn rows_at(&self, doc_line: usize) -> &[VirtualRow] {
        self.rows
            .binary_search_by_key(&doc_line, |(line, _)| *line)
            .map(|idx| self.rows[idx].1.as_slice())
            .unwrap_or_default()
    }

    /// Document lines carrying at least one comment row, for gutter marking and
    /// for `]c`/`[c` navigation.
    pub fn comment_lines(&self) -> impl Iterator<Item = usize> + '_ {
        self.rows.iter().filter_map(|(line, rows)| {
            rows.iter()
                .any(|row| matches!(row, VirtualRow::Comment { .. }))
                .then_some(*line)
        })
    }

    /// The thread whose rows sit below `doc_line`, if any.
    pub fn thread_at(&self, doc_line: usize) -> Option<ThreadId> {
        self.rows_at(doc_line).iter().find_map(|row| match row {
            VirtualRow::Comment { thread, .. } => Some(*thread),
            VirtualRow::Spacer | VirtualRow::Composing => None,
        })
    }
}

/// Accumulates rows while a plan is being assembled from its several sources.
#[derive(Default)]
pub struct VirtualRowPlanBuilder {
    by_line: BTreeMap<usize, Vec<VirtualRow>>,
    leading_spacers: usize,
}

impl VirtualRowPlanBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Alignment padding for a side-by-side diff, from the hunks of `diff_handle`.
    ///
    /// Emitted after the last line of the hunk (or as leading virtual rows before
    /// line 0 for top-of-file insertions on a non-empty buffer) so paired lines
    /// align from the top and deficit rows pad the bottom of the hunk.
    pub fn add_diff_spacers(&mut self, diff_handle: &DiffHandle, text: &Rope) {
        let diff = diff_handle.load();
        let has_content = text.len_chars() > 0;
        for i in 0..diff.len() {
            let hunk = diff.nth_hunk(i);
            let before_len = hunk.before.len() as usize;
            let after_len = hunk.after.len() as usize;
            if before_len <= after_len {
                continue;
            }
            let deficit = before_len - after_len;
            if hunk.after.end == 0 && has_content {
                self.leading_spacers += deficit;
            } else {
                let emit_after = (hunk.after.end as usize).saturating_sub(1);
                self.by_line
                    .entry(emit_after)
                    .or_default()
                    .extend(std::iter::repeat(VirtualRow::Spacer).take(deficit));
            }
        }
    }

    /// Alignment padding for a side-by-side diff when either pane soft-wraps,
    /// so one document line can take a different number of rows on each side.
    ///
    /// Lines in `visible` are measured against the line they face. Measuring
    /// means formatting, so a hunk outside `visible` falls back to its line
    /// count, which keeps anything measuring past the viewport close until the
    /// hunk is drawn.
    ///
    /// Padding goes below a hunk rather than above it: a replacement pairs its
    /// lines off from the top, and the rows it is short of are its last ones.
    #[allow(clippy::too_many_arguments)]
    pub fn add_wrapped_diff_spacers(
        &mut self,
        diff_handle: &DiffHandle,
        text: &Rope,
        format: &TextFormat,
        peer_format: &TextFormat,
        visible: Range<usize>,
        annotations: &TextAnnotations,
        peer_annotations: &TextAnnotations,
    ) {
        let diff = diff_handle.load();
        let peer = diff.diff_base();
        let mut padding = BTreeMap::<usize, usize>::new();

        let mut line = visible.start;
        while line < visible.end {
            if let Some(fold) =
                helix_core::fold::fold_at(annotations.folds(), text.line_to_char(line))
            {
                let header = fold.header_line(text.slice(..));
                let hidden = fold.lines(text.slice(..));
                for hidden_line in hidden.start..hidden.end {
                    if let Some(peer_line) =
                        peer_line_for(diff_handle, hidden_line).filter(|&l| l < peer.len_lines())
                    {
                        let peer_h = line_height(peer, peer_line, peer_format, peer_annotations);
                        if peer_h > 0 {
                            *padding.entry(header).or_default() += peer_h;
                        }
                    }
                }
                line = hidden.end;
                continue;
            }
            if let Some(peer_line) = peer_line_for(diff_handle, line).filter(|&l| l < peer.len_lines()) {
                let deficit = line_height(peer, peer_line, peer_format, peer_annotations)
                    .saturating_sub(line_height(text, line, format, annotations));
                if deficit > 0 {
                    *padding.entry(line).or_default() += deficit;
                }
            }
            line += 1;
        }

        for index in 0..diff.len() {
            let hunk = diff.nth_hunk(index);
            let missing = hunk.before.start as usize + hunk.after.len() as usize;
            let before_end = hunk.before.end as usize;
            if missing >= before_end {
                continue;
            }
            let raw_emit_after = (hunk.after.end as usize).saturating_sub(1);
            let emit_after = if raw_emit_after < text.len_lines() {
                helix_core::fold::fold_at(annotations.folds(), text.line_to_char(raw_emit_after))
                    .map_or(raw_emit_after, |fold| fold.header_line(text.slice(..)))
            } else {
                raw_emit_after
            };
            let extra: usize =
                if visible.contains(&emit_after) || visible.contains(&raw_emit_after) {
                    (missing..before_end)
                        .map(|line| line_height(peer, line, peer_format, peer_annotations))
                        .sum()
                } else {
                    let hidden: usize = peer_annotations
                        .folds()
                        .iter()
                        .map(|fold| {
                            let lines = fold.lines(peer.slice(..));
                            lines
                                .end
                                .min(before_end)
                                .saturating_sub(lines.start.max(missing))
                        })
                        .sum();
                    (before_end - missing).saturating_sub(hidden)
                };
            if hunk.after.end == 0 && text.len_chars() > 0 {
                self.leading_spacers += extra;
            } else {
                *padding.entry(emit_after).or_default() += extra;
            }
        }

        for (line, rows) in padding {
            self.by_line
                .entry(line)
                .or_default()
                .extend(std::iter::repeat(VirtualRow::Spacer).take(rows));
        }
    }

    pub fn add_comment_rows(&mut self, doc_line: usize, rows: Vec<VirtualRow>) {
        if rows.is_empty() {
            return;
        }
        self.by_line.entry(doc_line).or_default().extend(rows);
    }

    /// Hidden lines cannot own screen rows. Their comments return when the
    /// fold is opened, while the visible header keeps its own rows.
    pub fn retain_visible_rows(&mut self, text: &Rope, folds: &[helix_core::fold::Fold]) {
        if !folds.is_empty() {
            self.by_line.retain(|&line, _| {
                line < text.len_lines()
                    && helix_core::fold::fold_at(folds, text.line_to_char(line)).is_none()
            });
        }
    }

    pub fn build(self) -> VirtualRowPlan {
        VirtualRowPlan {
            rows: self.by_line.into_iter().collect(),
            leading_spacers: self.leading_spacers,
        }
    }
}

/// Reserves the rows described by a [`VirtualRowPlan`].
pub struct VirtualRowLines {
    plan: Rc<VirtualRowPlan>,
    last_emitted_doc_line: Cell<Option<usize>>,
}

impl VirtualRowLines {
    pub fn new(plan: Rc<VirtualRowPlan>) -> Self {
        Self {
            plan,
            last_emitted_doc_line: Cell::new(None),
        }
    }
}

impl LineAnnotation for VirtualRowLines {
    fn leading_virtual_lines(&mut self, first_doc_line: usize) -> usize {
        if first_doc_line == 0 {
            self.plan.leading_spacers()
        } else {
            0
        }
    }

    fn insert_virtual_lines_on_soft_wrap(&mut self, _: usize, _: Position, _: usize) -> Position {
        Position::default()
    }

    fn reset_pos(&mut self, _char_idx: usize) -> usize {
        self.last_emitted_doc_line.set(None);
        usize::MAX
    }

    fn insert_virtual_lines(
        &mut self,
        _line_end_char_idx: usize,
        _line_end_visual_pos: Position,
        doc_line: usize,
    ) -> Position {
        // Whole-line rows belong after the final wrapped row. Soft wraps use
        // the separate hook above, so checkpoints within a long line cannot
        // cause these rows to be reserved again.
        if self.last_emitted_doc_line.get() == Some(doc_line) {
            return Position::default();
        }

        let rows = self.plan.rows_at(doc_line).len();
        if rows > 0 {
            self.last_emitted_doc_line.set(Some(doc_line));
            Position::new(rows, 0)
        } else {
            Position::default()
        }
    }
}

fn peer_line_for(diff_handle: &DiffHandle, line: usize) -> Option<usize> {
    let diff = diff_handle.load();
    let mut peer_line = Some(line);
    for index in 0..diff.len() {
        let hunk = diff.nth_hunk(index);
        if line < hunk.after.start as usize {
            break;
        }
        if line < hunk.after.end as usize {
            let offset = line - hunk.after.start as usize;
            return (offset < hunk.before.len() as usize)
                .then_some(hunk.before.start as usize + offset);
        }
        peer_line = Some(
            line.saturating_add(hunk.before.end as usize)
                .saturating_sub(hunk.after.end as usize),
        );
    }
    peer_line
}

fn line_height(
    text: &Rope,
    line: usize,
    format: &TextFormat,
    annotations: &TextAnnotations,
) -> usize {
    if helix_core::fold::fold_at(annotations.folds(), text.line_to_char(line)).is_some() {
        return 0;
    }
    if !format.soft_wrap {
        return 1;
    }
    DocumentFormatter::new_at_prev_checkpoint(
        text.slice(..),
        format,
        annotations,
        text.line_to_char(line),
    )
    .take_while(|grapheme| grapheme.line_idx == line)
    .map(|grapheme| grapheme.visual_pos.row + 1)
    .max()
    .unwrap_or(1)
}

/// Greedy wrap of plain comment text to `width` columns.
///
/// Deliberately simple: comment bodies are prose, and running them through the
/// document formatter would mean building a `TextFormat` and a rope slice per
/// row for no visible gain. Always returns at least one line so an empty
/// message still occupies the row it reserved.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut lines = Vec::new();

    for raw_line in text.split('\n') {
        let mut current = String::new();
        for word in raw_line.split_whitespace() {
            if current.is_empty() {
                current.push_str(word);
            } else if current.chars().count() + 1 + word.chars().count() <= width {
                current.push(' ');
                current.push_str(word);
            } else {
                lines.push(std::mem::take(&mut current));
                current.push_str(word);
            }
            // A single word longer than the line has to be broken somewhere.
            while current.chars().count() > width {
                let head: String = current.chars().take(width).collect();
                let tail: String = current.chars().skip(width).collect();
                lines.push(head);
                current = tail;
            }
        }
        lines.push(current);
    }

    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[cfg(test)]
mod test {
    use super::*;

    #[tokio::test]
    async fn fold_in_one_split_diff_pane_adds_alignment_spacers_on_header() {
        use helix_core::doc_formatter::TextFormat;
        use helix_core::fold::Fold;
        use helix_core::text_annotations::TextAnnotations;
        use helix_core::Rope;

        let base = Rope::from("L1_old\nL2\nL3\nL4\nL5\n");
        let work = Rope::from("L1_new\nL2\nL3\nL4\nL5\n");
        let diff_handle = settled_diff(&base, &work).await;
        let format = TextFormat::default();

        // Fold lines 1..=2 (header = line 0, hiding L2 and L3) on the working side only.
        let work_folds = vec![Fold::new(work.slice(..), 0, 2).unwrap()];
        let mut work_ann = TextAnnotations::default();
        work_ann.set_folds(&work_folds);
        let base_ann = TextAnnotations::default();

        let mut builder = VirtualRowPlanBuilder::new();
        builder.add_wrapped_diff_spacers(
            &diff_handle,
            &work,
            &format,
            &format,
            0..work.len_lines(),
            &work_ann,
            &base_ann,
        );
        builder.retain_visible_rows(&work, &work_folds);
        let plan = builder.build();
        assert_eq!(
            plan.rows_at(0),
            &[VirtualRow::Spacer, VirtualRow::Spacer],
            "folding L2..=L3 in one pane should add 2 spacers under the fold header"
        );

        // When both panes fold the same lines, no spacers are needed.
        let base_folds = vec![Fold::new(base.slice(..), 0, 2).unwrap()];
        let mut both_base_ann = TextAnnotations::default();
        both_base_ann.set_folds(&base_folds);
        let mut builder = VirtualRowPlanBuilder::new();
        builder.add_wrapped_diff_spacers(
            &diff_handle,
            &work,
            &format,
            &format,
            0..work.len_lines(),
            &work_ann,
            &both_base_ann,
        );
        builder.retain_visible_rows(&work, &work_folds);
        let plan = builder.build();
        assert!(
            plan.rows_at(0).is_empty(),
            "matching folds in both panes should emit 0 spacers"
        );
    }

    #[test]
    fn regression_long_line_checkpoints_do_not_duplicate_virtual_rows() {
        use helix_core::doc_formatter::{DocumentFormatter, TextFormat};
        use helix_core::text_annotations::TextAnnotations;
        use helix_core::Rope;
        let text = Rope::from(format!("{}\ntail\n", "x".repeat(10_000)));
        let format = TextFormat {
            soft_wrap: true,
            viewport_width: 32,
            ..TextFormat::default()
        };
        let mut builder = VirtualRowPlanBuilder::new();
        builder.add_comment_rows(0, vec![VirtualRow::Spacer; 3]);
        let mut annotations = TextAnnotations::default();
        annotations.add_line_annotation(Box::new(VirtualRowLines::new(Rc::new(builder.build()))));
        for anchor in [0, 5_000, 9_000] {
            let graphemes: Vec<_> = DocumentFormatter::new_at_prev_checkpoint(
                text.slice(..),
                &format,
                &annotations,
                anchor,
            )
            .collect();
            let mut rows: Vec<_> = graphemes
                .iter()
                .filter(|g| g.line_idx == 0)
                .map(|g| g.visual_pos.row)
                .collect();
            rows.dedup();
            assert_eq!(rows, (0..rows.len()).collect::<Vec<_>>());
            assert_eq!(
                graphemes
                    .iter()
                    .find(|g| g.line_idx == 1)
                    .unwrap()
                    .visual_pos
                    .row,
                rows.len() + 3
            );
        }
    }

    #[test]
    fn regression_virtual_rows_follow_the_last_wrapped_row() {
        use helix_core::doc_formatter::{DocumentFormatter, TextFormat};
        use helix_core::text_annotations::TextAnnotations;
        let text = helix_core::Rope::from("one two three four five six\ntail\n");
        let format = TextFormat {
            soft_wrap: true,
            viewport_width: 8,
            ..TextFormat::default()
        };
        let mut builder = VirtualRowPlanBuilder::new();
        builder.add_comment_rows(0, vec![VirtualRow::Spacer; 3]);
        let inline = [helix_core::text_annotations::InlineAnnotation::new(
            1,
            "inline\nannotation",
        )];
        let mut annotations = TextAnnotations::default();
        annotations.add_inline_annotations(&inline, None);
        annotations.add_line_annotation(Box::new(VirtualRowLines::new(Rc::new(builder.build()))));
        let formatted: Vec<_> =
            DocumentFormatter::new_at_prev_checkpoint(text.slice(..), &format, &annotations, 0)
                .collect();
        let mut rows: Vec<_> = formatted
            .iter()
            .filter(|g| g.line_idx == 0)
            .map(|g| g.visual_pos.row)
            .collect();
        rows.dedup();
        assert_eq!(rows, (0..rows.len()).collect::<Vec<_>>());
        assert_eq!(
            formatted
                .iter()
                .find(|g| g.line_idx == 1)
                .unwrap()
                .visual_pos
                .row,
            rows.len() + 3
        );
    }

    #[test]
    fn regression_folded_lines_have_no_height_or_virtual_rows() {
        use helix_core::{fold::Fold, text_annotations::InlineAnnotation};
        let text = Rope::from("header\nhidden\ntail\n");
        let folds = [Fold::new(text.slice(..), 0, 1).unwrap()];
        let placeholders = [InlineAnnotation::new(6, " folded block")];
        let mut annotations = TextAnnotations::default();
        annotations
            .set_folds(&folds)
            .add_inline_annotations(&placeholders, None);
        let format = TextFormat {
            soft_wrap: true,
            viewport_width: 10,
            ..TextFormat::default()
        };
        assert_eq!(line_height(&text, 1, &format, &annotations), 0);
        assert!(line_height(&text, 0, &format, &annotations) > 1);
        let mut builder = VirtualRowPlanBuilder::new();
        builder.add_comment_rows(0, vec![VirtualRow::Composing]);
        builder.add_comment_rows(1, vec![VirtualRow::Composing, VirtualRow::Spacer]);
        builder.add_comment_rows(2, vec![VirtualRow::Composing]);
        builder.retain_visible_rows(&text, &folds);
        let plan = builder.build();
        assert_eq!(plan.rows_at(0).len(), 1);
        assert!(plan.rows_at(1).is_empty());
        assert_eq!(plan.rows_at(2).len(), 1);
    }

    #[tokio::test]
    async fn regression_wrapped_spacers_measure_fold_placeholders_below_the_header() {
        use helix_core::{fold::Fold, text_annotations::InlineAnnotation};
        let before = Rope::from("head\nhidden\na long line that wraps below the fold\ntail\n");
        let after = Rope::from("head\nhidden\nshort\ntail\n");
        let handle = settled_diff(&before, &after).await;
        let folds = [Fold::new(after.slice(..), 0, 1).unwrap()];
        let placeholders = [InlineAnnotation::new(4, " folded block")];
        let mut annotations = TextAnnotations::default();
        annotations
            .set_folds(&folds)
            .add_inline_annotations(&placeholders, None);
        let format = TextFormat {
            soft_wrap: true,
            viewport_width: 12,
            ..TextFormat::default()
        };
        let mut builder = VirtualRowPlanBuilder::new();
        builder.add_wrapped_diff_spacers(
            &handle,
            &after,
            &format,
            &format,
            0..4,
            &annotations,
            &annotations,
        );
        builder.retain_visible_rows(&after, &folds);
        let plan = builder.build();
        assert!(plan.rows_at(1).is_empty());
        assert_eq!(
            plan.rows_at(2).len(),
            line_height(&before, 2, &format, &annotations)
                - line_height(&after, 2, &format, &annotations)
        );
        assert!(!plan.rows_at(2).is_empty());
    }

    #[test]
    fn wrap_breaks_on_words() {
        assert_eq!(
            wrap_text("the quick brown fox jumps", 10),
            vec!["the quick", "brown fox", "jumps"]
        );
    }

    #[test]
    fn wrap_splits_a_word_too_long_to_fit() {
        assert_eq!(
            wrap_text("supercalifragilistic", 8),
            vec!["supercal", "ifragili", "stic"]
        );
    }

    #[test]
    fn wrap_keeps_explicit_newlines_and_never_returns_nothing() {
        assert_eq!(wrap_text("one\ntwo", 20), vec!["one", "two"]);
        assert_eq!(wrap_text("", 20), vec![""]);
    }

    #[test]
    fn plan_reports_rows_and_comment_lines() {
        let mut builder = VirtualRowPlanBuilder::new();
        builder.add_comment_rows(
            4,
            vec![VirtualRow::Comment {
                thread: ThreadId(1),
                kind: CommentRowKind::User,
                text: "why?".into(),
                spans: Vec::new(),
                attention: Attention::Idle,
                mark: RowMark::None,
                body: Some(0),
            }],
        );
        builder.add_comment_rows(9, vec![VirtualRow::Spacer]);
        let plan = builder.build();

        assert_eq!(plan.rows_at(4).len(), 1);
        assert_eq!(plan.rows_at(9).len(), 1);
        assert_eq!(plan.rows_at(5).len(), 0);
        assert_eq!(plan.comment_lines().collect::<Vec<_>>(), vec![4]);
        assert_eq!(plan.thread_at(4), Some(ThreadId(1)));
        assert_eq!(plan.thread_at(9), None);
    }

    async fn settled_diff(before: &Rope, after: &Rope) -> DiffHandle {
        let handle = DiffHandle::new(before.clone(), after.clone());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while handle.load().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        handle
    }

    #[tokio::test]
    async fn wrapped_replacements_and_unequal_widths_align_following_text() {
        let before = Rope::from("a long unchanged line that wraps differently\nshort\ntail\n");
        let after = Rope::from("a long unchanged line that wraps differently\na long changed line that wraps over several rows\ntail\n");
        let handle = settled_diff(&before, &after).await;
        let format = TextFormat {
            soft_wrap: true,
            viewport_width: 18,
            ..TextFormat::default()
        };
        let peer_format = TextFormat {
            viewport_width: 19,
            ..format.clone()
        };
        let mut reverse = handle.clone();
        reverse.invert();
        let tail_row = |diff: &DiffHandle, text: &Rope, format: &TextFormat, peer: &TextFormat| {
            let mut builder = VirtualRowPlanBuilder::new();
            builder.add_wrapped_diff_spacers(
                diff,
                text,
                format,
                peer,
                0..text.len_lines(),
                &TextAnnotations::default(),
                &TextAnnotations::default(),
            );
            let mut annotations = TextAnnotations::default();
            annotations
                .add_line_annotation(Box::new(VirtualRowLines::new(Rc::new(builder.build()))));
            let row =
                DocumentFormatter::new_at_prev_checkpoint(text.slice(..), format, &annotations, 0)
                    .find(|grapheme| grapheme.line_idx == 2)
                    .unwrap()
                    .visual_pos
                    .row;
            row
        };
        assert_eq!(
            tail_row(&reverse, &before, &peer_format, &format),
            tail_row(&handle, &after, &format, &peer_format),
        );
    }

    #[tokio::test]
    async fn wrapped_spacers_outside_the_viewport_keep_their_line_count() {
        let before = Rope::from("one\ntwo\nthree\nfour\n");
        let after = Rope::from("one\nfour\n");
        let handle = settled_diff(&before, &after).await;
        let format = TextFormat {
            soft_wrap: true,
            viewport_width: 40,
            ..TextFormat::default()
        };
        let mut builder = VirtualRowPlanBuilder::new();
        builder.add_wrapped_diff_spacers(
            &handle,
            &after,
            &format,
            &format,
            1..2,
            &TextAnnotations::default(),
            &TextAnnotations::default(),
        );
        assert_eq!(builder.build().rows_at(0), vec![VirtualRow::Spacer; 2]);
    }

    #[test]
    fn trailing_virtual_rows_are_scroll_positions() {
        for contents in ["last line", "last line\n", ""] {
            let text = helix_core::Rope::from(contents);
            let mut builder = VirtualRowPlanBuilder::new();
            builder.add_comment_rows(text.len_lines() - 1, vec![VirtualRow::Spacer; 40]);
            let mut annotations = helix_core::text_annotations::TextAnnotations::default();
            annotations
                .add_line_annotation(Box::new(VirtualRowLines::new(Rc::new(builder.build()))));
            for row in [1, 2, 20, 40, 41, 100] {
                assert_eq!(
                    helix_core::char_idx_at_visual_offset(
                        text.slice(..),
                        text.len_chars(),
                        row,
                        0,
                        &helix_core::doc_formatter::TextFormat::default(),
                        &annotations,
                    ),
                    (text.len_chars(), (row as usize).min(40)),
                    "{contents:?}, row {row}"
                );
            }
        }
    }

    #[tokio::test]
    async fn unwrapped_replacement_places_spacers_after_last_line_of_hunk() {
        let peer = Rope::from("p1\np2\np3\np4\ntail\n");
        let doc = Rope::from("d1\nd2\ntail\n");
        let handle = settled_diff(&peer, &doc).await;

        let mut builder = VirtualRowPlanBuilder::new();
        builder.add_diff_spacers(&handle, &doc);
        let plan = Rc::new(builder.build());

        assert!(plan.rows_at(0).is_empty());
        assert_eq!(plan.rows_at(1), vec![VirtualRow::Spacer; 2]);
        assert_eq!(plan.leading_spacers(), 0);
    }

    #[tokio::test]
    async fn top_of_file_insertion_reserves_leading_virtual_lines() {
        let peer = Rope::from("new1\nnew2\nnew3\norig1\norig2\n");
        let doc = Rope::from("orig1\norig2\n");
        let handle = settled_diff(&peer, &doc).await;

        let mut builder = VirtualRowPlanBuilder::new();
        builder.add_diff_spacers(&handle, &doc);
        let plan = Rc::new(builder.build());
        assert_eq!(plan.leading_spacers(), 3);
        assert!(plan.rows_at(0).is_empty());

        let format = TextFormat::default();
        let mut annotations = TextAnnotations::default();
        annotations.add_line_annotation(Box::new(VirtualRowLines::new(plan)));

        let orig1_row =
            DocumentFormatter::new_at_prev_checkpoint(doc.slice(..), &format, &annotations, 0)
                .find(|g| g.line_idx == 0)
                .unwrap()
                .visual_pos
                .row;
        let orig2_row =
            DocumentFormatter::new_at_prev_checkpoint(doc.slice(..), &format, &annotations, 0)
                .find(|g| g.line_idx == 1)
                .unwrap()
                .visual_pos
                .row;
        assert_eq!(orig1_row, 3);
        assert_eq!(orig2_row, 4);

        let mut anchor = 0;
        let mut v_off = 0;
        let mut trace = vec![(anchor, v_off)];
        for _ in 0..4 {
            (anchor, v_off) = helix_core::view_offset_at_visual_offset(
                doc.slice(..),
                anchor,
                v_off as isize + 1,
                &format,
                &annotations,
                true,
            );
            trace.push((anchor, v_off));
        }
        assert_eq!(trace, vec![(0, 0), (0, 1), (0, 2), (0, 3), (6, 0)]);
    }
}
