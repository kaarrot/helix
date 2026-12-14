use std::path::{Path, PathBuf};

use helix_view::editor::Action;
use helix_view::review::{ReviewAnchor, ReviewRev, Role, ThreadId};
use helix_view::{Document, DocumentId, Editor, ViewId};

use crate::commands::Context;

/// The file, and the revision of it, the focused view comments on.
fn identity_in(editor: &Editor) -> Option<(std::path::PathBuf, ReviewRev)> {
    let (view, doc) = current_ref!(editor);
    view.review_identity(doc, &editor.diff.views)
}

fn identity(cx: &mut Context) -> Option<(std::path::PathBuf, ReviewRev)> {
    identity_in(cx.editor)
}

/// Threads anchored in the focused document, as `(line, id)`, sorted by line.
fn threads_in_view(cx: &mut Context) -> Vec<(usize, ThreadId)> {
    // Hidden means hidden for the keys too: `c`, `d` and the motion stops all
    // fall back to what they normally do, so a box you cannot see cannot be
    // replied to or deleted by mistake.
    if cx.editor.diff.reviews.hidden {
        return Vec::new();
    }
    let Some((file, rev)) = identity(cx) else {
        return Vec::new();
    };
    let (view, doc) = current_ref!(cx.editor);
    let _ = view;
    let text = doc.text();
    let mut threads: Vec<_> = cx
        .editor
        .diff
        .reviews
        .for_snapshot(&file, &rev)
        .map(|thread| (thread.line_in(&doc.review_anchors, text), thread.id))
        .collect();
    threads.sort_unstable();
    threads
}

fn cursor_line(cx: &mut Context) -> usize {
    let (view, doc) = current_ref!(cx.editor);
    let text = doc.text().slice(..);
    doc.selection(view.id).primary().cursor_line(text)
}

/// Threads anchored on the cursor's line, in the order their boxes are drawn.
///
/// Usually one, but an edit can collapse two threads onto the same line: an
/// orphaned thread sits at the point its text was deleted from.
fn threads_at_cursor(cx: &mut Context) -> Vec<ThreadId> {
    let line = cursor_line(cx);
    threads_in_view(cx)
        .into_iter()
        .filter_map(|(thread_line, id)| (thread_line == line).then_some(id))
        .collect()
}

/// The thread the keys on the cursor's line act on, if any.
///
/// The focused box wins when it is on this line. Taking the first thread
/// instead would send a reply typed under one box to the conversation of the
/// box above it.
fn thread_at_cursor(cx: &mut Context) -> Option<ThreadId> {
    let on_line = threads_at_cursor(cx);
    cx.editor
        .diff
        .reviews
        .focused
        .filter(|id| on_line.contains(id))
        .or_else(|| on_line.first().copied())
}

/// Comment on the current line, or reply to the thread already there.
///
/// Replying is the same key as commenting because it is the same intent from
/// the reader's side: say something about this line. A thread already on the
/// line makes it a reply, which is what turns a question and an answer into a
/// conversation.
///
/// An unsent draft is the comment still being written. `Ctrl-S` only closes
/// the box, so the same key opens that draft again with the text in place.
/// A reply looked at from an older entry still starts blank: continuing from
/// there discards the draft along with everything after that entry. Nothing is
/// discarded until the reply is saved, so `Esc` leaves the thread as it was.
pub fn review_add(cx: &mut Context) {
    // Before any thread id is taken: a checkout since the last look means the
    // conversation on screen is another branch's.
    cx.editor.follow_review_branch();
    // Claim the conversation first, when this comment is kept in it. Claiming
    // can swap the threads on screen for another conversation's, and an id
    // taken before that would name a thread that is gone. A comment that lasts
    // for the session claims nothing.
    let keeps = identity(cx).is_some_and(|(file, rev)| cx.editor.review_keeps(&file, &rev));
    let session = if keeps {
        cx.editor
            .review_session()
            .map(|session| session.name.clone())
    } else {
        None
    };

    // Asking to comment is asking to see them.
    cx.editor.diff.reviews.hidden = false;
    let existing = thread_at_cursor(cx);

    if let Some(id) = existing {
        // Replying while looking at an older entry continues from there: the
        // replies after it are dropped, because the point of going back is to
        // take the conversation a different way. Only once the reply is saved,
        // though. Dropping them as the box opens would lose them to an `Esc`.
        let rewind = if is_focused(cx) {
            cx.editor.diff.reviews.get(id).and_then(|thread| {
                let index = thread.view_index();
                (index + 1 < thread.entry_count()).then_some(index)
            })
        } else {
            None
        };

        // A rewind throws the draft away with the rest, so it is not one this
        // reply continues.
        let had_draft = rewind.is_none()
            && cx
                .editor
                .diff
                .reviews
                .get(id)
                .is_some_and(|thread| thread.is_pending());

        let Some(anchor) = ({
            let (view, doc) = current_ref!(cx.editor);
            let _ = view;
            cx.editor.diff.reviews.get(id).map(|thread| {
                let line = thread.line_in(&doc.review_anchors, doc.text()) as u32;
                (thread.file.clone(), thread.rev.clone(), line)
            })
        }) else {
            return;
        };

        // So Ctrl-left/right still walk this thread while the box is open,
        // without first having to stop on it with j/k.
        cx.editor.diff.reviews.focused = Some(id);

        // The draft is what the box should show, caret at the end, ready to
        // continue. Not when rewinding: saving would discard it.
        let (initial, label, agent_session) = match cx.editor.diff.reviews.get(id) {
            Some(thread) => (
                if rewind.is_some() {
                    String::new()
                } else {
                    thread.draft.clone().unwrap_or_default()
                },
                match (thread.messages.is_empty(), thread.temporary) {
                    (true, false) => "comment: ",
                    (true, true) => TEMPORARY_COMMENT,
                    (false, false) => "reply: ",
                    (false, true) => "reply (this session only): ",
                },
                thread.agent_session.clone(),
            ),
            None => return,
        };

        prompt_at_cursor(
            cx,
            label,
            agent_session,
            anchor,
            &initial,
            move |cx, input, send_now| {
                if input.trim().is_empty() {
                    return;
                }
                let discarded =
                    rewind.map_or(0, |index| cx.editor.diff.reviews.rewind_to(id, index));
                cx.editor
                    .diff
                    .reviews
                    .set_draft(id, input.trim().to_string());
                let pending = cx.editor.diff.reviews.pending_count();
                crate::review_agent::schedule_save();
                let drafted = if discarded > 0 {
                    // Say what was thrown away. This is the only place the
                    // store discards text, so it should never be silent.
                    format!(
                        "Reply drafted, {discarded} later entries discarded ({pending} pending)"
                    )
                } else if had_draft {
                    format!("Draft updated ({pending} pending)")
                } else {
                    format!("Reply drafted ({pending} pending)")
                };
                cx.editor.set_status(drafted);
                if send_now {
                    send_now_from_box(cx, id);
                }
            },
        );
        return;
    }

    let Some((file, rev)) = identity(cx) else {
        cx.editor
            .set_error("Cannot comment here: this buffer has no file path");
        return;
    };
    let line = cursor_line(cx);

    prompt_at_cursor(
        cx,
        if keeps {
            "comment: "
        } else {
            TEMPORARY_COMMENT
        },
        None,
        (file.clone(), rev.clone(), line as u32),
        "",
        move |cx, input, send_now| {
            if input.trim().is_empty() {
                return;
            }
            let id = cx.editor.diff.reviews.draft(
                file.clone(),
                rev.clone(),
                line as u32,
                input.trim().to_string(),
            );
            if let Some(thread) = cx.editor.diff.reviews.get_mut(id) {
                thread.temporary = !keeps;
            }
            // Anchor it in the open document so it tracks edits from here on.
            let doc = doc_mut!(cx.editor);
            let anchor = ReviewAnchor::for_line(id, doc.text(), line);
            doc.review_anchors.push(anchor);

            let pending = cx.editor.diff.reviews.pending_count();
            crate::review_agent::schedule_save();
            cx.editor.set_status(match session.clone() {
                Some(name) => format!("Comment drafted ({pending} pending) · {name}"),
                None => format!("Comment drafted ({pending} pending) · for this session only"),
            });
            if send_now {
                send_now_from_box(cx, id);
            }
        },
    );
}

/// The comment box's title for a comment that is not saved: one on a commit,
/// on a file outside the project, or while no conversation is shown.
const TEMPORARY_COMMENT: &str = "comment (this session only): ";

/// How `Ctrl-S` / `Ctrl-Shift-S` should finish the comment box.
///
/// `Some(false)` saves a draft. `Some(true)` saves and sends. Both must be
/// recognised here: if the box ignores the key it falls through to normal mode,
/// which tries to send a draft that does not exist yet.
///
/// Helix stores `C-S-s` as Control+'S' (shift stripped, letter uppercased).
/// Live terminals may still report Control+Shift+'s' or Control+Shift+'S'.
/// Control+'s' with no shift, and the ASCII DC3 that some Windows consoles
/// send for Ctrl-S, mean save only.
fn comment_box_ctrl_s(key: helix_view::input::KeyEvent) -> Option<bool> {
    use helix_view::input::{KeyCode, KeyModifiers};
    if !key.modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    match key.code {
        KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::SHIFT) => Some(true),
        KeyCode::Char('S') => Some(true),
        KeyCode::Char('s') | KeyCode::Char('\u{13}') => Some(false),
        _ => None,
    }
}

/// A small multi-line editor for composing a comment.
///
/// `Prompt` cannot be reused here: it is a single-line control built for the
/// status bar, and a review comment is prose that wants to break lines. Enter
/// therefore inserts a newline. `Ctrl-S` saves a draft; `Ctrl-Shift-S` saves
/// and sends. Alt-Enter is not used: on Windows it toggles fullscreen.
struct CommentInput {
    label: String,
    /// The thread's agent conversation, shown at the right of the title row so
    /// it can be resumed in the agent itself. `None` for a new comment.
    session: Option<String>,
    lines: Vec<String>,
    row: usize,
    /// Char index within the current line.
    col: usize,
    /// Called with the text and whether to send it straight away.
    on_submit: Box<dyn FnMut(&mut crate::compositor::Context, &str, bool)>,
    /// Where it was last drawn, so the cursor can be placed in it.
    area: helix_view::graphics::Rect,
}

impl CommentInput {
    fn new(
        label: String,
        session: Option<String>,
        initial: &str,
        on_submit: impl FnMut(&mut crate::compositor::Context, &str, bool) + 'static,
    ) -> Self {
        // `split` keeps a trailing empty line, so a draft that ended on Enter
        // reopens with the caret on that new line rather than glued to the
        // previous one. `lines()` would drop it.
        let mut lines: Vec<String> = initial.split('\n').map(str::to_string).collect();
        if lines.is_empty() {
            lines.push(String::new());
        }
        let row = lines.len() - 1;
        let col = lines[row].chars().count();
        Self {
            label,
            session,
            lines,
            row,
            col,
            on_submit: Box::new(on_submit),
            area: helix_view::graphics::Rect::default(),
        }
    }

    fn text(&self) -> String {
        self.lines.join("\n")
    }

    fn cursor_position(&self) -> Option<helix_core::Position> {
        if self.area.width == 0 || self.area.height == 0 {
            return None;
        }
        let body_width = self.area.width.saturating_sub(1) as usize;
        let (vis_row, display_col) = self.cursor_visual_pos(body_width);
        let screen_row = vis_row.saturating_sub(self.visual_scroll(vis_row));
        Some(helix_core::Position::new(
            (self.area.y as usize + 1 + screen_row).min(self.area.bottom() as usize - 1),
            (self.area.x as usize + 1 + display_col).min(self.area.right() as usize - 1),
        ))
    }

    fn body_width(&self, editor: &Editor) -> usize {
        if self.area.width > 0 {
            self.area.width.saturating_sub(1) as usize
        } else {
            let (view, doc) = current_ref!(editor);
            view.inner_area(doc).width.saturating_sub(1) as usize
        }
    }

    fn sync_composing_rows_count(editor: &mut Editor, visual_rows: usize) {
        if let Some(composing) = editor.diff.reviews.composing.as_mut() {
            composing.rows = visual_rows + 1;
        }
    }

    fn sync_composing_rows(&self, editor: &mut Editor) {
        if editor.diff.reviews.composing.is_some() {
            let rows = self.wrapped_rows(self.body_width(editor)).len();
            Self::sync_composing_rows_count(editor, rows);
        }
    }

    fn paste(&mut self, data: &str) {
        for (i, line) in data.split('\n').enumerate() {
            if i > 0 {
                self.newline();
            }
            for c in line.chars().filter(|c| *c != '\r') {
                self.insert(c);
            }
        }
    }

    fn visual_scroll(&self, vis_row: usize) -> usize {
        let visible_rows = self.area.height.saturating_sub(1) as usize;
        if visible_rows == 0 {
            return 0;
        }
        vis_row.saturating_sub(visible_rows - 1)
    }

    fn wrapped_row_count(text: &str, body_width: usize) -> usize {
        text.split('\n')
            .enumerate()
            .map(|(i, line)| Self::wrap_line(i, line, body_width).len())
            .sum()
    }

    fn wrap_line(line_idx: usize, line: &str, max_width: usize) -> Vec<WrappedSegment> {
        use helix_core::unicode::width::UnicodeWidthChar;

        let max_width = max_width.max(1);
        if line.is_empty() {
            return vec![WrappedSegment {
                line: line_idx,
                char_start: 0,
                char_end: 0,
                byte_start: 0,
                byte_end: 0,
            }];
        }

        let mut chars = Vec::new();
        let mut bytes = Vec::new();
        for (byte_idx, ch) in line.char_indices() {
            chars.push(ch);
            bytes.push(byte_idx);
        }
        bytes.push(line.len());

        let mut segments = Vec::new();
        let mut start = 0usize;
        let mut cur_width = 0usize;
        let mut last_break: Option<usize> = None;
        let mut i = 0usize;

        while i < chars.len() {
            let w = UnicodeWidthChar::width(chars[i]).unwrap_or(0);
            if w > 0 && cur_width + w > max_width && i > start {
                let end = match last_break {
                    Some(b) if b > start => b,
                    _ => i,
                };
                segments.push(WrappedSegment {
                    line: line_idx,
                    char_start: start,
                    char_end: end,
                    byte_start: bytes[start],
                    byte_end: bytes[end],
                });
                start = end;
                cur_width = 0;
                last_break = None;
                i = start;
                continue;
            }
            cur_width += w;
            if chars[i].is_whitespace() {
                last_break = Some(i + 1);
            }
            i += 1;
        }

        segments.push(WrappedSegment {
            line: line_idx,
            char_start: start,
            char_end: chars.len(),
            byte_start: bytes[start],
            byte_end: bytes[chars.len()],
        });
        segments
    }

    fn wrapped_rows(&self, body_width: usize) -> Vec<WrappedSegment> {
        let mut segments = Vec::new();
        for (line_idx, line) in self.lines.iter().enumerate() {
            segments.extend(Self::wrap_line(line_idx, line, body_width));
        }
        segments
    }

    fn cursor_visual_pos(&self, body_width: usize) -> (usize, usize) {
        use helix_core::unicode::width::UnicodeWidthStr;

        let segments = self.wrapped_rows(body_width);
        for (vis_row, seg) in segments.iter().enumerate() {
            if seg.line != self.row {
                continue;
            }
            let is_last_in_line = segments
                .get(vis_row + 1)
                .is_none_or(|next| next.line != self.row);
            if self.col < seg.char_end || (is_last_in_line && self.col <= seg.char_end) {
                let prefix: String = self.lines[self.row]
                    .chars()
                    .skip(seg.char_start)
                    .take(self.col.saturating_sub(seg.char_start))
                    .collect();
                return (vis_row, prefix.width());
            }
        }
        (0, 0)
    }

    fn move_vertical(&mut self, delta: isize, body_width: usize) {
        use helix_core::unicode::width::UnicodeWidthChar;

        let segments = self.wrapped_rows(body_width);
        let (vis_row, target_width) = self.cursor_visual_pos(body_width);
        let Some(next_vis_row) = vis_row.checked_add_signed(delta) else {
            return;
        };
        let Some(seg) = segments.get(next_vis_row) else {
            return;
        };
        let is_last_in_line = segments
            .get(next_vis_row + 1)
            .is_none_or(|next| next.line != seg.line);
        let max_col = if is_last_in_line {
            seg.char_end
        } else {
            seg.char_end.saturating_sub(1).max(seg.char_start)
        };

        let mut cur_width = 0usize;
        let mut col = seg.char_start;
        for ch in self.lines[seg.line]
            .chars()
            .skip(seg.char_start)
            .take(max_col - seg.char_start)
        {
            let w = UnicodeWidthChar::width(ch).unwrap_or(0);
            if cur_width + w > target_width {
                break;
            }
            cur_width += w;
            col += 1;
        }
        self.row = seg.line;
        self.col = col;
    }

    fn insert(&mut self, c: char) {
        let line = &mut self.lines[self.row];
        let at = line
            .char_indices()
            .nth(self.col)
            .map_or(line.len(), |(index, _)| index);
        line.insert(at, c);
        self.col += 1;
    }

    fn newline(&mut self) {
        let line = &mut self.lines[self.row];
        let at = line
            .char_indices()
            .nth(self.col)
            .map_or(line.len(), |(index, _)| index);
        let rest = line.split_off(at);
        self.lines.insert(self.row + 1, rest);
        self.row += 1;
        self.col = 0;
    }

    fn backspace(&mut self) {
        if self.col > 0 {
            let line = &mut self.lines[self.row];
            let at = line
                .char_indices()
                .nth(self.col - 1)
                .map(|(index, _)| index);
            if let Some(at) = at {
                line.remove(at);
                self.col -= 1;
            }
        } else if self.row > 0 {
            // Joining onto the previous line keeps the cursor where the join
            // happened, which is where the eye already is.
            let line = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.lines[self.row].chars().count();
            self.lines[self.row].push_str(&line);
        }
    }

    /// Deletes back over any whitespace, then over one run of either word
    /// characters or punctuation, the way readline's Alt-Backspace does. At the
    /// start of a line it joins onto the previous one, like `backspace`.
    fn delete_word_backward(&mut self) {
        if self.col == 0 {
            self.backspace();
            return;
        }
        let line = &mut self.lines[self.row];
        let chars: Vec<char> = line.chars().collect();
        let mut start = self.col;
        while start > 0 && chars[start - 1].is_whitespace() {
            start -= 1;
        }
        if start > 0 {
            let is_word = |c: char| helix_core::chars::char_is_word(c);
            let word = is_word(chars[start - 1]);
            while start > 0
                && !chars[start - 1].is_whitespace()
                && is_word(chars[start - 1]) == word
            {
                start -= 1;
            }
        }
        let byte = |col: usize| line.char_indices().nth(col).map_or(line.len(), |(i, _)| i);
        let range = byte(start)..byte(self.col);
        line.replace_range(range, "");
        self.col = start;
    }

    fn delete(&mut self) {
        let len = self.lines[self.row].chars().count();
        if self.col < len {
            let line = &mut self.lines[self.row];
            let at = line
                .char_indices()
                .nth(self.col)
                .map(|(index, _)| index);
            if let Some(at) = at {
                line.remove(at);
            }
        } else if self.row + 1 < self.lines.len() {
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next);
        }
    }

    /// Deletes forward over any whitespace, then over one run of either word
    /// characters or punctuation, mirroring `delete_word_backward`. At the
    /// end of a line it joins the next line onto the current one, like `delete`.
    fn delete_word_forward(&mut self) {
        let line = &mut self.lines[self.row];
        let chars: Vec<char> = line.chars().collect();
        if self.col >= chars.len() {
            self.delete();
            return;
        }
        let mut end = self.col;
        while end < chars.len() && chars[end].is_whitespace() {
            end += 1;
        }
        if end < chars.len() {
            let is_word = |c: char| helix_core::chars::char_is_word(c);
            let word = is_word(chars[end]);
            while end < chars.len()
                && !chars[end].is_whitespace()
                && is_word(chars[end]) == word
            {
                end += 1;
            }
        }
        let byte = |col: usize| line.char_indices().nth(col).map_or(line.len(), |(i, _)| i);
        let range = byte(self.col)..byte(end);
        line.replace_range(range, "");
    }
}

struct WrappedSegment {
    line: usize,
    char_start: usize,
    char_end: usize,
    byte_start: usize,
    byte_end: usize,
}

impl crate::compositor::Component for CommentInput {
    fn render(
        &mut self,
        viewport: helix_view::graphics::Rect,
        surface: &mut tui::buffer::Buffer,
        cx: &mut crate::compositor::Context,
    ) {
        let area = self.area(viewport, cx.editor);
        self.area = area;

        let theme = &cx.editor.theme;
        // Deliberately not `ui.popup`: themes commonly set it to something a
        // shade from the editor background, which leaves the box invisible --
        // you cannot tell you are typing into anything. A derived surface steps
        // far enough from the background to read as a box on any theme, and
        // `ui.review.input` overrides it for themes that would rather choose.
        let surface_style = theme
            .try_get("ui.review.input")
            .filter(|style| style.bg.is_some())
            .unwrap_or_else(|| crate::ui::diff::blended_surface(theme, 34, false));
        let hint = surface_style.patch(theme.get("ui.text.inactive"));
        let text = surface_style;

        // Paint every row explicitly rather than relying on a clear: the box has
        // to be opaque over the code it covers.
        let blank = " ".repeat(area.width as usize);
        for row in 0..area.height {
            surface.set_stringn(
                area.x,
                area.y + row,
                &blank,
                area.width as usize,
                surface_style,
            );
        }

        // The same left rail the comment rows use, so the box reads as the
        // thing it is about to become rather than as a different kind of object.
        let body_width = area.width.saturating_sub(1) as usize;
        for row in 0..area.height {
            surface.set_stringn(
                area.x,
                area.y + row,
                helix_view::review::MARKER,
                1,
                surface_style,
            );
        }

        // Rule out to the edge, the same way a thread's header does, so the
        // box has a visible top rather than trailing off into the buffer.
        let header = helix_view::review::rule_with_tail(
            self.label.clone(),
            &[self.session.as_deref()],
            body_width,
        );
        surface.set_stringn(area.x + 1, area.y, &header, body_width, hint);
        let segments = self.wrapped_rows(body_width);
        Self::sync_composing_rows_count(cx.editor, segments.len());
        let (vis_row, _) = self.cursor_visual_pos(body_width);
        let scroll = self.visual_scroll(vis_row);
        for (row, seg) in segments.iter().skip(scroll).enumerate() {
            let y = area.y + 1 + row as u16;
            if y >= area.y + area.height {
                break;
            }
            let slice = &self.lines[seg.line][seg.byte_start..seg.byte_end];
            surface.set_stringn(area.x + 1, y, slice, body_width, text);
        }
    }

    fn handle_event(
        &mut self,
        event: &crate::compositor::Event,
        cx: &mut crate::compositor::Context,
    ) -> crate::compositor::EventResult {
        use crate::compositor::EventResult;
        use helix_view::input::{KeyCode, KeyModifiers};

        // Paste has to be handled here. Ignoring it does not mean "nothing
        // happens": the event falls through to the editor and the text lands in
        // the document being reviewed instead of in the box.
        if let crate::compositor::Event::Paste(data) = event {
            self.paste(data);
            self.sync_composing_rows(cx.editor);
            return EventResult::Consumed(None);
        }

        let crate::compositor::Event::Key(key) = event else {
            // Anything else is swallowed rather than passed on, for the same
            // reason: while the box is open, keystrokes belong to it.
            return EventResult::Consumed(None);
        };

        let close = || {
            EventResult::Consumed(Some(Box::new(
                |compositor: &mut crate::compositor::Compositor,
                 cx: &mut crate::compositor::Context| {
                    compositor.pop();
                    // Give the space back, or the thread would stay hidden
                    // behind a box that is no longer there.
                    cx.editor.diff.reviews.composing = None;
                    // Replying sets focused so Ctrl-left/right walk while the
                    // box is open. Once it is gone the cursor is only on the
                    // line again: `j` must be able to stop on the box, and
                    // `d` must not delete an entry as if it already had.
                    cx.editor.diff.reviews.focused = None;
                },
            ) as crate::compositor::Callback))
        };

        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => return close(),
            _ => {
                if let Some(send_now) = comment_box_ctrl_s(*key) {
                    let text = self.text();
                    let mut on_submit =
                        std::mem::replace(&mut self.on_submit, Box::new(|_, _, _| {}));
                    on_submit(cx, &text, send_now);
                    return close();
                }
            }
        }

        match (key.code, key.modifiers) {
            (KeyCode::Enter, _) => self.newline(),
            // The same bindings `Prompt` uses. Terminals disagree on what
            // Ctrl-Backspace sends, so all three are taken.
            (KeyCode::Backspace, m) if m.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                self.delete_word_backward()
            }
            (KeyCode::Char('w'), KeyModifiers::CONTROL) => self.delete_word_backward(),
            (KeyCode::Backspace, _) => self.backspace(),
            (KeyCode::Delete, m) if m.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                self.delete_word_forward()
            }
            (KeyCode::Delete, _) => self.delete(),
            (KeyCode::Char(c), m) if !m.contains(KeyModifiers::CONTROL) => self.insert(c),
            // Bare arrows move the caret in the box. Ctrl-arrows belong to the
            // thread (previous/next entry, scroll) and must not be swallowed
            // here, or they cannot reach the keymap.
            (KeyCode::Left, m) if !m.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                self.col = self.col.saturating_sub(1)
            }
            (KeyCode::Right, m) if !m.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                self.col = (self.col + 1).min(self.lines[self.row].chars().count())
            }
            (KeyCode::Up, m) if !m.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                let body_width = self.body_width(cx.editor);
                self.move_vertical(-1, body_width);
            }
            (KeyCode::Down, m) if !m.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                let body_width = self.body_width(cx.editor);
                self.move_vertical(1, body_width);
            }
            (KeyCode::Home, _) => self.col = 0,
            (KeyCode::End, _) => self.col = self.lines[self.row].chars().count(),
            (KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down, m)
                if m == KeyModifiers::CONTROL =>
            {
                return EventResult::Ignored(None)
            }
            _ => return EventResult::Consumed(None),
        }

        // The box grows as it is written, so the space held for it has to grow
        // too, or the code below would sit under the last line typed.
        self.sync_composing_rows(cx.editor);

        EventResult::Consumed(None)
    }

    fn cursor(
        &self,
        _area: helix_view::graphics::Rect,
        _editor: &helix_view::Editor,
    ) -> (
        Option<helix_core::Position>,
        helix_view::graphics::CursorKind,
    ) {
        // Against where it was actually drawn, not the viewport it was offered.
        (
            self.cursor_position(),
            helix_view::graphics::CursorKind::Block,
        )
    }
}

impl CommentInput {
    /// Sit directly under the line being commented on, spanning the same width
    /// as the comment box it will become, so writing and reading a comment
    /// happen in the same place and the same shape.
    fn area(
        &self,
        viewport: helix_view::graphics::Rect,
        editor: &helix_view::Editor,
    ) -> helix_view::graphics::Rect {
        let (view, doc) = current_ref!(editor);
        let viewport = view.inner_area(doc).intersection(viewport);
        let body_width = viewport.width.saturating_sub(1) as usize;
        let visual_rows = self.wrapped_rows(body_width).len();
        let height = visual_rows.saturating_add(1).min(viewport.height as usize) as u16;
        let cursor_row = editor
            .cursor()
            .0
            .map_or(viewport.y, |position| position.row as u16);

        // Below the line when there is room, above it when there is not, so the
        // box never falls off the bottom of the screen.
        let below = cursor_row.saturating_add(1);
        let y = if below + height <= viewport.bottom() {
            below
        } else {
            cursor_row.saturating_sub(height).max(viewport.y)
        };

        helix_view::graphics::Rect::new(viewport.x, y, viewport.width, height)
    }
}

/// Send the comment just drafted in the box. Other unsent drafts stay pending:
/// `Space-m-R S` is the send-all path, same as after `Ctrl-S` in normal mode.
fn send_now_from_box(cx: &mut crate::compositor::Context, id: ThreadId) {
    let outcome = send_pending_ids(cx.editor, Some(id));
    report_send(cx.editor, outcome);
}

/// Put the input where the comment will appear, rather than on the status line
/// at the bottom of the screen.
///
/// The comment row itself cannot be typed into: virtual rows are painted by a
/// decoration and are not part of the document, so no cursor can go there. A
/// popup anchored under the line is the closest thing that is actually
/// editable, and it lands in the same place the comment will.
///
/// `initial` is the unsent draft being continued, or empty for a new comment.
fn prompt_at_cursor(
    cx: &mut Context,
    label: &'static str,
    agent_session: Option<String>,
    anchor: (std::path::PathBuf, ReviewRev, u32),
    initial: &str,
    callback: impl FnMut(&mut crate::compositor::Context, &str, bool) + 'static,
) {
    // Replacing a tall reply with its input removes its virtual rows. Bring
    // the code anchor into view before that layout change, so the old offset
    // cannot become an unrelated position far down the buffer.
    let scrolloff = cx.editor.config().scrolloff;
    let (view, doc) = current!(cx.editor);
    view.ensure_cursor_in_view(doc, scrolloff);

    // Hold room for the box being typed into, in place of the thread that lives
    // there. A one-line reply should not leave a tall answer underneath it.
    // A resumed draft may already be several lines, so reserve that up front
    // rather than after the first keystroke.
    let (file, rev, line) = anchor;
    let body_width = view.inner_area(doc).width.saturating_sub(1) as usize;
    let body_lines = if initial.is_empty() {
        1
    } else {
        CommentInput::wrapped_row_count(initial, body_width)
    };
    cx.editor.diff.reviews.composing = Some(helix_view::review::Composing {
        file,
        rev,
        line,
        rows: body_lines + 1,
        peek: false,
    });

    let input = CommentInput::new(
        format!("{label}  (ret: newline · ctrl-s: save · ctrl-shift-s: send · esc: cancel)"),
        agent_session,
        initial,
        callback,
    );

    cx.push_layer(Box::new(input));
}

/// How many lines either side of the anchor to quote.
const CONTEXT_LINES: usize = 6;

/// Compose what actually goes to the agent.
///
/// The user's comment stays short and pointed because Helix supplies the
/// context: with the file, the line and its surroundings attached, the agent
/// has no need to go looking, and no API for doing so is required.
fn compose_prompt(
    editor: &Editor,
    thread_id: ThreadId,
    comment: &str,
    had_session: bool,
) -> String {
    // Take the file from the *thread*, not from whatever happens to be focused.
    // A batch send flushes drafts across several files, and quoting the focused
    // buffer for all of them would attach every comment to the wrong place.
    let Some(thread) = editor.diff.reviews.get(thread_id) else {
        return comment.to_string();
    };
    let file = thread.file.clone();
    let rev = thread.rev.clone();
    let stored_line = thread.line as usize;
    // The draft has already become a message. A follow-up is a later turn in
    // the conversation this thread already started. Messages left over from
    // before that conversation existed are not one: the agent has not seen them.
    let is_followup = had_session && thread.messages.len() > 1;
    let earlier = earlier_transcript(thread, had_session);
    let rev_label = match &rev {
        ReviewRev::Commit(commit) => format!("commit {commit}"),
        ReviewRev::Worktree => "working tree".to_string(),
    };

    let (line, quoted) = quote_thread(editor, thread_id, &file, &rev, stored_line);

    let rewound = editor
        .diff
        .reviews
        .get(thread_id)
        .is_some_and(|thread| thread.rewound);

    if is_followup {
        // This thread's conversation still holds the replies that were dropped,
        // so it has to be told or it will answer as though they still stood.
        let rewind_note = if rewound {
            "The reviewer has removed part of this thread since your last reply; \
             some of what was said no longer stands, so do not rely on it.\n\n"
        } else {
            ""
        };
        // No need to resend the quoted context: this thread's conversation
        // already has it. Only the line is worth repeating, since edits may
        // have moved it since the last turn.
        return format!(
            "A follow-up on the review comment at {}:{} (revision: {rev_label}).\n\n\
             {rewind_note}\
             follow-up: {comment}\n\n\
             Answer it.",
            file.display(),
            line + 1
        );
    }

    let range = match &editor.diff.range {
        Some(range) => format!("diff range: {range:?}\n"),
        // Said explicitly rather than omitted, so the agent does not assume a
        // diff it cannot see.
        None => "no diff range is set; this is the working tree\n".to_string(),
    };

    let outside = if in_project(editor, &file) {
        ""
    } else {
        "This file is outside the project you are working in, and is here for \
         reference: do not change it unless the comment asks you to.\n"
    };

    format!(
        "A review comment was left in the editor.\n\n\
         file: {}\n\
         revision: {rev_label}\n\
         line: {}\n\
         {range}\
         {outside}\n\
         ```\n{quoted}```\n\n\
         {earlier}\
         comment: {comment}\n\n\
         Answer the comment.",
        file.display(),
        line + 1
    )
}

/// Whether `file` is in the project the agent runs in.
fn in_project(editor: &Editor, file: &Path) -> bool {
    editor
        .diff
        .project
        .clone()
        .flatten()
        .is_some_and(|project| editor.diff_providers.get_workdir(file) == Some(project))
}

/// Messages already on a thread whose agent conversation is only just starting.
///
/// A comment saved before each thread had its own conversation still has that
/// history in the editor. The new conversation has not seen it, and a follow-up
/// prompt would assume that it had.
fn earlier_transcript(thread: &helix_view::review::Thread, had_session: bool) -> String {
    if had_session || thread.messages.len() <= 1 {
        return String::new();
    }
    let mut out = String::from(
        "Earlier messages from this thread, which this conversation has not seen yet:\n\n",
    );
    for message in &thread.messages[..thread.messages.len() - 1] {
        let who = match message.role {
            Role::User => "reviewer",
            Role::Agent => "agent",
        };
        out.push_str(who);
        out.push_str(": ");
        out.push_str(&message.text);
        out.push_str("\n\n");
    }
    out
}

/// Quote the revision the thread is about, not whichever buffer happens to be
/// the working tree. A comment on a commit is about that commit's text.
fn quote_thread(
    editor: &Editor,
    thread_id: ThreadId,
    file: &Path,
    rev: &ReviewRev,
    stored_line: usize,
) -> (usize, String) {
    if let Some(doc) = document_for_snapshot(editor, file, rev) {
        let text = doc.text();
        let line = doc
            .review_anchors
            .iter()
            .find(|anchor| anchor.thread == thread_id)
            .map_or(stored_line, |anchor| anchor.line(text));
        return (line, quote_rope(text, line));
    }
    let contents = match rev {
        ReviewRev::Commit(commit) => commit_text(file, commit),
        ReviewRev::Worktree => std::fs::read_to_string(file).ok(),
    };
    (
        stored_line,
        contents.map_or_else(String::new, |contents| quote_str(&contents, stored_line)),
    )
}

/// `file` as `commit` has it, for a thread whose snapshot is not open.
fn commit_text(file: &Path, commit: &str) -> Option<String> {
    #[cfg(feature = "git")]
    {
        helix_vcs::git::get_diff_base_from_ref(file, commit)
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }
    #[cfg(not(feature = "git"))]
    {
        let _ = (file, commit);
        None
    }
}

fn quote_rope(text: &helix_core::Rope, line: usize) -> String {
    let last_line = text.len_lines().saturating_sub(1);
    let first = line.saturating_sub(CONTEXT_LINES);
    let last = (line + CONTEXT_LINES).min(last_line);
    let mut quoted = String::new();
    for n in first..=last {
        quoted.push_str(&quote_line(n, n == line, &text.line(n).to_string()));
    }
    quoted
}

fn quote_str(contents: &str, line: usize) -> String {
    let lines: Vec<&str> = contents.lines().collect();
    if lines.is_empty() {
        return String::new();
    }
    let last = lines.len().saturating_sub(1);
    let first = line.saturating_sub(CONTEXT_LINES);
    let last = (line + CONTEXT_LINES).min(last);
    (first..=last)
        .filter_map(|n| {
            lines
                .get(n)
                .map(|content| quote_line(n, n == line, content))
        })
        .collect()
}

fn quote_line(n: usize, anchored: bool, content: &str) -> String {
    let marker = if anchored { ">" } else { " " };
    let content = content.trim_end_matches('\n');
    format!("{marker} {:>5} | {content}\n", n + 1)
}

/// Spawn the agent if this is the first send of the session.
fn ensure_agent(editor: &mut Editor) -> Result<(), String> {
    if editor.diff.agent.is_some() {
        return Ok(());
    }
    // The project, whichever file the comment is on: a question about a
    // library's code is usually about how the project uses it. Its path is in
    // the prompt. Outside any repository, where Helix was started.
    let worktree = editor
        .review_project()
        .unwrap_or_else(helix_stdx::env::current_working_dir);
    let kind = editor.diff.agent_kind;

    let agent: Box<dyn helix_view::review::agent::ReviewAgent> = match kind {
        helix_view::review::agent::ReviewAgentKind::Claude => {
            Box::new(crate::review_agent::ClaudeChildAgent::new(worktree))
        }
        helix_view::review::agent::ReviewAgentKind::Grok => {
            Box::new(crate::review_agent::GrokChildAgent::new(worktree))
        }
        helix_view::review::agent::ReviewAgentKind::Agy => {
            Box::new(crate::review_agent::AgyChildAgent::new(worktree))
        }
        helix_view::review::agent::ReviewAgentKind::Codex => {
            Box::new(crate::review_agent::CodexChildAgent::new(worktree))
        }
    };
    editor.diff.agent = Some(agent);
    Ok(())
}

/// What a send did with the drafts it was asked to send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendOutcome {
    /// Went out to the agent.
    pub sent: usize,
    /// Held until the reply already arriving on their thread lands.
    pub queued: usize,
}

/// Say what a send did, in the status line.
fn report_send(editor: &mut Editor, outcome: Result<SendOutcome, String>) {
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(message) => {
            editor.set_error(message);
            return;
        }
    };
    let comments = |n: usize| match n {
        1 => "1 comment".to_string(),
        n => format!("{n} comments"),
    };
    let status = match (outcome.sent, outcome.queued) {
        (sent, 0) => format!("Sent {}", comments(sent)),
        (0, 1) => "A reply is still arriving; this one goes out when it lands".to_string(),
        (0, queued) => format!(
            "Replies are still arriving; {} go out when they land",
            comments(queued)
        ),
        (sent, queued) => format!(
            "Sent {}; {queued} more wait for replies still arriving",
            comments(sent)
        ),
    };
    editor.set_status(status);
}

/// Send every unsent draft, oldest first.
///
/// Each draft is its own conversation, so two comments cannot see each other or
/// take each other's reply. A follow-up resumes the thread it belongs to.
pub fn send_pending(editor: &mut Editor) -> Result<SendOutcome, String> {
    send_pending_ids(editor, None)
}

/// Send a draft that was held back while its thread's previous reply was
/// arriving, now that the reply has landed.
///
/// Called for every finished turn. Does nothing unless a send was queued on
/// that thread and its draft is still there.
pub fn send_queued(editor: &mut Editor, id: ThreadId) {
    if !editor.diff.reviews.take_queued_send(id) {
        return;
    }
    let outcome = send_pending_ids(editor, Some(id));
    report_send(editor, outcome);
}

fn send_pending_ids(editor: &mut Editor, only: Option<ThreadId>) -> Result<SendOutcome, String> {
    let pending: Vec<ThreadId> = editor
        .diff
        .reviews
        .pending()
        .map(|thread| thread.id)
        .filter(|id| only.is_none_or(|want| *id == want))
        .collect();

    if pending.is_empty() {
        return Err("No drafts to send".into());
    }
    ensure_agent(editor)?;

    let mut outcome = SendOutcome { sent: 0, queued: 0 };
    for id in pending {
        // One conversation runs one turn at a time. A second prompt sent while
        // the first reply streams would be answered into the same entry, so
        // the draft stays a draft until that reply lands.
        if let Some(thread) = editor
            .diff
            .reviews
            .get_mut(id)
            .filter(|thread| thread.awaiting)
        {
            thread.send_queued = true;
            outcome.queued += 1;
            continue;
        }
        // Captured before the session is created: that is what distinguishes a
        // follow-up from the first turn, including a thread saved before each
        // comment had its own conversation.
        let had_session = editor
            .diff
            .reviews
            .get(id)
            .is_some_and(|thread| thread.agent_session.is_some());
        let Some(session) = editor.diff.reviews.ensure_agent_session(id) else {
            continue;
        };
        let Some(text) = editor.diff.reviews.take_draft(id) else {
            continue;
        };
        if editor
            .diff
            .reviews
            .get(id)
            .is_some_and(|thread| thread.temporary)
        {
            crate::review_agent::keep_in_memory(&session);
        }
        let prompt = compose_prompt(editor, id, &text, had_session);
        if let Some(thread) = editor.diff.reviews.get_mut(id) {
            thread.rewound = false;
        }
        let result = match editor.diff.agent.as_mut() {
            Some(agent) => agent.send(id, session, prompt),
            None => Err(anyhow::anyhow!("no agent")),
        };
        match result {
            Ok(()) => {
                // Marked here rather than left to the agent's `Started`, which
                // arrives through the job queue: a second send before that job
                // runs would otherwise see nothing in flight.
                if let Some(thread) = editor.diff.reviews.get_mut(id) {
                    thread.awaiting = true;
                }
                outcome.sent += 1;
            }
            Err(err) => {
                editor.diff.reviews.apply_agent_event(
                    helix_view::review::agent::AgentEvent::Failed(id, err.to_string()),
                );
            }
        }
    }
    crate::review_agent::schedule_save();
    Ok(outcome)
}

/// Each comment is its own conversation. Replies stay on the thread that asked,
/// and one comment does not see the others.
pub fn review_send_all(cx: &mut Context) {
    let outcome = send_pending(cx.editor);
    report_send(cx.editor, outcome);
}

/// Send the draft on this line if there is one, otherwise save the selection
/// to the jumplist (`C-s` elsewhere).
///
/// After saving a comment the box is closed, so `Ctrl-S` / `Ctrl-Shift-S` land
/// in normal mode. Windows in particular often delivers both as `C-s`, which
/// would otherwise only write the jumplist.
pub fn review_send_or_save_selection(cx: &mut Context) {
    if !cx.editor.diff.reviews.hidden {
        if let Some(id) = thread_at_cursor(cx) {
            if cx
                .editor
                .diff
                .reviews
                .get(id)
                .is_some_and(|thread| thread.is_pending())
            {
                let outcome = send_pending_ids(cx.editor, Some(id));
                report_send(cx.editor, outcome);
                return;
            }
        }
    }
    super::save_selection(cx);
}

pub fn review_toggle_collapse(cx: &mut Context) {
    let Some(id) = thread_at_cursor(cx) else {
        cx.editor.set_error("No review comment on this line");
        return;
    };
    if let Some(thread) = cx.editor.diff.reviews.get_mut(id) {
        thread.collapsed = !thread.collapsed;
        if thread.collapsed {
            thread.select = None;
        }
    }
    crate::review_agent::schedule_save();
}

/// Whether the cursor is focused on a non-editable review box (not composing).
fn is_reading_box(cx: &mut Context) -> bool {
    cx.editor.diff.reviews.composing.is_none() && is_focused(cx)
}

/// `z a` while focused on a review box (and not typing into the comment input)
/// folds or unfolds that thread. Returns `true` when it handled the key.
pub fn review_toggle_collapse_focused(cx: &mut Context) -> bool {
    if !is_reading_box(cx) {
        return false;
    }
    review_toggle_collapse(cx);
    true
}

pub fn review_fold_toggle(cx: &mut Context) {
    if !review_toggle_collapse_focused(cx) {
        cx.editor.diff.reviews.focused = None;
    }
}

/// `z a` on a focused review box folds/unfolds that thread; elsewhere it
/// toggles code folding.
pub fn review_fold_or_toggle_fold(cx: &mut Context) {
    if !review_toggle_collapse_focused(cx) {
        cx.editor.diff.reviews.focused = None;
        super::toggle_fold(cx);
    }
}

/// `Space c` on a focused review box opens a reply/draft editor; elsewhere it
/// toggles code comments.
pub fn review_add_or_toggle_comments(cx: &mut Context) {
    if is_reading_box(cx) {
        review_add(cx);
    } else {
        cx.editor.diff.reviews.focused = None;
        super::toggle_comments(cx);
    }
}

/// `D` on a focused review box deletes the whole thread; elsewhere it is a no-op.
pub fn review_delete_thread_focused(cx: &mut Context) {
    if is_reading_box(cx) {
        review_delete(cx);
    } else {
        cx.editor.diff.reviews.focused = None;
    }
}

/// `Space D` on a focused review box deletes the whole thread; elsewhere it
/// opens the workspace diagnostics picker.
pub fn review_delete_or_workspace_diagnostics(cx: &mut Context) {
    if is_reading_box(cx) {
        review_delete(cx);
    } else {
        cx.editor.diff.reviews.focused = None;
        super::lsp::workspace_diagnostics_picker(cx);
    }
}

/// `Space J` on a focused review box opens the all-comments picker; elsewhere
/// it is a no-op.
pub fn review_picker_all_focused(cx: &mut Context) {
    if is_reading_box(cx) {
        review_comment_picker_all(cx);
    } else {
        cx.editor.diff.reviews.focused = None;
    }
}

/// `J` on a focused review box opens the all-comments picker; elsewhere it joins selections.
pub fn review_picker_all_or_join_selections(cx: &mut Context) {
    if is_reading_box(cx) {
        review_comment_picker_all(cx);
    } else {
        cx.editor.diff.reviews.focused = None;
        super::join_selections(cx);
    }
}

/// `Space S` on a focused review box sends all pending drafts; elsewhere it
/// opens the workspace symbol picker.
pub fn review_send_all_or_workspace_symbol_picker(cx: &mut Context) {
    if is_reading_box(cx) {
        review_send_all(cx);
    } else {
        cx.editor.diff.reviews.focused = None;
        super::lsp_or_syntax_workspace_symbol_picker(cx);
    }
}

/// `S` on a focused review box sends all pending drafts; elsewhere it splits selections.
pub fn review_send_all_or_split_selection(cx: &mut Context) {
    if is_reading_box(cx) {
        review_send_all(cx);
    } else {
        cx.editor.diff.reviews.focused = None;
        super::split_selection(cx);
    }
}

/// `t` on a focused review box toggles collapse; elsewhere it finds till char.
pub fn review_toggle_collapse_or_find_till_char(cx: &mut Context) {
    if is_reading_box(cx) {
        review_toggle_collapse(cx);
    } else {
        cx.editor.diff.reviews.focused = None;
        super::find_till_char(cx);
    }
}

/// `Space j` on a focused review box opens the file-comments picker; elsewhere
/// it opens the jumplist picker.
pub fn review_picker_file_or_jumplist(cx: &mut Context) {
    if is_reading_box(cx) {
        review_comment_picker_file(cx);
    } else {
        cx.editor.diff.reviews.focused = None;
        super::jumplist_picker(cx);
    }
}

/// `Space h` on a focused review box hides review boxes; elsewhere it selects
/// symbol references.
pub fn review_toggle_visible_or_select_references(cx: &mut Context) {
    if is_reading_box(cx) {
        review_toggle_visible(cx);
    } else {
        cx.editor.diff.reviews.focused = None;
        super::lsp::select_references_to_symbol_under_cursor(cx);
    }
}

/// Hide or show every review box. The conversations are untouched: this only
/// stops them being drawn, and stops the keys that act on them from doing so.
pub fn review_toggle_visible(cx: &mut Context) {
    let hidden = !cx.editor.diff.reviews.hidden;
    cx.editor.diff.reviews.hidden = hidden;
    if hidden {
        // Nothing should stay focused that is no longer drawn.
        cx.editor.diff.reviews.focused = None;
    }

    let count = cx.editor.diff.reviews.len();
    cx.editor.set_status(if hidden {
        format!("Review boxes hidden ({count} threads)")
    } else {
        format!("Review boxes shown ({count} threads)")
    });
}

fn review_step_message(cx: &mut Context, forward: bool) {
    // Only when the box has been stopped on. Walking a thread's history is an
    // action on the box, so it should not fire from merely being near one.
    if !is_focused(cx) {
        cx.editor
            .set_error("No review comment focused; move onto its box first");
        return;
    }
    let Some(id) = thread_at_cursor(cx) else {
        return;
    };
    let Some(thread) = cx.editor.diff.reviews.get_mut(id) else {
        return;
    };
    let moved = thread.step_view(forward);
    if moved {
        // A different entry starts at its beginning, not wherever the last one
        // had been scrolled to.
        thread.reset_reading();
    }
    let (index, total) = (thread.view_index() + 1, thread.entry_count());
    // Stepping while a reply is being typed is looking back at what it answers,
    // so the box the input stands in for comes back, under the input.
    if let Some(composing) = cx.editor.diff.reviews.composing.as_mut() {
        composing.peek = true;
    }
    if moved {
        cx.editor
            .set_status(format!("Comment entry {index}/{total}"));
    } else if forward {
        cx.editor
            .set_status(format!("Newest entry ({index}/{total})"));
    } else {
        cx.editor
            .set_status(format!("Oldest entry ({index}/{total})"));
    }
}

/// Width the focused view draws a comment body at.
///
/// The in-box cursor counts in wrapped rows, so moving it and copying from it
/// both have to measure at the width the box was actually drawn at.
fn box_width(cx: &mut Context) -> usize {
    let (view, doc) = current_ref!(cx.editor);
    view.inner_width(doc) as usize
}

/// Visual row of the active cursor, which may live inside a review reply.
/// Coordinates are relative to the document block containing the view anchor.
fn cursor_row(editor: &Editor, view_id: ViewId) -> Option<usize> {
    use helix_view::annotations::rows::VirtualRow;
    let view = editor.tree.get(view_id);
    let doc = editor.document(view.doc)?;
    let text = doc.text().slice(..);
    let offset = doc.view_offset(view_id);
    let fmt = doc.text_format(view.inner_width(doc), None);
    let annotations = view.text_annotations(doc, None);
    let focused = (editor.tree.focus == view_id)
        .then(|| editor.focused_review_thread())
        .flatten();
    let (pos, extra) = if let Some(thread) = focused {
        let line = thread.line_in(&doc.review_anchors, doc.text());
        let cached = view.virtual_rows.borrow();
        let rows = cached.as_ref()?.plan.rows_at(line);
        let index = rows
            .iter()
            .position(|row| {
                matches!(row,
            VirtualRow::Comment { thread: id, body: Some(body), .. }
                if *id == thread.id && *body == thread.cursor)
            })
            .or_else(|| {
                // A wider pane can wrap the same entry into fewer rows.
                rows.iter().rposition(|row| {
                    matches!(row,
                VirtualRow::Comment { thread: id, body: Some(_), .. } if *id == thread.id)
                })
            })
            .or_else(|| {
                rows.iter().position(|row| {
                    matches!(row,
                VirtualRow::Comment { thread: id, .. } if *id == thread.id)
                })
            })?;
        // Review rows follow the first visual row of a wrapped code line.
        (text.line_to_char(line), index + 1)
    } else {
        (doc.selection(view_id).primary().cursor(text), 0)
    };
    helix_core::visual_offset_from_anchor(
        text,
        offset.anchor,
        pos,
        &fmt,
        &annotations,
        offset.vertical_offset + view.inner_height() + 1,
    )
    .ok()
    .map(|(position, _)| position.row + extra)
}

/// Place the cursor on a visual row without substituting the code line below
/// a reply for the virtual row the reader actually reached.
fn point_at_visual_row(editor: &mut Editor, view_id: ViewId, row: usize) {
    use helix_view::annotations::rows::VirtualRow;
    let view = editor.tree.get(view_id);
    let doc = editor.document(view.doc).unwrap();
    let text = doc.text().slice(..);
    let offset = doc.view_offset(view_id);
    let fmt = doc.text_format(view.inner_width(doc), None);
    let annotations = view.text_annotations(doc, None);
    let (pos, virtual_offset) = helix_core::char_idx_at_visual_offset(
        text,
        offset.anchor,
        row as isize,
        0,
        &fmt,
        &annotations,
    );
    let target = virtual_offset.checked_sub(1).and_then(|index| {
        let cached = view.virtual_rows.borrow();
        let rows = cached.as_ref()?.plan.rows_at(text.char_to_line(pos));
        match rows.get(index)? {
            VirtualRow::Comment { thread, body, .. } => Some((*thread, body.unwrap_or(0))),
            _ => None,
        }
    });
    let doc_id = doc.id();
    drop(annotations);
    if editor.tree.focus == view_id {
        editor.diff.reviews.focused = target.map(|(id, _)| id);
    }
    if let Some((id, body)) = target {
        if let Some(thread) = editor.diff.reviews.get_mut(id) {
            thread.cursor = body;
            thread.select = None;
        }
    }
    let doc = editor.document_mut(doc_id).unwrap();
    let mut selection = doc.selection(view_id).clone();
    *selection.primary_mut() = helix_core::Range::point(pos);
    doc.set_selection(view_id, selection);
}

/// Scroll through code and complete replies as one visual document. Cursor
/// clamping uses virtual rows too, so a screen filled by a reply cannot pull
/// the view abruptly to the next real line of code.
pub fn scroll_view(editor: &mut Editor, view_id: ViewId, delta: isize, sync_cursor: bool) -> bool {
    if editor.mode() != helix_view::document::Mode::Normal
        || editor.diff.reviews.hidden
        || editor.diff.reviews.composing.is_some()
    {
        return false;
    }
    let view = editor.tree.get(view_id);
    let doc = editor.document(view.doc).unwrap();
    let has_comments = view.virtual_rows.borrow().as_ref().is_some_and(|cached| {
        cached.doc_id == doc.id() && cached.plan.comment_lines().next().is_some()
    });
    if !has_comments {
        return false;
    }
    let offset = doc.view_offset(view_id);
    let height = view.inner_height();
    let margin = editor.config().scrolloff.min(height.saturating_sub(1) / 2);
    let old_screen_row = cursor_row(editor, view_id)
        .map(|row| row.saturating_sub(offset.vertical_offset))
        .unwrap_or(margin);
    let fmt = doc.text_format(view.inner_width(doc), None);
    let annotations = view.text_annotations(doc, None);
    let (anchor, vertical_offset) = helix_core::char_idx_at_visual_offset(
        doc.text().slice(..),
        offset.anchor,
        offset.vertical_offset as isize + delta,
        0,
        &fmt,
        &annotations,
    );
    let doc_id = doc.id();
    drop(annotations);
    editor.document_mut(doc_id).unwrap().set_view_offset(
        view_id,
        helix_view::view::ViewPosition {
            anchor,
            vertical_offset,
            ..offset
        },
    );
    let top = vertical_offset + margin;
    let bottom = vertical_offset + height.saturating_sub(margin + 1);
    let current = cursor_row(editor, view_id);
    let target = if sync_cursor {
        vertical_offset + old_screen_row
    } else {
        current.unwrap_or(if delta >= 0 { top } else { bottom })
    }
    .clamp(top, bottom.max(top));
    if sync_cursor || current != Some(target) {
        point_at_visual_row(editor, view_id, target);
    }
    editor.sync_scroll_to_linked_views(view_id);
    true
}

/// Keep the reply cursor visible without insisting that its code anchor is on
/// screen. Only scroll the distance needed for this row, not the whole box.
pub fn ensure_box_in_view(editor: &mut Editor) {
    if editor
        .diff
        .reviews
        .composing
        .as_ref()
        .is_some_and(|composing| !composing.peek)
    {
        return;
    }
    if editor.focused_review_thread().is_none() {
        return;
    }
    let (view, doc) = current_ref!(editor);
    let Some(row) = cursor_row(editor, view.id) else {
        return;
    };
    let text = doc.text().slice(..);
    let offset = doc.view_offset(view.id);
    let fmt = doc.text_format(view.inner_width(doc), None);
    let annotations = view.text_annotations(doc, None);
    let margin = editor
        .config()
        .scrolloff
        .min(view.inner_height().saturating_sub(1) / 2);
    let top = offset.vertical_offset + margin;
    let bottom = offset.vertical_offset + view.inner_height().saturating_sub(margin + 1);
    let start = if row < top {
        row.saturating_sub(margin)
    } else if row > bottom {
        row.saturating_sub(view.inner_height().saturating_sub(margin + 1))
    } else {
        return;
    };
    let (anchor, vertical_offset) = helix_core::char_idx_at_visual_offset(
        text,
        offset.anchor,
        start as isize,
        0,
        &fmt,
        &annotations,
    );
    let view_id = view.id;
    drop(annotations);
    doc_mut!(editor).set_view_offset(
        view_id,
        helix_view::view::ViewPosition {
            anchor,
            vertical_offset,
            ..offset
        },
    );
}

/// Page through a focused reply using the same viewport as ordinary text.
pub fn page_focused_box(cx: &mut Context, down: bool, half: bool) -> bool {
    if cx.editor.focused_review_thread().is_none() {
        return false;
    }
    let view = view!(cx.editor);
    let view_id = view.id;
    let rows = view.inner_height();
    let step = if half { (rows / 2).max(1) } else { rows };
    scroll_view(
        cx.editor,
        view_id,
        if down {
            step as isize
        } else {
            -(step as isize)
        },
        true,
    )
}

/// Move the cursor inside the focused box, for an entry too tall to show at
/// once. The box scrolls when the cursor would otherwise leave it.
fn review_scroll(cx: &mut Context, down: bool) {
    if !is_focused(cx) {
        cx.editor
            .set_error("No review comment focused; move onto its box first");
        return;
    }
    let Some(id) = thread_at_cursor(cx) else {
        return;
    };
    let width = box_width(cx);
    if let Some(thread) = cx.editor.diff.reviews.get_mut(id) {
        let last = thread.body_rows(width).len().saturating_sub(1);
        thread.cursor = if down {
            thread.cursor.saturating_add(1).min(last)
        } else {
            thread.cursor.saturating_sub(1)
        };
    }
}

/// Copy from the focused box to the system clipboard: the rows selected with
/// the mouse, or the whole entry when nothing is selected.
///
/// `false` when there is no box to copy from, so the caller can fall back to
/// whatever the key means the rest of the time.
///
/// The clipboard rather than a register on purpose -- the point of copying a
/// reply is to paste it somewhere Helix does not reach, including back into a
/// comment box, which takes a terminal paste.
fn review_copy(cx: &mut Context) -> bool {
    if !is_focused(cx) {
        return false;
    }
    let Some(id) = thread_at_cursor(cx) else {
        return false;
    };
    let width = box_width(cx);
    // The selection has served its purpose; leaving it standing would make the
    // next copy take something the reader has stopped pointing at.
    copy_from_box(cx.editor, id, width, true);
    true
}

/// Put the selected rows of `id`, or its whole entry, on the system clipboard
/// and say what was taken.
fn copy_from_box(editor: &mut Editor, id: ThreadId, width: usize, clear_selection: bool) {
    let Some(thread) = editor.diff.reviews.get(id) else {
        return;
    };
    let Some(text) = thread.copy_text(width) else {
        editor.set_error("Nothing to copy");
        return;
    };
    let lines = text.lines().count().max(1);
    let partial = thread.selected_rows(width).is_some();

    match editor.registers.write('+', vec![text]) {
        Ok(()) => {
            if clear_selection {
                if let Some(thread) = editor.diff.reviews.get_mut(id) {
                    thread.select = None;
                }
            }
            editor.set_status(if partial {
                format!("Copied {lines} lines to the clipboard")
            } else {
                format!("Copied the whole entry ({lines} lines) to the clipboard")
            });
        }
        Err(err) => editor.set_error(err.to_string()),
    }
}

pub fn review_copy_or_yank(cx: &mut Context) {
    if !review_copy(cx) {
        super::yank(cx);
    }
}

pub fn review_copy_or_yank_to_clipboard(cx: &mut Context) {
    if !review_copy(cx) {
        super::yank_to_clipboard(cx);
    }
}

pub fn review_copy_or_yank_main_to_clipboard(cx: &mut Context) {
    if !review_copy(cx) {
        super::yank_main_selection_to_clipboard(cx);
    }
}

/// Copy a thread's conversation UUID to the system clipboard and highlight it
/// in the box header. Returns `false` if the thread has no conversation id yet.
fn copy_thread_id(editor: &mut Editor, thread_id: ThreadId) -> bool {
    let Some(id) = editor
        .diff
        .reviews
        .get(thread_id)
        .and_then(|thread| thread.agent_session.clone())
    else {
        return false;
    };
    match editor.registers.write('+', vec![id]) {
        Ok(()) => {
            if let Some(thread) = editor.diff.reviews.get_mut(thread_id) {
                thread.id_marked = true;
            }
            editor.set_status("Copied conversation id to the clipboard");
        }
        Err(err) => editor.set_error(err.to_string()),
    }
    true
}

/// `Space-m-R Y`: copy the conversation UUID of the review thread at the cursor
/// to the system clipboard.
pub fn review_copy_id(cx: &mut Context) {
    let Some(id) = thread_at_cursor(cx) else {
        cx.editor.set_error("No review comment on this line");
        return;
    };
    if !copy_thread_id(cx.editor, id) {
        cx.editor
            .set_error("This thread has no conversation id yet");
    }
}

/// `Space Y` on a focused review box copies the thread's conversation UUID to
/// the clipboard; elsewhere it yanks the main selection to the clipboard.
pub fn review_copy_id_or_yank_main_to_clipboard(cx: &mut Context) {
    if is_reading_box(cx) {
        review_copy_id(cx);
    } else {
        cx.editor.diff.reviews.focused = None;
        super::yank_main_selection_to_clipboard(cx);
    }
}

/// `gf` on a focused box opens the path the in-box cursor is on, as `gf` does
/// on text. Anywhere else it is `gf`.
pub fn review_goto_file_or_goto_file(cx: &mut Context) {
    if !is_focused(cx) {
        super::goto_file(cx);
        return;
    }
    let Some(id) = thread_at_cursor(cx) else {
        super::goto_file(cx);
        return;
    };
    goto_box_target(cx, id);
}

/// Ctrl+click on a box row: point the in-box cursor there and open what it is
/// on, in one go. `true` when the click belonged to a box body.
pub fn review_mouse_goto(cx: &mut Context, row: u16, column: u16) -> bool {
    let Some(hit) = cx.editor.diff.reviews.hit_at(row, column) else {
        return false;
    };
    let Some(body) = hit.body else {
        return false;
    };
    focus_thread(cx.editor, hit.view, hit.thread);
    if let Some(thread) = cx.editor.diff.reviews.get_mut(hit.thread) {
        thread.cursor = body;
        thread.cursor_col = box_column(&hit, column);
        thread.select = None;
    }
    cx.editor.diff.reviews.press = None;
    goto_box_target(cx, hit.thread);
    true
}

/// Where something in a box points.
#[derive(Debug, PartialEq)]
enum BoxTarget {
    File(PathBuf, helix_core::Position),
    Url(url::Url),
}

/// Open what the in-box cursor of `id` is on: a link covering the cursor
/// column, else a `path[:line[:col]]` in the row's text that names a file.
///
/// No fallback to the document's `gf`: the text cursor sits on the anchored
/// line, not on anything the reader pointed at, so falling through would open
/// whatever that line happens to mention.
fn goto_box_target(cx: &mut Context, id: ThreadId) {
    let width = box_width(cx);
    let Some(thread) = cx.editor.diff.reviews.get(id) else {
        return;
    };
    let rows = thread.body_rows(width);
    let row = thread.cursor.min(rows.len().saturating_sub(1));
    let links = thread.row_links(width, row);
    let base = thread.file.parent().map(Path::to_path_buf);
    let full = helix_view::review::body_width(width);
    let resolve = |text: &str| resolve_target(text, base.as_deref());
    let Some(target) = box_target(&rows, &links, row, thread.cursor_col, full, resolve) else {
        cx.editor
            .set_error("No file path on this row of the review comment");
        return;
    };
    match target {
        BoxTarget::Url(url) => super::open_url(cx, url, Action::Replace),
        BoxTarget::File(path, pos) => open_at(cx.editor, &path, pos),
    }
}

/// Open `path` with the cursor at `pos`.
///
/// A pane already showing the file is reused, so a path naming the file under
/// review moves within its diff rather than replacing it. Otherwise a diff pane
/// is split rather than replaced: the reader is following a reference out of
/// the review and will want to come back to it.
fn open_at(editor: &mut Editor, path: &Path, pos: helix_core::Position) {
    let showing = editor
        .tree
        .views()
        .filter(|(view, _)| {
            editor
                .document(view.doc)
                .and_then(|doc| doc.path())
                .is_some_and(|shown| shown.as_path() == path)
        })
        .map(|(view, focused)| (view.id, focused))
        .max_by_key(|(_, focused)| *focused)
        .map(|(view, _)| view);
    if let Some(view_id) = showing {
        editor.focus(view_id);
        let (view, doc) = current!(editor);
        super::push_jump(view, doc);
    } else {
        let focus = editor.tree.focus;
        let in_diff =
            editor.diff.views.contains_key(&focus) || editor.diff.merge_views.contains_key(&focus);
        let action = if in_diff {
            Action::HorizontalSplit
        } else {
            Action::Replace
        };
        if let Err(err) = editor.open(path, action) {
            editor.set_error(format!("Cannot open {}: {err}", path.display()));
            return;
        }
    }
    let (view, doc) = current!(editor);
    let at = helix_core::pos_at_coords(doc.text().slice(..), pos, true);
    doc.set_selection(view.id, helix_core::Selection::point(at));
    helix_view::align_view(doc, view, helix_view::Align::Center);
}

/// What a piece of text in a box names, if it names a file that exists (or a
/// URL). `base` is the reviewed file's directory: a relative path is tried
/// against the working directory, then the workspace the reviewed file is in,
/// then that directory itself.
fn resolve_target(text: &str, base: Option<&Path>) -> Option<BoxTarget> {
    if let Ok(url) = url::Url::parse(text) {
        // `C:` and the like parse as a scheme; only take what looks like a URL.
        if text.contains("://") {
            return match url.scheme() {
                "file" => url
                    .to_file_path()
                    .ok()
                    .filter(|path| path.is_file())
                    .map(|path| BoxTarget::File(path, helix_core::Position::default())),
                _ => Some(BoxTarget::Url(url)),
            };
        }
    }
    let (path, pos) = split_target(text);
    let path = helix_stdx::path::expand(&path).into_owned();
    let found = if path.is_absolute() {
        Some(path).filter(|path| path.is_file())
    } else {
        let mut bases = vec![helix_stdx::env::current_working_dir()];
        if let Some(base) = base {
            bases.push(helix_loader::find_workspace_in(base).0);
            bases.push(base.to_path_buf());
        }
        bases
            .into_iter()
            .map(|dir| dir.join(&path))
            .find(|path| path.is_file())
    }?;
    Some(BoxTarget::File(helix_stdx::path::canonicalize(found), pos))
}

/// `path:line[:col]`, or a link's `path#L12`, into a path and a position.
fn split_target(text: &str) -> (PathBuf, helix_core::Position) {
    if let Some((path, fragment)) = text.split_once('#') {
        let line = fragment
            .strip_prefix('L')
            .map(|rest| {
                rest.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
            })
            .and_then(|digits| digits.parse::<usize>().ok());
        let (path, pos) = crate::args::parse_file(path);
        return match line {
            Some(line) => (path, helix_core::Position::new(line.saturating_sub(1), 0)),
            None => (path, pos),
        };
    }
    crate::args::parse_file(text)
}

/// The target at display column `col` of body row `row`.
///
/// A link covering the column wins, since a link's text need not look like a
/// path at all. Otherwise the row's text is searched: the path covering the
/// column, else the first one on the row. Only candidates `resolve` accepts
/// count, so an ordinary word is never taken for a file.
///
/// A row filled to exactly `full` columns may be a long path broken by the
/// wrapper, so the rows after it are tried joined on as well.
fn box_target(
    rows: &[String],
    links: &[helix_view::annotations::rows::CommentLink],
    row: usize,
    col: usize,
    full: usize,
    resolve: impl Fn(&str) -> Option<BoxTarget>,
) -> Option<BoxTarget> {
    use helix_core::unicode::width::UnicodeWidthStr;

    if let Some(target) = links
        .iter()
        .filter(|link| (link.start..link.end).contains(&col))
        .find_map(|link| resolve(&link.dest))
    {
        return Some(target);
    }

    let line = rows.get(row)?;
    let at = byte_at_col(line, col);
    let mut texts = vec![line.clone()];
    let mut joined = line.clone();
    let mut last = line;
    for next in rows.iter().skip(row + 1).take(2) {
        if last.width() != full || next.starts_with(char::is_whitespace) {
            break;
        }
        joined.push_str(next);
        texts.push(joined.clone());
        last = next;
    }

    let mut candidates = Vec::new();
    // Longest text first, so a path that runs on past the row is preferred
    // to the piece of it the row shows.
    for text in texts.iter().rev() {
        for range in paths_in(text) {
            if range.start >= line.len() {
                continue;
            }
            let found = &text[range.clone()];
            if candidates.iter().any(|(start, _, _)| *start == range.start) {
                continue;
            }
            if let Some(target) = resolve(found) {
                candidates.push((range.start, range.end, target));
            }
        }
    }
    candidates.sort_by_key(|(start, _, _)| *start);
    let covering = candidates
        .iter()
        .position(|(start, end, _)| *start <= at && at <= *end);
    let pick = covering.unwrap_or(0);
    (pick < candidates.len()).then(|| candidates.swap_remove(pick).2)
}

/// Byte offset of display column `col` in `line`, clamped to its end.
fn byte_at_col(line: &str, col: usize) -> usize {
    use helix_core::unicode::width::UnicodeWidthChar;

    let mut width = 0;
    for (byte, ch) in line.char_indices() {
        width += ch.width().unwrap_or(0);
        if width > col {
            return byte;
        }
    }
    line.len()
}

/// Byte ranges of the paths in `text`, each with its `:line[:col]` if it has
/// one. The path pattern stops at `:` so that this suffix can be read off.
fn paths_in(text: &str) -> Vec<std::ops::Range<usize>> {
    let rope = helix_core::Rope::from(text);
    helix_stdx::path::find_paths(rope.slice(..), true)
        .map(|range| {
            let mut end = range.end;
            let mut numbers = 0;
            while numbers < 2 {
                let rest = &text[end..];
                let Some(digits) = rest.strip_prefix(':') else {
                    break;
                };
                let len = digits.bytes().take_while(u8::is_ascii_digit).count();
                if len == 0 {
                    break;
                }
                end += 1 + len;
                numbers += 1;
            }
            // Prose punctuation is allowed inside a path, but not at the end of
            // one: `see foo.rs.` means `foo.rs`.
            if numbers == 0 {
                end = range.start
                    + text[range.start..end]
                        .trim_end_matches(['.', ',', ';', '!', '?'])
                        .len();
            }
            range.start..end
        })
        .filter(|range| !range.is_empty())
        .collect()
}

/// Put the text cursor on a thread's anchored line and make its box the focused
/// one, which is what the keys that act on a box look for.
fn focus_thread(editor: &mut Editor, view_id: helix_view::ViewId, thread: ThreadId) {
    editor.focus(view_id);

    let doc_id = editor.tree.get(view_id).doc;
    let Some(doc) = editor.documents.get(&doc_id) else {
        return;
    };
    let text = doc.text();
    let line = doc
        .review_anchors
        .iter()
        .find(|anchor| anchor.thread == thread)
        .map(|anchor| anchor.line(text))
        .or_else(|| editor.diff.reviews.get(thread).map(|t| t.line as usize));
    let Some(line) = line else {
        return;
    };
    let pos = text.line_to_char(line.min(text.len_lines().saturating_sub(1)));

    let doc = doc_mut!(editor, &doc_id);
    doc.set_selection(view_id, helix_core::Selection::point(pos));
    editor.diff.reviews.focused = Some(thread);
}

/// Display column of a screen column inside a box row, after the marker.
fn box_column(hit: &helix_view::review::BoxHit, column: u16) -> usize {
    column.saturating_sub(hit.x.saturating_add(1)) as usize
}

/// A left press. In a box it points at the row and column pressed on and
/// waits to see whether the pointer moves; anywhere else it gives up a
/// selection the reader has stopped looking at. `true` when the press belonged
/// to a box.
pub fn review_mouse_down(editor: &mut Editor, row: u16, column: u16) -> bool {
    let hit = editor.diff.reviews.hit_at(row, column);

    // Whatever was selected in a box, a press elsewhere ends it. A copied id
    // stops being picked out on any press at all: it has been seen.
    if let Some(id) = editor.diff.reviews.focused {
        let elsewhere = hit.is_none_or(|hit| hit.thread != id);
        if let Some(thread) = editor.diff.reviews.get_mut(id) {
            thread.id_marked = false;
            if elsewhere {
                thread.select = None;
            }
        }
    }
    editor.diff.reviews.press = None;

    let Some(hit) = hit else {
        editor.diff.reviews.focused = None;
        return false;
    };
    focus_thread(editor, hit.view, hit.thread);

    // A press selects nothing on its own: clicking into a box is asking to
    // point at it, and only dragging is asking for a range.
    if let Some(body) = hit.body {
        if let Some(thread) = editor.diff.reviews.get_mut(hit.thread) {
            thread.cursor = body;
            thread.cursor_col = box_column(&hit, column);
            thread.select = None;
        }
    } else {
        copy_header_id(editor, &hit, column);
    }
    // A press on the header owns the drag too. Left alone, the drag would reach
    // the document and select the code under the box.
    editor.diff.reviews.press = Some(helix_view::review::BoxPress {
        thread: hit.thread,
        body: hit.body,
        dragged: false,
    });
    true
}

/// A press on a header that lands on the conversation id copies it, since the
/// id is only there to be taken to `--resume`. It stays picked out until the
/// next press, so it is plain what was copied.
fn copy_header_id(editor: &mut Editor, hit: &helix_view::review::BoxHit, column: u16) {
    let col = box_column(hit, column);
    let Some(thread) = editor.diff.reviews.get(hit.thread) else {
        return;
    };
    let Some((start, end)) = thread.header_id_cols() else {
        return;
    };
    if !(start..end).contains(&col) {
        return;
    }
    copy_thread_id(editor, hit.thread);
}

/// The pointer moving with the button down. The first move is what turns the
/// press into a selection.
pub fn review_mouse_drag(editor: &mut Editor, row: u16) -> bool {
    let Some(press) = editor.diff.reviews.press else {
        return false;
    };
    // Pressed on the header: nothing to select, but the drag is still ours.
    let Some(anchor) = press.body else {
        return true;
    };
    // Rows outside the box clamp to its nearest one, so dragging past the edge
    // keeps extending rather than stopping dead.
    let Some(body) = editor.diff.reviews.drag_row(press.thread, row) else {
        return false;
    };
    if let Some(thread) = editor.diff.reviews.get_mut(press.thread) {
        thread.select = Some(anchor);
        thread.cursor = body;
    }
    editor.diff.reviews.press = Some(helix_view::review::BoxPress {
        dragged: true,
        ..press
    });
    true
}

/// The button coming back up. `true` when it ends a press that was in a box,
/// so the release is not also read as a selection made in the document.
///
/// A drag that selected rows copies them to the system clipboard as the button
/// comes up, the way selecting in a terminal does: the text in a box is mostly
/// wanted somewhere else, and a key after the drag would be one more step. The
/// selection stays drawn, so it is plain what was taken.
pub fn review_mouse_up(editor: &mut Editor) -> bool {
    let Some(press) = editor.diff.reviews.press.take() else {
        return false;
    };
    if press.dragged && press.body.is_some() {
        // The press focused the pane the box is in.
        let (view, doc) = current_ref!(editor);
        let width = view.inner_width(doc) as usize;
        copy_from_box(editor, press.thread, width, false);
    }
    true
}

/// Wheel scrolling uses one visual layout across both code and reply rows,
/// including when the pointer is in the gutter or the reply fills the pane.
pub fn review_mouse_scroll(
    editor: &mut Editor,
    row: u16,
    column: u16,
    down: bool,
    lines: usize,
) -> bool {
    if editor.diff.reviews.hidden {
        return false;
    }
    let view = editor.tree.views().find_map(|(view, _)| {
        let doc = editor.document(view.doc)?;
        let inner = view.inner_area(doc);
        (row >= inner.y
            && row < inner.bottom()
            && column >= view.area.x
            && column < view.area.right())
        .then_some(view.id)
    });
    view.is_some_and(|view_id| {
        scroll_view(
            editor,
            view_id,
            if down {
                lines as isize
            } else {
                -(lines as isize)
            },
            false,
        )
    })
}

pub fn review_scroll_down(cx: &mut Context) {
    review_scroll(cx, true);
}

pub fn review_scroll_up(cx: &mut Context) {
    review_scroll(cx, false);
}

pub fn review_prev_message(cx: &mut Context) {
    review_step_message(cx, false);
}

pub fn review_next_message(cx: &mut Context) {
    review_step_message(cx, true);
}

/// `Space-m-R D`: delete the whole thread at the cursor, every entry at once,
/// where `d` on a focused box takes one entry at a time.
pub fn review_delete(cx: &mut Context) {
    let Some(id) = thread_at_cursor(cx) else {
        cx.editor.set_error("No review comment on this line");
        return;
    };
    let entries = cx
        .editor
        .diff
        .reviews
        .get(id)
        .map_or(0, |thread| thread.entry_count());
    cx.editor.diff.reviews.remove(id);
    let doc = doc_mut!(cx.editor);
    doc.review_anchors.retain(|anchor| anchor.thread != id);
    if cx.editor.diff.reviews.focused == Some(id) {
        cx.editor.diff.reviews.focused = None;
    }
    crate::review_agent::schedule_save();
    cx.editor.set_status(match entries {
        1 => "Thread deleted".to_string(),
        n => format!("Thread deleted ({n} entries)"),
    });
}

/// One review comment `]C` / `[C` can land on.
#[derive(Clone)]
struct ReviewStop {
    file: PathBuf,
    rev: ReviewRev,
    /// Line in the open document when it is loaded, otherwise the stored line.
    line: usize,
    id: ThreadId,
}

/// Where the cursor is, so the next stop can be chosen relative to it.
struct Here {
    file: PathBuf,
    rev: ReviewRev,
    line: usize,
}

fn scratch_key(id: DocumentId) -> PathBuf {
    PathBuf::from(format!("[scratch {id}]"))
}

fn is_scratch_key(file: &Path) -> bool {
    file.to_str()
        .is_some_and(|name| name.starts_with("[scratch "))
}

/// The open document whose review threads are keyed as `(file, rev)`.
///
/// A diff pane is found the same way as a buffer on its own: the snapshot it
/// shows is what names it, not which side of the diff it is on.
fn document_for_snapshot<'a>(
    editor: &'a Editor,
    file: &Path,
    rev: &ReviewRev,
) -> Option<&'a Document> {
    let found = editor.documents().find(|doc| {
        helix_view::review::review_key(doc, editor.diff.views.values())
            .is_some_and(|(path, doc_rev)| path == file && &doc_rev == rev)
    });
    if found.is_some() || *rev != ReviewRev::Worktree {
        return found;
    }
    // A scratch buffer out of the buffer diff that named it.
    editor
        .documents()
        .find(|doc| doc.path().is_none() && scratch_key(doc.id()) == file)
}

/// A view that already shows this comment. The focused one wins, so a jump
/// inside the current pane does not leap to another split of the same file.
fn view_showing(editor: &Editor, file: &Path, rev: &ReviewRev) -> Option<ViewId> {
    let mut fallback = None;
    for (view, focused) in editor.tree.views() {
        let Some(doc) = editor.document(view.doc) else {
            continue;
        };
        let Some((path, view_rev)) = view.review_identity(doc, &editor.diff.views) else {
            continue;
        };
        if path == file && &view_rev == rev {
            if focused {
                return Some(view.id);
            }
            fallback.get_or_insert(view.id);
        }
    }
    fallback
}

fn resolved_line(
    editor: &Editor,
    id: ThreadId,
    stored: u32,
    file: &Path,
    rev: &ReviewRev,
) -> usize {
    let Some(doc) = document_for_snapshot(editor, file, rev) else {
        return stored as usize;
    };
    doc.review_anchors
        .iter()
        .find(|anchor| anchor.thread == id)
        .map(|anchor| anchor.line(doc.text()))
        .unwrap_or(stored as usize)
}

/// Working-tree comments can be opened from disk. A comment on a commit is
/// reachable while that commit's snapshot of the file is open somewhere; it is
/// not fetched from git just to be stepped through.
fn stop_is_reachable(editor: &Editor, file: &Path, rev: &ReviewRev) -> bool {
    if view_showing(editor, file, rev).is_some() {
        return true;
    }
    if document_for_snapshot(editor, file, rev).is_some() {
        return true;
    }
    *rev == ReviewRev::Worktree && !is_scratch_key(file) && file.is_file()
}

fn review_stops(editor: &Editor) -> Vec<ReviewStop> {
    let pending: Vec<_> = editor
        .diff
        .reviews
        .iter()
        .map(|thread| {
            (
                thread.file.clone(),
                thread.rev.clone(),
                thread.line,
                thread.id,
            )
        })
        .collect();
    let mut stops = Vec::new();
    for (file, rev, stored, id) in pending {
        if !stop_is_reachable(editor, &file, &rev) {
            continue;
        }
        stops.push(ReviewStop {
            line: resolved_line(editor, id, stored, &file, &rev),
            file,
            rev,
            id,
        });
    }
    stops.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then(a.rev.cmp(&b.rev))
            .then(a.line.cmp(&b.line))
            .then(a.id.cmp(&b.id))
    });
    stops
}

fn stop_key(stop: &ReviewStop) -> (&Path, &ReviewRev, usize) {
    (stop.file.as_path(), &stop.rev, stop.line)
}

fn here_key(here: &Here) -> (&Path, &ReviewRev, usize) {
    (here.file.as_path(), &here.rev, here.line)
}

fn pick_stop_index(
    stops: &[ReviewStop],
    here: Option<&Here>,
    forward: bool,
    count: usize,
) -> usize {
    let len = stops.len();
    let step = count.max(1).saturating_sub(1) % len;
    let start = if forward {
        stops
            .iter()
            .position(|stop| match here {
                Some(here) => stop_key(stop) > here_key(here),
                None => true,
            })
            .unwrap_or(0)
    } else {
        stops
            .iter()
            .rposition(|stop| match here {
                Some(here) => stop_key(stop) < here_key(here),
                None => false,
            })
            .unwrap_or(len - 1)
    };
    if forward {
        (start + step) % len
    } else {
        (start + len - step) % len
    }
}

fn comment_status(stops: &[ReviewStop], index: usize) -> String {
    let stop = &stops[index];
    let total = stops.len();
    let n = index + 1;
    let several_files = stops
        .iter()
        .map(|stop| stop.file.as_path())
        .collect::<std::collections::HashSet<_>>()
        .len()
        > 1;
    let name = stop
        .file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| stop.file.display().to_string());
    match (several_files, &stop.rev) {
        (true, ReviewRev::Commit(_)) => {
            format!("Comment {n}/{total} · {name} @ {}", stop.rev.short())
        }
        (true, ReviewRev::Worktree) => format!("Comment {n}/{total} · {name}"),
        (false, ReviewRev::Commit(_)) => format!("Comment {n}/{total} @ {}", stop.rev.short()),
        (false, ReviewRev::Worktree) => format!("Comment {n}/{total}"),
    }
}

fn move_to_review_line(editor: &mut Editor, line: usize, record_jump: bool) {
    if editor.tree.try_get(editor.tree.focus).is_none() {
        return;
    }
    if record_jump {
        let (view, doc) = current!(editor);
        super::push_jump(view, doc);
    }
    let (view, doc) = current!(editor);
    let text = doc.text().slice(..);
    let line = line.min(text.len_lines().saturating_sub(1));
    let pos = text.line_to_char(line);
    doc.set_selection(view.id, helix_core::Selection::point(pos));
    let scrolloff = editor.config().scrolloff;
    let (view, doc) = current!(editor);
    view.ensure_cursor_in_view_center(doc, scrolloff);
}

/// Focus a pane that already shows `stop`. `switch` would replace the document
/// under a diff and leave the diff state describing a file it no longer shows.
fn focus_stop(editor: &mut Editor, stop: &ReviewStop) -> bool {
    let Some(view_id) = view_showing(editor, &stop.file, &stop.rev) else {
        return false;
    };
    if editor.tree.focus != view_id {
        editor.focus(view_id);
    }
    move_to_review_line(editor, stop.line, true);
    true
}

fn leave_focused_diff(editor: &mut Editor) {
    let focus = editor.tree.focus;
    if editor.diff.views.contains_key(&focus) {
        editor.close_diff_view(focus);
    }
    let focus = editor.tree.focus;
    if editor.tree.try_get(focus).is_some() && editor.diff.merge_views.contains_key(&focus) {
        editor.close_merge_view(focus);
    }
}

fn show_stop(editor: &mut Editor, stop: &ReviewStop) -> bool {
    if focus_stop(editor, stop) {
        return true;
    }

    let focus = editor.tree.focus;
    if editor.diff.views.contains_key(&focus) || editor.diff.merge_views.contains_key(&focus) {
        // The next comment is another file. Leave the diff first so the buffer
        // switch does not retarget a pane the diff still owns.
        leave_focused_diff(editor);
        if focus_stop(editor, stop) {
            return true;
        }
    }

    if editor.tree.try_get(editor.tree.focus).is_none() {
        editor.set_error("No view to show the review comment");
        return false;
    }
    // Copy the id out before switching: the document borrow cannot live across
    // `switch`, which needs the editor mutably.
    let doc_id = document_for_snapshot(editor, &stop.file, &stop.rev).map(|doc| doc.id());
    if let Some(doc_id) = doc_id {
        let current = editor.tree.get(editor.tree.focus).doc;
        let switched = current != doc_id;
        if switched {
            // `switch` already records the buffer we left.
            editor.switch(doc_id, Action::Replace);
        }
        move_to_review_line(editor, stop.line, !switched);
        return true;
    }

    if stop.rev != ReviewRev::Worktree {
        editor.set_error(format!(
            "That review comment is on {} @ {}, which is not open",
            stop.file.display(),
            stop.rev.short()
        ));
        return false;
    }

    match editor.open(&stop.file, Action::Replace) {
        Ok(_) => {
            move_to_review_line(editor, stop.line, false);
            true
        }
        Err(err) => {
            editor.set_error(format!(
                "Cannot open {} for its review comment: {err}",
                stop.file.display()
            ));
            false
        }
    }
}

/// [`show_stop`] for a picker's split actions: open the comment's file in a new
/// split rather than reusing a pane that already shows it.
fn show_stop_in_split(editor: &mut Editor, stop: &ReviewStop, action: Action) -> bool {
    let doc_id = document_for_snapshot(editor, &stop.file, &stop.rev).map(|doc| doc.id());
    if let Some(doc_id) = doc_id {
        editor.switch(doc_id, action);
    } else if stop.rev != ReviewRev::Worktree {
        editor.set_error(format!(
            "That review comment is on {} @ {}, which is not open",
            stop.file.display(),
            stop.rev.short()
        ));
        return false;
    } else if let Err(err) = editor.open(&stop.file, action) {
        editor.set_error(format!(
            "Cannot open {} for its review comment: {err}",
            stop.file.display()
        ));
        return false;
    }
    move_to_review_line(editor, stop.line, false);
    true
}

fn goto_review_comment_impl(cx: &mut Context, forward: bool) {
    let threads = threads_in_view(cx);
    if threads.is_empty() {
        cx.editor.set_error("No review comments in this file");
        return;
    }

    let line = cursor_line(cx);
    let target = if forward {
        threads
            .iter()
            .find(|(thread_line, _)| *thread_line > line)
            .or_else(|| threads.first())
    } else {
        threads
            .iter()
            .rev()
            .find(|(thread_line, _)| *thread_line < line)
            .or_else(|| threads.last())
    };
    let Some(&(target_line, target_id)) = target else {
        return;
    };

    let (view, doc) = current!(cx.editor);
    super::push_jump(view, doc);
    let text = doc.text().slice(..);
    let pos = text.line_to_char(target_line.min(text.len_lines().saturating_sub(1)));
    doc.set_selection(view.id, helix_core::Selection::point(pos));
    let scrolloff = cx.editor.config().scrolloff;
    let (view, doc) = current!(cx.editor);
    view.ensure_cursor_in_view_center(doc, scrolloff);
    // Landed on the box, as `]C` does.
    cx.editor.diff.reviews.focused = Some(target_id);

    let index = threads
        .iter()
        .position(|(thread_line, _)| *thread_line == target_line)
        .map_or(1, |index| index + 1);
    cx.editor
        .set_status(format!("Comment {index}/{}", threads.len()));
}

/// `]C` / `[C`: every review comment in the session, switching buffers.
///
/// Order is the file path, then its commits' comments before its working
/// tree's, then the line. The list wraps. A pane that already shows the
/// comment is focused. A working-tree file that is not open is opened, and a
/// commit's snapshot that is open but not shown is switched to. A diff or
/// merge pane is left only when the next comment lives in some other file.
fn goto_review_comment_across_buffers(cx: &mut Context, forward: bool) {
    if cx.editor.diff.reviews.hidden {
        cx.editor.set_error("Review comments are hidden");
        return;
    }
    let stops = review_stops(cx.editor);
    if stops.is_empty() {
        cx.editor.set_error("No review comments");
        return;
    }
    let here = identity(cx).map(|(file, rev)| Here {
        file,
        rev,
        line: cursor_line(cx),
    });
    let index = pick_stop_index(&stops, here.as_ref(), forward, cx.count());
    let stop = stops[index].clone();
    if !show_stop(cx.editor, &stop) {
        return;
    }
    // Land on the box, not just its line: the jump is asking to read that
    // thread, and making `j` stop on it first would cost a key every time.
    // Naming the thread landed on, rather than keeping an old focus, is what
    // keeps `d` from acting on some other thread that still matched.
    cx.editor.diff.reviews.focused = Some(stop.id);
    let status = comment_status(&stops, index);
    cx.editor.set_status(status);
}

pub fn goto_next_review_comment(cx: &mut Context) {
    goto_review_comment_across_buffers(cx, true);
}

pub fn goto_prev_review_comment(cx: &mut Context) {
    goto_review_comment_across_buffers(cx, false);
}

/// One row of the review comment picker.
struct CommentPick {
    stop: ReviewStop,
    collapsed: bool,
    /// Where it is, as the picker shows it: the line alone for this file,
    /// the path too when listing every file.
    location: String,
    state: String,
    /// First line of the comment that started the thread, which is what names
    /// it to the reader.
    text: String,
}

fn comment_pick(editor: &Editor, stop: ReviewStop, with_path: bool) -> Option<CommentPick> {
    let thread = editor.diff.reviews.get(stop.id)?;
    let text = thread
        .messages
        .first()
        .map(|message| message.text.as_str())
        .or(thread.draft.as_deref())
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string();

    let mut state = vec![match thread.entry_count() {
        1 => "1 entry".to_string(),
        n => format!("{n} entries"),
    }];
    if thread.is_pending() {
        state.push("draft".into());
    }
    if thread.awaiting {
        state.push("awaiting reply".into());
    }
    if thread.orphaned {
        state.push("orphaned".into());
    }
    if thread.temporary {
        state.push("this session".into());
    }

    let rev = match &stop.rev {
        ReviewRev::Commit(_) => format!(" @ {}", stop.rev.short()),
        ReviewRev::Worktree => String::new(),
    };
    let location = if with_path {
        let path = helix_stdx::path::get_relative_path(&stop.file);
        format!("{}:{}{rev}", path.display(), stop.line + 1)
    } else {
        format!("{}{rev}", stop.line + 1)
    };
    Some(CommentPick {
        collapsed: thread.collapsed,
        location,
        state: state.join(" · "),
        text,
        stop,
    })
}

/// `Space-m-R j` / `J`: pick a review comment from this file, or from every
/// file in the conversation, and land on its box as `]C` does.
///
/// The thread the cursor is on is picked out when the list opens -- the box
/// stopped on if there is one -- so the picker starts from where the reader
/// already is rather than from the top.
fn review_comment_picker(cx: &mut Context, all: bool) {
    use crate::ui::{overlay::overlaid, picker::PathOrId, Picker, PickerColumn};

    // The conversation on screen should be this branch's before it is listed.
    cx.editor.follow_review_branch();
    if cx.editor.diff.reviews.hidden {
        cx.editor.set_error("Review comments are hidden");
        return;
    }
    let here = identity(cx);
    if !all && here.is_none() {
        cx.editor
            .set_error("This buffer has no file path to list comments for");
        return;
    }
    let current = thread_at_cursor(cx);

    let stops = review_stops(cx.editor).into_iter().filter(|stop| {
        all || here
            .as_ref()
            .is_some_and(|(file, rev)| &stop.file == file && &stop.rev == rev)
    });
    let items: Vec<CommentPick> = stops
        .filter_map(|stop| comment_pick(cx.editor, stop, all))
        .collect();
    if items.is_empty() {
        cx.editor.set_error(if all {
            "No review comments"
        } else {
            "No review comments in this file"
        });
        return;
    }

    let columns = [
        PickerColumn::new("flags", |item: &CommentPick, _| {
            if item.collapsed { "+" } else { "" }.into()
        }),
        PickerColumn::new(
            if all { "location" } else { "line" },
            |item: &CommentPick, _| item.location.as_str().into(),
        ),
        PickerColumn::new("comment", |item: &CommentPick, _| item.text.as_str().into()),
        PickerColumn::new("state", |item: &CommentPick, _| item.state.as_str().into()),
    ];

    let picker = Picker::new(columns, 2, items, (), |cx, item: &CommentPick, action| {
        let stop = &item.stop;
        let shown = match action {
            Action::Replace => show_stop(cx.editor, stop),
            _ => show_stop_in_split(cx.editor, stop, action),
        };
        if shown {
            cx.editor.diff.reviews.focused = Some(stop.id);
        }
    })
    .with_preview(|editor, item: &CommentPick| {
        let stop = &item.stop;
        let target = match document_for_snapshot(editor, &stop.file, &stop.rev) {
            Some(doc) => PathOrId::Id(doc.id()),
            None if stop.rev == ReviewRev::Worktree && !is_scratch_key(&stop.file) => {
                PathOrId::Path(&stop.file)
            }
            None => return None,
        };
        Some((target, Some((stop.line, stop.line))))
    });
    let picker = match current {
        Some(id) => picker.with_pre_select(move |item: &CommentPick| item.stop.id == id),
        None => picker,
    };
    cx.push_layer(Box::new(overlaid(picker)));
}

pub fn review_comment_picker_file(cx: &mut Context) {
    review_comment_picker(cx, false);
}

pub fn review_comment_picker_all(cx: &mut Context) {
    review_comment_picker(cx, true);
}

/// Whether the cursor has stopped on the box below it.
fn is_focused(cx: &mut Context) -> bool {
    cx.editor.focused_review_thread().is_some()
}

/// Vertical motion that treats a comment box as a place the cursor can be.
///
/// Enter at the nearest end of a reply, walk its rendered rows, then carry on
/// into the code. The document cursor stays on the anchor while reading.
fn review_line_move(cx: &mut Context, down: bool) {
    let plain = |cx: &mut Context| {
        if down {
            super::move_visual_line_down(cx)
        } else {
            super::move_visual_line_up(cx)
        }
    };

    // A count means the user is travelling, not reading. Stopping at every box
    // on the way would make `10j` mean something unpredictable.
    if (cx.count.is_some() && !is_focused(cx))
        || cx.editor.mode() != helix_view::document::Mode::Normal
    {
        cx.editor.diff.reviews.focused = None;
        plain(cx);
        return;
    }

    let count = cx.count.take();
    let steps = count.map_or(1, std::num::NonZeroUsize::get);
    for i in 0..steps {
        if i > 0 && !is_focused(cx) {
            cx.count = std::num::NonZeroUsize::new(steps - i);
            plain(cx);
            break;
        }
        review_line_step(cx, down);
    }
    cx.count = count;
}

fn enter_thread(cx: &mut Context, id: ThreadId, down: bool) {
    let width = box_width(cx);
    let view_id = cx.editor.tree.focus;
    let visible = cx
        .editor
        .diff
        .reviews
        .hits
        .borrow()
        .iter()
        .filter(|hit| hit.view == view_id && hit.thread == id)
        .filter_map(|hit| hit.body)
        .fold(None, |range: Option<(usize, usize)>, row| {
            Some(match range {
                Some((first, last)) => (first.min(row), last.max(row)),
                None => (row, row),
            })
        });
    let thread = cx.editor.diff.reviews.get_mut(id).unwrap();
    let last = thread.body_rows(width).len().saturating_sub(1);
    thread.cursor = if thread.collapsed || thread.orphaned {
        0
    } else if down {
        visible.map_or(0, |(first, _)| first)
    } else {
        visible.map_or(last, |(_, last)| last)
    };
    thread.select = None;
    cx.editor.diff.reviews.focused = Some(id);
}

/// Boxes follow the first visual row, so wrapped continuation rows remain
/// ordinary code when j/k passes through the rest of their document line.
fn cursor_on_comment_anchor_row(cx: &mut Context) -> bool {
    let (view, doc) = current_ref!(cx.editor);
    let text = doc.text().slice(..);
    let pos = doc.selection(view.id).primary().cursor(text);
    let fmt = doc.text_format(view.inner_width(doc), None);
    if !fmt.soft_wrap {
        return true;
    }
    let annotations = view.text_annotations(doc, None);
    helix_core::visual_offset_from_anchor(
        text,
        text.line_to_char(text.char_to_line(pos)),
        pos,
        &fmt,
        &annotations,
        1,
    )
    .is_ok_and(|(position, _)| position.row == 0)
}

fn review_line_step(cx: &mut Context, down: bool) {
    let plain = |cx: &mut Context| {
        if down {
            super::move_visual_line_down(cx)
        } else {
            super::move_visual_line_up(cx)
        }
    };

    let on_line = if cursor_on_comment_anchor_row(cx) {
        threads_at_cursor(cx)
    } else {
        Vec::new()
    };
    let focused = cx
        .editor
        .diff
        .reviews
        .focused
        .and_then(|id| on_line.iter().position(|candidate| *candidate == id));

    if let Some(at) = focused {
        let width = box_width(cx);
        let thread = cx.editor.diff.reviews.get_mut(on_line[at]).unwrap();
        let last = if thread.collapsed || thread.orphaned {
            0
        } else {
            thread.body_rows(width).len().saturating_sub(1)
        };
        thread.cursor = thread.cursor.min(last);
        if (down && thread.cursor < last) || (!down && thread.cursor > 0) {
            thread.cursor = if down {
                thread.cursor + 1
            } else {
                thread.cursor - 1
            };
            thread.select = None;
            return;
        }
        // Boxes stacked on one line are each a stop, in the order drawn.
        let next = if down {
            on_line.get(at + 1)
        } else {
            at.checked_sub(1).and_then(|at| on_line.get(at))
        };
        if let Some(&id) = next {
            enter_thread(cx, id, down);
            return;
        }
        cx.editor.diff.reviews.focused = None;
        // Above the first reply row is its own code line; below the last is
        // the following code line.
        if down {
            let line = cursor_line(cx);
            plain(cx);
            // At EOF there is no code row below the reply. Keep the reader
            // on its last row instead of returning to the code above it.
            if cursor_line(cx) == line && cursor_on_comment_anchor_row(cx) {
                cx.editor.diff.reviews.focused = Some(on_line[at]);
            }
        }
        return;
    }

    if down {
        match on_line.first() {
            // Stop on the box without moving: the cursor stays on the line the
            // thread belongs to, which is what the box is about.
            Some(&id) => enter_thread(cx, id, true),
            None => plain(cx),
        }
    } else {
        plain(cx);
        // Landing on a line that carries a thread stops on its box, so going up
        // visits boxes as reliably as going down. The lowest box is the one
        // reached first from below.
        if cursor_on_comment_anchor_row(cx) {
            if let Some(id) = threads_at_cursor(cx).last().copied() {
                enter_thread(cx, id, false);
            }
        }
    }
}

pub fn review_line_down(cx: &mut Context) {
    review_line_move(cx, true);
}

pub fn review_line_up(cx: &mut Context) {
    review_line_move(cx, false);
}

/// `d` removes the entry being looked at when a box is focused, and otherwise
/// deletes the selection as it always does.
///
/// Unlike `c`, this requires the box to have been stopped on rather than merely
/// having the cursor on its line: it throws something away, so it should take a
/// deliberate act to reach.
pub fn review_delete_or_change(cx: &mut Context) {
    if !is_focused(cx) {
        return super::delete_selection(cx);
    }
    let Some(id) = thread_at_cursor(cx) else {
        return super::delete_selection(cx);
    };
    let index = cx
        .editor
        .diff
        .reviews
        .get(id)
        .map_or(0, |thread| thread.view_index());

    let remaining = cx.editor.diff.reviews.remove_entry(id, index);
    crate::review_agent::schedule_save();

    match remaining {
        Some(left) => cx
            .editor
            .set_status(format!("Entry deleted, {left} left in the thread")),
        None => {
            // The thread went with its last entry, so its anchor goes too.
            let doc = doc_mut!(cx.editor);
            doc.review_anchors.retain(|anchor| anchor.thread != id);
            cx.editor.diff.reviews.focused = None;
            cx.editor.set_status("Comment deleted");
        }
    }
}

/// `c` opens a reply when the cursor is on a thread, and otherwise changes the
/// selection as it always does. An unsent draft on that line is opened again
/// so it can be edited, rather than replaced by a blank box.
///
/// The cost is real: on a line carrying a thread you cannot `c` to change the
/// text, which during a review is something you might well want. `s`, `d` then
/// `i`, or moving off the line, remain.
pub fn review_comment_or_change(cx: &mut Context) {
    if thread_at_cursor(cx).is_some() {
        review_add(cx);
    } else {
        super::change_selection(cx);
    }
}

/// `]c`/`[c` inside a diff view move between that view's review comments, and
/// stay in the file. Elsewhere they keep their tree-sitter code-comment
/// meaning. `]C`/`[C` are the session-wide motion.
pub fn goto_next_comment_or_review(cx: &mut Context) {
    if cx.editor.diff.views.contains_key(&cx.editor.tree.focus) {
        goto_review_comment_impl(cx, true);
    } else {
        super::goto_next_comment(cx);
    }
}

pub fn goto_prev_comment_or_review(cx: &mut Context) {
    if cx.editor.diff.views.contains_key(&cx.editor.tree.focus) {
        goto_review_comment_impl(cx, false);
    } else {
        super::goto_prev_comment(cx);
    }
}

#[cfg(test)]
mod test {
    use std::path::PathBuf;

    use super::comment_box_ctrl_s;
    use helix_view::input::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn regression_comment_cursor_uses_display_columns_and_stays_inside_its_box() {
        use helix_core::Position;
        use helix_view::graphics::Rect;
        for (text, width) in [("界a", 3), ("e\u{301}", 1), ("🙂", 2)] {
            let mut input = super::CommentInput::new("comment".into(), None, text, |_, _, _| {});
            input.area = Rect::new(10, 5, 20, 4);
            assert_eq!(input.cursor_position(), Some(Position::new(6, 11 + width)));
            input.area = Rect::new(10, 5, 2, 1);
            assert_eq!(input.cursor_position(), Some(Position::new(5, 11)));
            input.area = Rect::default();
            assert_eq!(input.cursor_position(), None);
        }
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent { code, modifiers }
    }

    #[test]
    fn ctrl_s_saves_and_ctrl_shift_s_sends() {
        use KeyCode::Char;
        use KeyModifiers as M;

        assert_eq!(
            comment_box_ctrl_s(key(Char('s'), M::CONTROL)),
            Some(false),
            "Ctrl-S saves a draft"
        );
        assert_eq!(
            comment_box_ctrl_s(key(Char('\u{13}'), M::CONTROL)),
            Some(false),
            "ASCII DC3 (legacy Ctrl-S) saves a draft"
        );

        // How the keymap stores C-S-s after FromStr normalisation.
        assert_eq!(
            comment_box_ctrl_s(key(Char('S'), M::CONTROL)),
            Some(true),
            "Control+'S' is Ctrl-Shift-S"
        );
        // How a terminal often reports the same chord, shift bit still set.
        assert_eq!(
            comment_box_ctrl_s(key(Char('s'), M::CONTROL | M::SHIFT)),
            Some(true),
            "Control+Shift+'s' sends"
        );
        assert_eq!(
            comment_box_ctrl_s(key(Char('S'), M::CONTROL | M::SHIFT)),
            Some(true),
            "Control+Shift+'S' sends"
        );

        assert_eq!(comment_box_ctrl_s(key(Char('s'), M::NONE)), None);
        assert_eq!(comment_box_ctrl_s(key(Char('x'), M::CONTROL)), None);
    }

    #[test]
    fn delete_word_backward_takes_one_word_or_punctuation_run() {
        let mut input =
            super::CommentInput::new(String::new(), None, "fix  foo.bar  ", |_, _, _| {});
        input.delete_word_backward();
        assert_eq!(input.text(), "fix  foo.");
        input.delete_word_backward();
        assert_eq!(input.text(), "fix  foo");
        input.delete_word_backward();
        assert_eq!(input.text(), "fix  ");
        input.delete_word_backward();
        assert_eq!(input.text(), "");
        assert_eq!(input.col, 0);

        // At the start of a line it joins onto the previous one.
        let mut input = super::CommentInput::new(String::new(), None, "one\n", |_, _, _| {});
        input.delete_word_backward();
        assert_eq!((input.text().as_str(), input.row, input.col), ("one", 0, 3));

        // Mid-line, only what is left of the caret goes.
        let mut input = super::CommentInput::new(String::new(), None, "ünï cödé", |_, _, _| {});
        input.col = 3;
        input.delete_word_backward();
        assert_eq!((input.text().as_str(), input.col), (" cödé", 0));
    }

    #[test]
    fn delete_and_delete_word_forward_remove_ahead_of_caret() {
        let mut input = super::CommentInput::new(String::new(), None, "ünï\nnext", |_, _, _| {});
        input.row = 0;
        input.col = 1;
        input.delete();
        assert_eq!((input.text().as_str(), input.row, input.col), ("üï\nnext", 0, 1));

        // At the end of a line, Delete joins the next line onto the current one.
        input.col = 2;
        input.delete();
        assert_eq!((input.text().as_str(), input.row, input.col), ("üïnext", 0, 2));

        // At the end of the last line, Delete is a no-op.
        input.col = 6;
        input.delete();
        assert_eq!((input.text().as_str(), input.col), ("üïnext", 6));

        // Ctrl-Delete removes leading whitespace + one word or punctuation run.
        let mut input =
            super::CommentInput::new(String::new(), None, "  foo.bar  baz", |_, _, _| {});
        input.col = 0;
        input.delete_word_forward();
        assert_eq!((input.text().as_str(), input.col), (".bar  baz", 0));
        input.delete_word_forward();
        assert_eq!((input.text().as_str(), input.col), ("bar  baz", 0));
        input.delete_word_forward();
        assert_eq!((input.text().as_str(), input.col), ("  baz", 0));
        input.delete_word_forward();
        assert_eq!((input.text().as_str(), input.col), ("", 0));

        // At the end of a line, Ctrl-Delete joins with the next line.
        let mut input = super::CommentInput::new(String::new(), None, "one\ntwo", |_, _, _| {});
        input.row = 0;
        input.col = 3;
        input.delete_word_forward();
        assert_eq!((input.text().as_str(), input.row, input.col), ("onetwo", 0, 3));
    }

    #[test]
    fn comment_input_wraps_long_lines_and_navigates_visual_rows() {
        use helix_core::Position;
        use helix_view::graphics::Rect;

        let mut input = super::CommentInput::new(
            "comment".into(),
            None,
            "hello world again\nsecond",
            |_, _, _| {},
        );
        // body_width = 10 (area width 11 minus 1 for marker)
        let rows: Vec<String> = input
            .wrapped_rows(10)
            .into_iter()
            .map(|seg| input.lines[seg.line][seg.byte_start..seg.byte_end].to_string())
            .collect();
        assert_eq!(rows, vec!["hello ", "world ", "again", "second"]);
        assert_eq!(
            super::CommentInput::wrapped_row_count(&input.text(), 10),
            rows.len()
        );

        // Cursor at end of "second" (visual row 3, col 6).
        input.area = Rect::new(0, 0, 11, 5);
        assert_eq!(input.cursor_position(), Some(Position::new(4, 7)));

        // Move up into "again" (visual row 2), then "world " (visual row 1), then "hello ".
        input.move_vertical(-1, 10);
        assert_eq!((input.row, input.col), (0, 17)); // end of "again" (len 5 <= target 6)
        assert_eq!(input.cursor_position(), Some(Position::new(3, 6)));

        input.move_vertical(-1, 10);
        assert_eq!((input.row, input.col), (0, 11)); // "world " at offset 5
        assert_eq!(input.cursor_position(), Some(Position::new(2, 6)));

        input.move_vertical(-1, 10);
        assert_eq!((input.row, input.col), (0, 5)); // "hello " at offset 5
        assert_eq!(input.cursor_position(), Some(Position::new(1, 6)));

        // Single word longer than body_width hard-wraps without dropping chars.
        let long = super::CommentInput::new(String::new(), None, "abcdefghijk", |_, _, _| {});
        let hard_rows: Vec<String> = long
            .wrapped_rows(5)
            .into_iter()
            .map(|seg| long.lines[seg.line][seg.byte_start..seg.byte_end].to_string())
            .collect();
        assert_eq!(hard_rows, vec!["abcde", "fghij", "k"]);

        // Combining mark stays attached to a wide base char even at width 1.
        let combining = super::CommentInput::new(String::new(), None, "界\u{301}a", |_, _, _| {});
        let combining_rows: Vec<String> = combining
            .wrapped_rows(1)
            .into_iter()
            .map(|seg| combining.lines[seg.line][seg.byte_start..seg.byte_end].to_string())
            .collect();
        assert_eq!(combining_rows, vec!["界\u{301}", "a"]);

        // Pasting long text wraps across visual rows and tracks cursor at the end.
        let mut pasted = super::CommentInput::new(String::new(), None, "", |_, _, _| {});
        pasted.area = Rect::new(0, 0, 11, 5);
        pasted.paste("alpha beta gamma");
        let pasted_rows: Vec<String> = pasted
            .wrapped_rows(10)
            .into_iter()
            .map(|seg| pasted.lines[seg.line][seg.byte_start..seg.byte_end].to_string())
            .collect();
        assert_eq!(pasted_rows, vec!["alpha ", "beta gamma"]);
        assert_eq!(pasted.cursor_position(), Some(Position::new(2, 10)));
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn stop(file: &str, rev: super::ReviewRev, line: usize) -> super::ReviewStop {
        let id = super::ThreadId(line as u32 + u32::from(rev == super::ReviewRev::Worktree));
        super::ReviewStop {
            file: PathBuf::from(file),
            rev,
            line,
            id,
        }
    }

    fn here(file: &str, rev: super::ReviewRev, line: usize) -> super::Here {
        super::Here {
            file: PathBuf::from(file),
            rev,
            line,
        }
    }

    #[test]
    fn review_stops_walk_files_in_path_order_and_wrap() {
        use super::pick_stop_index;
        use super::ReviewRev::{Commit, Worktree};

        let stops = vec![
            stop("a.rs", Worktree, 1),
            stop("a.rs", Worktree, 8),
            stop("b.rs", Worktree, 0),
        ];
        let on_second = here("a.rs", Worktree, 8);
        assert_eq!(pick_stop_index(&stops, Some(&on_second), true, 1), 2);
        assert_eq!(
            pick_stop_index(&stops, Some(&on_second), true, 2),
            0,
            "a count wraps to the first comment"
        );
        let on_first = here("a.rs", Worktree, 1);
        assert_eq!(pick_stop_index(&stops, Some(&on_first), false, 1), 2);
        let on_beta = here("b.rs", Worktree, 0);
        assert_eq!(pick_stop_index(&stops, Some(&on_beta), false, 1), 1);

        // A file's comments on a commit come before those on its working tree,
        // so [C from the first working-tree comment lands on the commit's. ]C
        // wraps back to it once the working tree's run out.
        let with_commit = vec![
            stop("a.rs", Commit(SHA.into()), 3),
            stop("a.rs", Worktree, 1),
        ];
        let on_worktree = here("a.rs", Worktree, 1);
        assert_eq!(
            pick_stop_index(&with_commit, Some(&on_worktree), false, 1),
            0
        );
        assert_eq!(
            pick_stop_index(&with_commit, Some(&on_worktree), true, 1),
            0
        );
        let on_commit = here("a.rs", Commit(SHA.into()), 3);
        assert_eq!(pick_stop_index(&with_commit, Some(&on_commit), true, 1), 1);

        assert_eq!(pick_stop_index(&stops, None, true, 1), 0);
        assert_eq!(pick_stop_index(&stops, None, false, 1), 2);
    }

    mod box_targets {
        use std::path::{Path, PathBuf};

        use helix_core::Position;
        use helix_view::annotations::rows::CommentLink;

        use super::super::{box_target, resolve_target, split_target, BoxTarget};

        /// Anything with an extension counts as a file, so the tests do not
        /// need one on disk.
        fn fake(text: &str) -> Option<BoxTarget> {
            let (path, pos) = split_target(text);
            let is_file = path.extension().is_some();
            is_file.then_some(BoxTarget::File(path, pos))
        }

        fn file(path: &str, line: usize, col: usize) -> Option<BoxTarget> {
            Some(BoxTarget::File(
                PathBuf::from(path),
                Position::new(line, col),
            ))
        }

        fn rows(rows: &[&str]) -> Vec<String> {
            rows.iter().map(|row| row.to_string()).collect()
        }

        #[test]
        fn a_path_with_its_line_is_found_inside_brackets() {
            let rows = rows(&["is a helper (/data/x/test_hdas.py:162) that saves"]);
            let col = rows[0].find("test").unwrap();
            assert_eq!(
                box_target(&rows, &[], 0, col, 80, fake),
                file("/data/x/test_hdas.py", 161, 0)
            );
        }

        #[test]
        fn the_column_picks_between_paths_and_a_word_is_not_a_path() {
            let rows = rows(&["a.rs:1:4 and b.rs:2"]);
            let on_b = rows[0].find("b.rs").unwrap() + 1;
            assert_eq!(
                box_target(&rows, &[], 0, on_b, 80, fake),
                file("b.rs", 1, 0)
            );
            // Not on either: the first path on the row, never the word `and`.
            let on_and = rows[0].find("and").unwrap();
            assert_eq!(
                box_target(&rows, &[], 0, on_and, 80, fake),
                file("a.rs", 0, 3)
            );
        }

        #[test]
        fn a_link_under_the_cursor_wins_over_the_text() {
            let rows = rows(&["see the helper here.rs:3"]);
            let links = [CommentLink {
                start: 4,
                end: 14,
                dest: "/abs/foo.py#L12".into(),
            }];
            assert_eq!(
                box_target(&rows, &links, 0, 6, 80, fake),
                file("/abs/foo.py", 11, 0)
            );
            // Off the link, the text is searched as usual.
            assert_eq!(
                box_target(&rows, &links, 0, 20, 80, fake),
                file("here.rs", 2, 0)
            );
        }

        #[test]
        fn a_path_broken_across_full_rows_is_joined() {
            let rows = rows(&["see /very/long/pa", "th/file.rs:3 ok"]);
            assert_eq!(
                box_target(&rows, &[], 0, 8, 17, fake),
                file("/very/long/path/file.rs", 2, 0)
            );
            // A row that stops short was wrapped at a space, so it is not joined.
            assert_eq!(box_target(&rows, &[], 0, 8, 40, fake), None);
        }

        #[test]
        fn prose_punctuation_is_not_part_of_the_path() {
            let rows = rows(&["open foo.rs, then bar.rs."]);
            assert_eq!(box_target(&rows, &[], 0, 6, 80, fake), file("foo.rs", 0, 0));
            let on_bar = rows[0].find("bar").unwrap();
            assert_eq!(
                box_target(&rows, &[], 0, on_bar, 80, fake),
                file("bar.rs", 0, 0)
            );
        }

        #[test]
        fn a_relative_path_resolves_against_the_reviewed_files_directory() {
            let dir = tempfile::tempdir().unwrap();
            let dir = helix_stdx::path::canonicalize(dir.path());
            std::fs::write(dir.join("near.py"), "x\ny\n").unwrap();

            assert_eq!(
                resolve_target("near.py:2", Some(&dir)),
                Some(BoxTarget::File(dir.join("near.py"), Position::new(1, 0)))
            );
            assert_eq!(resolve_target("missing.py:2", Some(&dir)), None);
            assert_eq!(
                resolve_target("near.py", Some(Path::new("/nonexistent"))),
                None
            );
        }
    }
}
