use helix_core::text_annotations::LineAnnotation;
use helix_core::{
    doc_formatter::{DocumentFormatter, TextFormat},
    text_annotations::TextAnnotations,
    Position, Rope,
};
use helix_vcs::DiffHandle;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};

pub type AlignmentPadding = Rc<RefCell<Vec<(usize, usize)>>>;

#[derive(Clone, Default)]
pub struct AlignmentHandles {
    pub padding: AlignmentPadding,
    pub leading: Rc<Cell<usize>>,
}

/// LineAnnotation that inserts virtual empty rows on the "short" side of a
/// side-by-side diff so the two panes stay visually aligned hunk-by-hunk.
pub struct DiffAlignment {
    diff_handle: DiffHandle,
    text: Rope,
    last_emitted_doc_line: Cell<Option<usize>>,
    padding_rows_by_doc_line: AlignmentPadding,
    leading_rows: Rc<Cell<usize>>,
    wrapping: Option<(TextFormat, TextFormat, usize)>,
}

impl DiffAlignment {
    pub fn new(diff_handle: DiffHandle, text: Rope) -> Self {
        Self {
            diff_handle,
            text,
            last_emitted_doc_line: Cell::new(None),
            padding_rows_by_doc_line: Rc::default(),
            leading_rows: Rc::default(),
            wrapping: None,
        }
    }

    pub fn padding_rows(&self) -> AlignmentPadding {
        self.padding_rows_by_doc_line.clone()
    }

    pub fn handles(&self) -> AlignmentHandles {
        AlignmentHandles {
            padding: self.padding_rows_by_doc_line.clone(),
            leading: self.leading_rows.clone(),
        }
    }

    pub fn with_wrapping(
        mut self,
        format: TextFormat,
        peer_format: TextFormat,
        height: usize,
    ) -> Self {
        if format.soft_wrap || peer_format.soft_wrap {
            self.wrapping = Some((format, peer_format, height));
        }
        self
    }
}

impl LineAnnotation for DiffAlignment {
    fn reset_pos(&mut self, char_idx: usize) -> usize {
        self.last_emitted_doc_line.set(None);
        let diff = self.diff_handle.load();
        let mut padding = BTreeMap::<usize, usize>::new();
        let mut leading = 0usize;
        let has_content = self.text.len_chars() > 0;

        if let Some((format, peer_format, height)) = &self.wrapping {
            let text = &self.text;
            // Only measure lines that can appear in this viewport. Counting
            // the whole file on every render makes wrapped large diffs slow.
            let first = text
                .char_to_line(char_idx.min(text.len_chars()))
                .saturating_sub(1);
            let end = first
                .saturating_add(*height)
                .saturating_add(3)
                .min(text.len_lines());
            let peer = diff.diff_base();
            for line in first..end {
                let mut peer_line = Some(line);
                for index in 0..diff.len() {
                    let hunk = diff.nth_hunk(index);
                    if line < hunk.after.start as usize {
                        break;
                    }
                    if line < hunk.after.end as usize {
                        let offset = line - hunk.after.start as usize;
                        peer_line = (offset < hunk.before.len() as usize)
                            .then_some(hunk.before.start as usize + offset);
                        break;
                    }
                    peer_line = Some(
                        line.saturating_add(hunk.before.end as usize)
                            .saturating_sub(hunk.after.end as usize),
                    );
                }
                if let Some(peer_line) = peer_line.filter(|&line| line < peer.len_lines()) {
                    let deficit = line_height(peer, peer_line, peer_format)
                        .saturating_sub(line_height(text, line, format));
                    if deficit > 0 {
                        *padding.entry(line).or_default() += deficit;
                    }
                }
            }
            for index in 0..diff.len() {
                let hunk = diff.nth_hunk(index);
                let missing = hunk.before.start as usize + hunk.after.len() as usize;
                if missing < hunk.before.end as usize {
                    if hunk.after.end == 0 && has_content {
                        if first == 0 {
                            leading += (missing..hunk.before.end as usize)
                                .map(|line| line_height(peer, line, peer_format))
                                .sum::<usize>();
                        }
                    } else {
                        let emit_after = (hunk.after.end as usize).saturating_sub(1);
                        if (first..end).contains(&emit_after) {
                            *padding.entry(emit_after).or_default() +=
                                (missing..hunk.before.end as usize)
                                    .map(|line| line_height(peer, line, peer_format))
                                    .sum::<usize>();
                        }
                    }
                }
            }
            self.leading_rows.set(leading);
            *self.padding_rows_by_doc_line.borrow_mut() = padding.into_iter().collect();
            return usize::MAX;
        }

        for i in 0..diff.len() {
            let hunk = diff.nth_hunk(i);
            let before_len = hunk.before.len() as usize;
            let after_len = hunk.after.len() as usize;
            if before_len <= after_len {
                continue;
            }
            let deficit = before_len - after_len;
            if hunk.after.end == 0 && has_content {
                leading += deficit;
            } else {
                let emit_after = (hunk.after.end as usize).saturating_sub(1);
                *padding.entry(emit_after).or_insert(0) += deficit;
            }
        }

        self.leading_rows.set(leading);
        *self.padding_rows_by_doc_line.borrow_mut() = padding.into_iter().collect();
        usize::MAX
    }

    fn leading_virtual_lines(&mut self, first_doc_line: usize) -> usize {
        if first_doc_line == 0 {
            self.leading_rows.get()
        } else {
            0
        }
    }

    fn insert_virtual_lines(
        &mut self,
        line_end_char_idx: usize,
        _line_end_visual_pos: Position,
        doc_line: usize,
    ) -> Position {
        // Under soft-wrap, `DocumentFormatter` calls `insert_virtual_lines` at
        // every wrapped visual row. Defer alignment spacers until the end of
        // the document line so spacers never split a single wrapped line.
        let next_line_start = self
            .text
            .line_to_char((doc_line + 1).min(self.text.len_lines()));
        if line_end_char_idx < next_line_start {
            return Position::default();
        }

        if self.last_emitted_doc_line.get() == Some(doc_line) {
            return Position::default();
        }

        let extra_rows = self
            .padding_rows_by_doc_line
            .borrow()
            .binary_search_by_key(&doc_line, |(line, _)| *line)
            .ok()
            .map(|idx| self.padding_rows_by_doc_line.borrow()[idx].1)
            .unwrap_or(0);

        if extra_rows > 0 {
            self.last_emitted_doc_line.set(Some(doc_line));
            Position::new(extra_rows, 0)
        } else {
            Position::default()
        }
    }
}

fn line_height(text: &Rope, line: usize, format: &TextFormat) -> usize {
    if !format.soft_wrap {
        return 1;
    }
    let annotations = TextAnnotations::default();
    DocumentFormatter::new_at_prev_checkpoint(
        text.slice(..),
        format,
        &annotations,
        text.line_to_char(line),
    )
    .take_while(|grapheme| grapheme.line_idx == line)
    .map(|grapheme| grapheme.visual_pos.row + 1)
    .max()
    .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn wrapped_replacements_and_unequal_widths_align_following_text() {
        let before = Rope::from("a long unchanged line that wraps differently\nshort\ntail\n");
        let after = Rope::from("a long unchanged line that wraps differently\na long changed line that wraps over several rows\ntail\n");
        let handle = DiffHandle::new(before.clone(), after.clone());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while handle.load().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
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
        let mut before_annotations = TextAnnotations::default();
        before_annotations.add_line_annotation(Box::new(
            DiffAlignment::new(reverse, before.clone()).with_wrapping(
                peer_format.clone(),
                format.clone(),
                100,
            ),
        ));
        let mut after_annotations = TextAnnotations::default();
        after_annotations.add_line_annotation(Box::new(
            DiffAlignment::new(handle, after.clone()).with_wrapping(
                format.clone(),
                peer_format.clone(),
                100,
            ),
        ));
        let before_row = DocumentFormatter::new_at_prev_checkpoint(
            before.slice(..),
            &peer_format,
            &before_annotations,
            0,
        )
        .find(|grapheme| grapheme.line_idx == 2)
        .unwrap()
        .visual_pos
        .row;
        let after_row = DocumentFormatter::new_at_prev_checkpoint(
            after.slice(..),
            &format,
            &after_annotations,
            0,
        )
        .find(|grapheme| grapheme.line_idx == 2)
        .unwrap()
        .visual_pos
        .row;
        assert_eq!(before_row, after_row);
    }

    #[tokio::test]
    async fn unwrapped_replacement_places_spacers_after_last_line_of_hunk() {
        // Peer has 4 lines in hunk (0..4), current doc has 2 lines (0..2), then shared tail (line 2).
        let peer = Rope::from("p1\np2\np3\np4\ntail\n");
        let doc = Rope::from("d1\nd2\ntail\n");
        let handle = DiffHandle::new(peer.clone(), doc.clone());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while handle.load().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let format = TextFormat::default();
        let mut annotations = TextAnnotations::default();
        annotations.add_line_annotation(Box::new(DiffAlignment::new(handle, doc.clone())));

        let rows: Vec<(usize, usize)> = [0usize, 1, 2]
            .into_iter()
            .map(|line| {
                let row = DocumentFormatter::new_at_prev_checkpoint(
                    doc.slice(..),
                    &format,
                    &annotations,
                    0,
                )
                .find(|g| g.line_idx == line)
                .unwrap()
                .visual_pos
                .row;
                (line, row)
            })
            .collect();

        // d1 on row 0, d2 on row 1 (not pushed apart!), 2 spacers on rows 2..4, tail on row 4.
        assert_eq!(rows, vec![(0, 0), (1, 1), (2, 4)]);
    }

    #[tokio::test]
    async fn top_of_file_insertion_reserves_leading_virtual_lines() {
        let peer = Rope::from("new1\nnew2\nnew3\norig1\norig2\n");
        let doc = Rope::from("orig1\norig2\n");
        let handle = DiffHandle::new(peer.clone(), doc.clone());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while handle.load().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let format = TextFormat::default();
        let mut annotations = TextAnnotations::default();
        let alignment = DiffAlignment::new(handle, doc.clone());
        let handles = alignment.handles();
        annotations.add_line_annotation(Box::new(alignment));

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

        assert_eq!(handles.leading.get(), 3);
        assert_eq!(orig1_row, 3);
        assert_eq!(orig2_row, 4);

        // Scrolling smoothly across leading virtual rows 0..=4 using view_offset_at_visual_offset.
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

    #[tokio::test]
    async fn soft_wrapped_line_defers_spacers_until_last_visual_row() {
        let peer = Rope::from(
            "this is a long wrapped line spanning rows\nshort 1\nshort 2\ntail\n",
        );
        let doc = Rope::from("this is a long wrapped line spanning rows\ntail\n");
        let handle = DiffHandle::new(peer.clone(), doc.clone());
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while handle.load().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let format = TextFormat {
            soft_wrap: true,
            viewport_width: 15,
            ..TextFormat::default()
        };
        let mut annotations = TextAnnotations::default();
        annotations.add_line_annotation(Box::new(
            DiffAlignment::new(handle, doc.clone()).with_wrapping(
                format.clone(),
                format.clone(),
                100,
            ),
        ));

        let mut line0_rows: Vec<usize> =
            DocumentFormatter::new_at_prev_checkpoint(doc.slice(..), &format, &annotations, 0)
                .filter(|g| g.line_idx == 0)
                .map(|g| g.visual_pos.row)
                .collect();
        line0_rows.dedup();
        // Line 0 wraps across consecutive visual rows without any gap between wrapped rows.
        assert!(line0_rows.len() >= 3);
        let expected_consecutive: Vec<usize> = (0..line0_rows.len()).collect();
        assert_eq!(line0_rows, expected_consecutive);

        // Spacers appear *after* the last wrapped visual row of line 0, before tail (line 1).
        let tail_row =
            DocumentFormatter::new_at_prev_checkpoint(doc.slice(..), &format, &annotations, 0)
                .find(|g| g.line_idx == 1)
                .unwrap()
                .visual_pos
                .row;
        assert_eq!(tail_row, line0_rows.len() + 2);
    }
}
