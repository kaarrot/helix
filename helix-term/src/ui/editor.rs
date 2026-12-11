use super::diff;

use crate::{
    commands::{self, OnKeyCallback, OnKeyCallbackKind},
    compositor::{Callback, Component, Context, Event, EventResult},
    ctrl,
    events::{OnModeSwitch, PostCommand},
    handlers::completion::CompletionItem,
    key,
    keymap::{KeyTrie, KeyTrieNode, KeymapResult, Keymaps},
    ui::{
        document::{render_document, LinePos, TextRenderer},
        statusline,
        text_decorations::{self, Decoration, DecorationManager, InlineDiagnostics},
        Completion, ProgressSpinners, PromptEvent,
    },
};

use helix_core::{
    diagnostic::NumberOrString,
    doc_formatter::{DocumentFormatter, TextFormat},
    graphemes::{next_grapheme_boundary, prev_grapheme_boundary},
    movement::Direction,
    syntax::{self, OverlayHighlights},
    text_annotations::TextAnnotations,
    unicode::width::UnicodeWidthStr,
    visual_offset_from_block, Change, Position, Range, Selection, Transaction,
};
use helix_view::{
    annotations::diagnostics::DiagnosticFilter,
    document::Mode,
    editor::{CompleteAction, CursorShapeConfig},
    graphics::{Color, CursorKind, Modifier, Rect, Style},
    input::{KeyEvent, MouseButton, MouseEvent, MouseEventKind},
    keyboard::{KeyCode, KeyModifiers},
    Document, Editor, Theme, View,
};
use std::{
    mem::take,
    num::NonZeroUsize,
    ops,
    rc::Rc,
    time::{Duration, Instant},
};

use tui::{buffer::Buffer as Surface, text::Span};

/// Max gap between two left clicks at the same cell for them to count as a double-click.
const DOUBLE_CLICK_TIMEOUT: Duration = Duration::from_millis(400);

pub struct EditorView {
    pub keymaps: Keymaps,
    on_next_key: Option<(OnKeyCallback, OnKeyCallbackKind)>,
    pseudo_pending: Vec<KeyEvent>,
    pub(crate) last_insert: (commands::MappableCommand, Vec<InsertEvent>),
    pub(crate) completion: Option<Completion>,
    statusline_completion_mouse_down: Option<usize>,
    popup_completion_mouse_down: Option<usize>,
    /// Position and time of the last left click, used to detect double-clicks.
    last_left_click: Option<(u16, u16, Instant)>,
    spinners: ProgressSpinners,
    /// Tracks if the terminal window is focused by reaction to terminal focus events
    terminal_focused: bool,
    /// The sticky debug menu, set aside while the debug console is on screen so
    /// normal editing and navigation keys work in both the console and the
    /// source, and put back once the console is hidden.
    parked_sticky: Option<KeyTrieNode>,
    /// Whether the debug console was visible on screen at the last look, to tell
    /// opening and hiding from a sticky menu entered while it is open.
    console_was_visible: bool,
    /// Whether the debug console had focus at the last look, so a sticky menu
    /// opened in the source is set aside when focus moves back into the console.
    console_had_focus: bool,
    /// Temporarily suspends the debug menu for an ordinary window command.
    window_sticky: Option<KeyTrieNode>,
}

#[derive(Debug, Clone)]
pub enum InsertEvent {
    Key(KeyEvent),
    CompletionApply {
        trigger_offset: usize,
        changes: Vec<Change>,
    },
    TriggerCompletion,
    RequestCompletion,
}

fn request_full_redraw(compositor: &mut crate::compositor::Compositor, _cx: &mut Context) {
    compositor.need_full_redraw();
}

fn full_redraw_callback() -> Callback {
    Box::new(request_full_redraw)
}

impl EditorView {
    pub fn new(keymaps: Keymaps) -> Self {
        Self {
            keymaps,
            on_next_key: None,
            pseudo_pending: Vec::new(),
            last_insert: (commands::MappableCommand::normal_mode, Vec::new()),
            completion: None,
            statusline_completion_mouse_down: None,
            popup_completion_mouse_down: None,
            last_left_click: None,
            spinners: ProgressSpinners::default(),
            terminal_focused: true,
            parked_sticky: None,
            console_was_visible: false,
            console_had_focus: false,
            window_sticky: None,
        }
    }

    pub fn spinners_mut(&mut self) -> &mut ProgressSpinners {
        &mut self.spinners
    }

    fn update_virtual_rows(editor: &Editor, doc: &Document, view: &View) {
        let theme = &editor.theme;
        // One plan drives everything: `text_annotations` reserves the rows from
        // it, the decoration below paints them, and the coordinate maths reads
        // the same plan back, so a click lands where the row was drawn. It is
        // published before cursor placement, including when a reply arrives or
        // the pane is resized between input events.
        // Agent replies are laid out with the markdown preview renderer. The
        // source is not written back, so the reply stays read-only; delete
        // still removes the entry.
        let syn_loader = editor.syn_loader.clone();
        let mut layout_agent = |text: &str, width: usize| {
            crate::ui::layout_agent_markdown(text, width, theme, syn_loader.clone())
        };
        let virtual_row_plan = view.virtual_row_plan(
            doc,
            &editor.diff.views,
            &editor.documents,
            &editor.tree,
            &editor.diff.reviews,
            crate::review_agent::spinner_frame(),
            Some(&mut layout_agent),
        );
        *view.virtual_rows.borrow_mut() =
            virtual_row_plan.map(|plan| helix_view::view::CachedVirtualRows {
                doc_id: doc.id(),
                plan,
            });
    }

    pub fn render_view(
        &self,
        editor: &Editor,
        doc: &Document,
        view: &View,
        viewport: Rect,
        surface: &mut Surface,
        is_focused: bool,
    ) {
        let inner = view.inner_area(doc);
        let area = view.area;
        let theme = &editor.theme;
        let config = editor.config();
        let view_offset = doc.view_offset(view.id);
        let virtual_row_plan = view
            .virtual_rows
            .borrow()
            .as_ref()
            .map(|cached| cached.plan.clone());

        let loader = editor.syn_loader.load();
        let text_annotations = view.text_annotations(doc, Some(theme));
        let mut decorations = DecorationManager::default();

        if let Some(plan) = &virtual_row_plan {
            decorations.add_decoration(diff::VirtualRowDecoration::new(
                plan.clone(),
                area,
                theme,
                view.id,
                editor.diff.reviews.hits.clone(),
            ));
        }

        if is_focused && config.cursorline.from_mode(editor.mode) {
            decorations.add_decoration(Self::cursorline(doc, view, theme));
        }

        if is_focused && config.cursorcolumn {
            Self::highlight_cursorcolumn(doc, view, surface, theme, inner, &text_annotations);
        }

        // A line `peek_file_line` showed here from another view; once this view
        // has focus its cursor marks it.
        if let Some(line) = editor.peeked_line(view, doc).filter(|_| !is_focused) {
            let style = Self::line_highlight(theme, "ui.highlight");
            decorations.add_decoration(Self::line_decoration(inner, line, style));
        }

        // The line execution is stopped on, in its own file only.
        if let Some(line) = editor.dap_frame_line(doc) {
            let style = Self::line_highlight(theme, "ui.highlight.frameline");
            decorations.add_decoration(Self::line_decoration(inner, line, style));
        }

        let text_lines = view.estimate_doc_lines_in_view(doc);
        let text_height = inner.height;
        let syntax_highlighter = Self::doc_syntax_highlighter(
            doc,
            view_offset.anchor,
            text_height,
            inner.width,
            view_offset.horizontal_offset,
            doc.folds(view.id),
            &loader,
        );
        let mut overlays = Vec::new();

        overlays.push(Self::overlay_syntax_highlights(
            doc,
            view_offset.anchor,
            text_height,
            inner.width,
            view_offset.horizontal_offset,
            &text_annotations,
        ));

        if doc
            .language_config()
            .and_then(|config| config.rainbow_brackets)
            .unwrap_or(config.rainbow_brackets)
        {
            if let Some(overlay) = Self::doc_rainbow_highlights(
                doc,
                view_offset.anchor,
                text_height,
                inner.width,
                view_offset.horizontal_offset,
                doc.folds(view.id),
                theme,
                &loader,
            ) {
                overlays.push(overlay);
            }
        }

        Self::doc_diagnostics_highlights_into(doc, theme, &mut overlays);
        diff::char_diff_highlights_into(
            doc,
            view.id,
            theme,
            view_offset.anchor,
            text_lines,
            &mut overlays,
        );

        if is_focused {
            if let Some(tabstops) = Self::tabstop_highlights(doc, theme) {
                overlays.push(tabstops);
            }
            if editor.focused_review_thread().is_none() {
                overlays.push(Self::doc_selection_highlights(
                    editor.mode(),
                    doc,
                    view,
                    theme,
                    &config.cursor_shape,
                    self.terminal_focused,
                ));
            }
            if let Some(overlay) = Self::highlight_focused_view_elements(view, doc, theme) {
                overlays.push(overlay);
            }
        }

        let gutter_overflow = view.gutter_offset(doc) == 0;
        if !gutter_overflow {
            Self::render_gutter(
                editor,
                doc,
                view,
                view.area,
                theme,
                is_focused & self.terminal_focused,
                &mut decorations,
            );
        }

        Self::render_rulers(editor, doc, view, inner, surface, theme);

        let primary_cursor = doc
            .selection(view.id)
            .primary()
            .cursor(doc.text().slice(..));
        if is_focused {
            decorations.add_decoration(text_decorations::Cursor {
                cache: &editor.cursor_cache,
                primary_cursor,
            });
        }
        let width = view.inner_width(doc);
        let config = doc.config.load();
        let enable_cursor_line = view
            .diagnostics_handler
            .show_cursorline_diagnostics(doc, view.id);
        let inline_diagnostic_config = config.inline_diagnostics.prepare(width, enable_cursor_line);
        decorations.add_decoration(InlineDiagnostics::new(
            doc,
            theme,
            primary_cursor,
            inline_diagnostic_config,
            config.end_of_line_diagnostics,
        ));

        render_document(
            surface,
            inner,
            doc,
            view_offset,
            &text_annotations,
            syntax_highlighter,
            overlays,
            theme,
            decorations,
        );

        // if we're not at the edge of the screen, draw a right border
        if viewport.right() != view.area.right() {
            let x = area.right();
            let border_style = theme.get("ui.window");
            for y in area.top()..area.bottom() {
                surface[(x, y)]
                    .set_symbol(tui::symbols::line::VERTICAL)
                    //.set_symbol(" ")
                    .set_style(border_style);
            }
        }

        if config.inline_diagnostics.disabled()
            && config.end_of_line_diagnostics == DiagnosticFilter::Disable
        {
            Self::render_diagnostics(doc, view, inner, surface, theme);
        }

        let statusline_height = if is_focused {
            view.statusline_height.max(1)
        } else {
            1
        };
        let statusline_area = statusline::area_for_view(view, statusline_height);

        let mut context = statusline::RenderContext::new(
            editor,
            doc,
            view,
            is_focused,
            &self.spinners,
            self.completion.as_ref(),
        );

        statusline::render(&mut context, statusline_area, surface);
    }

    pub fn render_rulers(
        editor: &Editor,
        doc: &Document,
        view: &View,
        viewport: Rect,
        surface: &mut Surface,
        theme: &Theme,
    ) {
        let editor_rulers = &editor.config().rulers;
        let ruler_theme = theme
            .try_get("ui.virtual.ruler")
            .unwrap_or_else(|| Style::default().bg(Color::Red));

        let rulers = doc
            .language_config()
            .and_then(|config| config.rulers.as_ref())
            .unwrap_or(editor_rulers);

        let view_offset = doc.view_offset(view.id);

        rulers
            .iter()
            // View might be horizontally scrolled, convert from absolute distance
            // from the 1st column to relative distance from left of viewport
            .filter_map(|ruler| ruler.checked_sub(1 + view_offset.horizontal_offset as u16))
            .filter(|ruler| ruler < &viewport.width)
            .map(|ruler| viewport.clip_left(ruler).with_width(1))
            .for_each(|area| surface.set_style(area, ruler_theme))
    }

    /// Chars a rendered column can consume, generously over-estimated: a column holds at
    /// least one char, but a grapheme cluster of combining marks can be many.
    const MAX_CHARS_PER_COLUMN: usize = 16;

    /// The range of the document a frame can possibly display, as bytes.
    ///
    /// Measured in document lines this would be `O(length of the longest visible line)` --
    /// a single multi-megabyte line means handing the entire line to tree-sitter, the
    /// rainbow query and the overlay collector on *every frame*, no matter how small the
    /// viewport. So the range is additionally clamped by how many chars can be on screen.
    ///
    /// The consequence, when one enormous line fills the viewport, is that document lines
    /// below it can lose syntax colour. That only arises once a single line already
    /// exhausts a whole screen's worth of characters.
    fn viewport_byte_range(
        text: helix_core::RopeSlice,
        anchor: usize,
        height: u16,
        width: u16,
        horizontal_offset: usize,
        text_fmt: &TextFormat,
        folds: &[helix_core::fold::Fold],
    ) -> std::ops::Range<usize> {
        // The renderer formats from the start of the anchor's block, so highlights have to
        // be available from there -- not merely from the anchor.
        let start_char = DocumentFormatter::block_start(text, text_fmt, anchor);
        let row = text.char_to_line(start_char);

        // Calculate viewport byte ranges:
        // Saturating subs to make it inclusive zero indexing.
        let last_line = text.len_lines().saturating_sub(1);
        let doc_lines = helix_core::fold::lines_for_rows(folds, text, row, height as usize);
        let last_visible_line = row
            .saturating_add(doc_lines)
            .saturating_sub(1)
            .min(last_line);
        let start = text.char_to_byte(start_char);

        // With soft wrap off the renderer walks each line up to the clip column, so the
        // horizontal offset counts too.
        let visible_chars = (horizontal_offset + width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(Self::MAX_CHARS_PER_COLUMN)
            .saturating_add(anchor - start_char);
        let mut end_char = start_char
            .saturating_add(visible_chars)
            .min(text.len_chars());
        let line_end = text.line_to_char(last_visible_line + 1);
        // Concealed characters consume no screen columns. Add them back to
        // the budget so highlights extend through every visible line below.
        for fold in folds.iter().filter(|fold| fold.end > start_char) {
            if fold.start > end_char || fold.start >= line_end {
                break;
            }
            end_char = end_char
                .saturating_add(fold.end - fold.start.max(start_char))
                .min(text.len_chars());
        }
        let end = text
            .line_to_byte(last_visible_line + 1)
            .min(text.char_to_byte(end_char));

        start..end
    }

    /// Get the syntax highlighter for a document in a view represented by the first line
    /// and column (`offset`) and the last line. This is done instead of using a view
    /// directly to enable rendering syntax highlighted docs anywhere (eg. picker preview)
    pub fn doc_syntax_highlighter<'editor>(
        doc: &'editor Document,
        anchor: usize,
        height: u16,
        width: u16,
        horizontal_offset: usize,
        folds: &[helix_core::fold::Fold],
        loader: &'editor syntax::Loader,
    ) -> Option<syntax::Highlighter<'editor>> {
        let syntax = doc.syntax()?;
        let text = doc.text().slice(..);
        let text_fmt = doc.text_format(width, None);
        let range = Self::viewport_byte_range(
            text,
            anchor,
            height,
            width,
            horizontal_offset,
            &text_fmt,
            folds,
        );
        let range = range.start as u32..range.end as u32;

        let highlighter = syntax.highlighter(text, loader, range);
        Some(highlighter)
    }

    pub fn overlay_syntax_highlights(
        doc: &Document,
        anchor: usize,
        height: u16,
        width: u16,
        horizontal_offset: usize,
        text_annotations: &TextAnnotations,
    ) -> OverlayHighlights {
        let text = doc.text().slice(..);
        let text_fmt = doc.text_format(width, None);

        let mut range = Self::viewport_byte_range(
            text,
            anchor,
            height,
            width,
            horizontal_offset,
            &text_fmt,
            text_annotations.folds(),
        );
        range = text.byte_to_char(range.start)..text.byte_to_char(range.end);

        text_annotations.collect_overlay_highlights(range)
    }

    pub fn doc_rainbow_highlights(
        doc: &Document,
        anchor: usize,
        height: u16,
        width: u16,
        horizontal_offset: usize,
        folds: &[helix_core::fold::Fold],
        theme: &Theme,
        loader: &syntax::Loader,
    ) -> Option<OverlayHighlights> {
        let syntax = doc.syntax()?;
        let text = doc.text().slice(..);
        let text_fmt = doc.text_format(width, None);
        let visible_range = Self::viewport_byte_range(
            text,
            anchor,
            height,
            width,
            horizontal_offset,
            &text_fmt,
            folds,
        );
        let start = syntax::child_for_byte_range(
            &syntax.tree().root_node(),
            visible_range.start as u32..visible_range.end as u32,
        )
        .map_or(visible_range.start as u32, |node| node.start_byte());
        let range = start..visible_range.end as u32;

        Some(syntax.rainbow_highlights(text, theme.rainbow_length(), loader, range))
    }

    /// Get highlight spans for document diagnostics
    pub fn doc_diagnostics_highlights_into(
        doc: &Document,
        theme: &Theme,
        overlay_highlights: &mut Vec<OverlayHighlights>,
    ) {
        use helix_core::diagnostic::{DiagnosticTag, Range, Severity};

        // Without this, a document with no diagnostics still pays six theme lookups and
        // seven `Vec` allocations on every frame. `Overlay::new` discards empty
        // `OverlayHighlights`, so returning early here is behaviour preserving.
        if doc.diagnostics().is_empty() {
            return;
        }

        let get_scope_of = |scope| {
            theme
                .find_highlight_exact(scope)
                // get one of the themes below as fallback values
                .or_else(|| theme.find_highlight_exact("diagnostic"))
                .or_else(|| theme.find_highlight_exact("ui.cursor"))
                .or_else(|| theme.find_highlight_exact("ui.selection"))
                .expect(
                    "at least one of the following scopes must be defined in the theme: `diagnostic`, `ui.cursor`, or `ui.selection`",
                )
        };

        // Diagnostic tags
        let unnecessary = theme.find_highlight_exact("diagnostic.unnecessary");
        let deprecated = theme.find_highlight_exact("diagnostic.deprecated");

        let mut default_vec = Vec::new();
        let mut info_vec = Vec::new();
        let mut hint_vec = Vec::new();
        let mut warning_vec = Vec::new();
        let mut error_vec = Vec::new();
        let mut unnecessary_vec = Vec::new();
        let mut deprecated_vec = Vec::new();

        let push_diagnostic = |vec: &mut Vec<ops::Range<usize>>, range: Range| {
            // If any diagnostic overlaps ranges with the prior diagnostic,
            // merge the two together. Otherwise push a new span.
            match vec.last_mut() {
                Some(existing_range) if range.start <= existing_range.end => {
                    // This branch merges overlapping diagnostics, assuming that the current
                    // diagnostic starts on range.start or later. If this assertion fails,
                    // we will discard some part of `diagnostic`. This implies that
                    // `doc.diagnostics()` is not sorted by `diagnostic.range`.
                    debug_assert!(existing_range.start <= range.start);
                    existing_range.end = range.end.max(existing_range.end)
                }
                _ => vec.push(range.start..range.end),
            }
        };

        for diagnostic in doc.diagnostics() {
            // Separate diagnostics into different Vecs by severity.
            let vec = match diagnostic.severity {
                Some(Severity::Info) => &mut info_vec,
                Some(Severity::Hint) => &mut hint_vec,
                Some(Severity::Warning) => &mut warning_vec,
                Some(Severity::Error) => &mut error_vec,
                _ => &mut default_vec,
            };

            // If the diagnostic has tags and a non-warning/error severity, skip rendering
            // the diagnostic as info/hint/default and only render it as unnecessary/deprecated
            // instead. For warning/error diagnostics, render both the severity highlight and
            // the tag highlight.
            if diagnostic.tags.is_empty()
                || matches!(
                    diagnostic.severity,
                    Some(Severity::Warning | Severity::Error)
                )
            {
                push_diagnostic(vec, diagnostic.range);
            }

            for tag in &diagnostic.tags {
                match tag {
                    DiagnosticTag::Unnecessary => {
                        if unnecessary.is_some() {
                            push_diagnostic(&mut unnecessary_vec, diagnostic.range)
                        }
                    }
                    DiagnosticTag::Deprecated => {
                        if deprecated.is_some() {
                            push_diagnostic(&mut deprecated_vec, diagnostic.range)
                        }
                    }
                }
            }
        }

        overlay_highlights.push(OverlayHighlights::Homogeneous {
            highlight: get_scope_of("diagnostic"),
            ranges: default_vec,
        });
        if let Some(highlight) = unnecessary {
            overlay_highlights.push(OverlayHighlights::Homogeneous {
                highlight,
                ranges: unnecessary_vec,
            });
        }
        if let Some(highlight) = deprecated {
            overlay_highlights.push(OverlayHighlights::Homogeneous {
                highlight,
                ranges: deprecated_vec,
            });
        }
        overlay_highlights.extend([
            OverlayHighlights::Homogeneous {
                highlight: get_scope_of("diagnostic.info"),
                ranges: info_vec,
            },
            OverlayHighlights::Homogeneous {
                highlight: get_scope_of("diagnostic.hint"),
                ranges: hint_vec,
            },
            OverlayHighlights::Homogeneous {
                highlight: get_scope_of("diagnostic.warning"),
                ranges: warning_vec,
            },
            OverlayHighlights::Homogeneous {
                highlight: get_scope_of("diagnostic.error"),
                ranges: error_vec,
            },
        ]);
    }

    /// Get highlight spans for selections in a document view.
    pub fn doc_selection_highlights(
        mode: Mode,
        doc: &Document,
        view: &View,
        theme: &Theme,
        cursor_shape_config: &CursorShapeConfig,
        is_terminal_focused: bool,
    ) -> OverlayHighlights {
        let text = doc.text().slice(..);
        let selection = doc.selection(view.id);
        let primary_idx = selection.primary_index();

        let cursorkind = cursor_shape_config.from_mode(mode);
        let cursor_is_block = cursorkind == CursorKind::Block;

        let selection_scope = theme
            .find_highlight_exact("ui.selection")
            .expect("could not find `ui.selection` scope in the theme!");
        let primary_selection_scope = theme
            .find_highlight_exact("ui.selection.primary")
            .unwrap_or(selection_scope);

        let base_cursor_scope = theme
            .find_highlight_exact("ui.cursor")
            .unwrap_or(selection_scope);
        let base_primary_cursor_scope = theme
            .find_highlight("ui.cursor.primary")
            .unwrap_or(base_cursor_scope);

        let cursor_scope = match mode {
            Mode::Insert => theme.find_highlight_exact("ui.cursor.insert"),
            Mode::Select => theme.find_highlight_exact("ui.cursor.select"),
            Mode::Normal => theme.find_highlight_exact("ui.cursor.normal"),
        }
        .unwrap_or(base_cursor_scope);

        let primary_cursor_scope = match mode {
            Mode::Insert => theme.find_highlight_exact("ui.cursor.primary.insert"),
            Mode::Select => theme.find_highlight_exact("ui.cursor.primary.select"),
            Mode::Normal => theme.find_highlight_exact("ui.cursor.primary.normal"),
        }
        .unwrap_or(base_primary_cursor_scope);

        let mut spans = Vec::new();
        for (i, range) in selection.iter().enumerate() {
            let selection_is_primary = i == primary_idx;
            let (cursor_scope, selection_scope) = if selection_is_primary {
                (primary_cursor_scope, primary_selection_scope)
            } else {
                (cursor_scope, selection_scope)
            };

            // Special-case: cursor at end of the rope.
            if range.head == range.anchor && range.head == text.len_chars() {
                if !selection_is_primary || (cursor_is_block && is_terminal_focused) {
                    // Bar and underline cursors are drawn by the terminal
                    // BUG: If the editor area loses focus while having a bar or
                    // underline cursor (eg. when a regex prompt has focus) then
                    // the primary cursor will be invisible. This doesn't happen
                    // with block cursors since we manually draw *all* cursors.
                    spans.push((cursor_scope, range.head..range.head + 1));
                }
                continue;
            }

            let range = range.min_width_1(text);
            if range.head > range.anchor {
                // Standard case.
                let cursor_start = prev_grapheme_boundary(text, range.head);
                // non block cursors look like they exclude the cursor
                let selection_end =
                    if selection_is_primary && !cursor_is_block && mode != Mode::Insert {
                        range.head
                    } else {
                        cursor_start
                    };
                spans.push((selection_scope, range.anchor..selection_end));
                // add block cursors
                // skip primary cursor if terminal is unfocused - terminal cursor is used in that case
                if !selection_is_primary || (cursor_is_block && is_terminal_focused) {
                    spans.push((cursor_scope, cursor_start..range.head));
                }
            } else {
                // Reverse case.
                let cursor_end = next_grapheme_boundary(text, range.head);
                // add block cursors
                // skip primary cursor if terminal is unfocused - terminal cursor is used in that case
                if !selection_is_primary || (cursor_is_block && is_terminal_focused) {
                    spans.push((cursor_scope, range.head..cursor_end));
                }
                // non block cursors look like they exclude the cursor
                let selection_start = if selection_is_primary
                    && !cursor_is_block
                    && !(mode == Mode::Insert && cursor_end == range.anchor)
                {
                    range.head
                } else {
                    cursor_end
                };
                spans.push((selection_scope, selection_start..range.anchor));
            }
        }

        OverlayHighlights::Heterogenous { highlights: spans }
    }

    /// Render brace match, etc (meant for the focused view only)
    pub fn highlight_focused_view_elements(
        view: &View,
        doc: &Document,
        theme: &Theme,
    ) -> Option<OverlayHighlights> {
        // Highlight matching braces
        let syntax = doc.syntax()?;
        let highlight = theme.find_highlight_exact("ui.cursor.match")?;
        let text = doc.text().slice(..);
        let pos = doc.selection(view.id).primary().cursor(text);
        let pos = helix_core::match_brackets::find_matching_bracket(syntax, text, pos)?;
        Some(OverlayHighlights::single(highlight, pos..pos + 1))
    }

    pub fn tabstop_highlights(doc: &Document, theme: &Theme) -> Option<OverlayHighlights> {
        let snippet = doc.active_snippet.as_ref()?;
        let highlight = theme.find_highlight_exact("tabstop")?;
        let mut ranges = Vec::new();
        for tabstop in snippet.tabstops() {
            ranges.extend(tabstop.ranges.iter().map(|range| range.start..range.end));
        }
        Some(OverlayHighlights::Homogeneous { highlight, ranges })
    }

    /// Render bufferline at the top
    pub fn render_bufferline(editor: &Editor, viewport: Rect, surface: &mut Surface) {
        surface.clear_with(
            viewport,
            editor
                .theme
                .try_get("ui.bufferline.background")
                .unwrap_or_else(|| editor.theme.get("ui.statusline")),
        );

        let bufferline_active = editor
            .theme
            .try_get("ui.bufferline.active")
            .unwrap_or_else(|| editor.theme.get("ui.statusline.active"));

        let bufferline_inactive = editor
            .theme
            .try_get("ui.bufferline")
            .unwrap_or_else(|| editor.theme.get("ui.statusline.inactive"));

        let mut x = viewport.x;
        let current_doc = view!(editor).doc;

        for doc in editor.documents() {
            if doc.is_virtual_base && !editor.tree.views().any(|(v, _)| v.doc == doc.id()) {
                continue;
            }
            let name = if doc.display_name_override.is_some() {
                doc.display_name()
            } else {
                doc.path()
                    .and_then(|path| path.file_name())
                    .map(|name| name.to_string_lossy())
                    .unwrap_or_else(|| doc.display_name())
            };

            let style = if current_doc == doc.id() {
                bufferline_active
            } else {
                bufferline_inactive
            };

            let text = format!(" {}{} ", name, if doc.is_modified() { "[+]" } else { "" });
            let used_width = x.saturating_sub(viewport.x);
            let rem_width = viewport.width.saturating_sub(used_width);

            x = surface
                .set_stringn(x, viewport.y, text, rem_width as usize, style)
                .0;

            if x >= viewport.right() {
                break;
            }
        }
    }

    pub fn render_gutter<'d>(
        editor: &'d Editor,
        doc: &'d Document,
        view: &View,
        viewport: Rect,
        theme: &Theme,
        is_focused: bool,
        decoration_manager: &mut DecorationManager<'d>,
    ) {
        let text = doc.text().slice(..);
        let cursors: Rc<[_]> = doc
            .selection(view.id)
            .iter()
            .map(|range| range.cursor_line(text))
            .collect();

        let mut offset = 0;

        let gutter_style = theme.get("ui.gutter");
        let gutter_selected_style = theme.get("ui.gutter.selected");
        let gutter_style_virtual = theme.get("ui.gutter.virtual");
        let gutter_selected_style_virtual = theme.get("ui.gutter.selected.virtual");

        for gutter_type in view.gutters() {
            let mut gutter = gutter_type.style(editor, doc, view, theme, is_focused);
            let width = gutter_type.width(view, doc);
            // avoid lots of small allocations by reusing a text buffer for each line
            let mut text = String::with_capacity(width);
            let cursors = cursors.clone();
            let gutter_decoration = move |renderer: &mut TextRenderer, pos: LinePos| {
                // TODO handle softwrap in gutters
                let selected = cursors.contains(&pos.doc_line);
                let x = viewport.x + offset;
                let y = pos.visual_line;

                let gutter_style = match (selected, pos.first_visual_line) {
                    (false, true) => gutter_style,
                    (true, true) => gutter_selected_style,
                    (false, false) => gutter_style_virtual,
                    (true, false) => gutter_selected_style_virtual,
                };

                if let Some(style) =
                    gutter(pos.doc_line, selected, pos.first_visual_line, &mut text)
                {
                    renderer.set_stringn(x, y, &text, width, gutter_style.patch(style));
                } else {
                    renderer.set_style(
                        Rect {
                            x,
                            y,
                            width: width as u16,
                            height: 1,
                        },
                        gutter_style,
                    );
                }
                text.clear();
            };
            decoration_manager.add_decoration(gutter_decoration);

            offset += width as u16;
        }
    }

    pub fn render_diagnostics(
        doc: &Document,
        view: &View,
        viewport: Rect,
        surface: &mut Surface,
        theme: &Theme,
    ) {
        use helix_core::diagnostic::Severity;
        use tui::{
            layout::Alignment,
            text::Text,
            widgets::{Paragraph, Widget, Wrap},
        };

        let cursor = doc
            .selection(view.id)
            .primary()
            .cursor(doc.text().slice(..));

        let diagnostics = doc.diagnostics().iter().filter(|diagnostic| {
            diagnostic.range.start <= cursor && diagnostic.range.end >= cursor
        });

        let warning = theme.get("warning");
        let error = theme.get("error");
        let info = theme.get("info");
        let hint = theme.get("hint");

        let mut lines = Vec::new();
        let background_style = theme.get("ui.background");
        for diagnostic in diagnostics {
            let style = Style::reset()
                .patch(background_style)
                .patch(match diagnostic.severity {
                    Some(Severity::Error) => error,
                    Some(Severity::Warning) | None => warning,
                    Some(Severity::Info) => info,
                    Some(Severity::Hint) => hint,
                });
            let text = Text::styled(&diagnostic.message, style);
            lines.extend(text.lines);
            let code = diagnostic.code.as_ref().map(|x| match x {
                NumberOrString::Number(n) => format!("({n})"),
                NumberOrString::String(s) => format!("({s})"),
            });
            if let Some(code) = code {
                let span = Span::styled(code, style);
                lines.push(span.into());
            }
        }

        let text = Text::from(lines);
        let paragraph = Paragraph::new(&text)
            .alignment(Alignment::Right)
            .wrap(Wrap { trim: true });
        let width = 100.min(viewport.width);
        let height = 15.min(viewport.height);
        paragraph.render(
            Rect::new(viewport.right() - width, viewport.y + 1, width, height),
            surface,
        );
    }

    /// Apply the highlighting on the lines where a cursor is active
    /// Highlights document line `line` across the width of the view.
    fn line_decoration(inner: Rect, line: usize, style: Style) -> impl Decoration {
        move |renderer: &mut TextRenderer, pos: LinePos| {
            if pos.doc_line == line {
                renderer.set_style(Rect::new(inner.x, pos.visual_line, inner.width, 1), style);
            }
        }
    }

    /// A whole-line highlight in the theme's `scope` that leaves the code on it
    /// readable. A background far from the editor's own, like the dark red many
    /// themes mark the debugger's line with, even on light themes, is toned down to
    /// a tint of it. The theme's foreground is then dropped, since it was chosen
    /// for the original background, and the text keeps its syntax colours.
    /// Backgrounds already near the editor's, and terminal palette colours, are
    /// used as the theme has them.
    fn line_highlight(theme: &Theme, scope: &str) -> Style {
        let style = theme.get(scope);
        match (style.bg, theme.get("ui.background").bg) {
            (Some(Color::Rgb(r, g, b)), Some(Color::Rgb(br, bg, bb))) => {
                match tint([r, g, b], [br, bg, bb]) {
                    Some([r, g, b]) => Style::default().bg(Color::Rgb(r, g, b)),
                    None => style,
                }
            }
            _ => style,
        }
    }

    pub fn cursorline(doc: &Document, view: &View, theme: &Theme) -> impl Decoration {
        let text = doc.text().slice(..);
        // TODO only highlight the visual line that contains the cursor instead of the full visual line
        let primary_line = doc.selection(view.id).primary().cursor_line(text);

        // The secondary_lines do contain the primary_line, it doesn't matter
        // as the else-if clause in the loop later won't test for the
        // secondary_lines if primary_line == line.
        // It's used inside a loop so the collect isn't needless:
        // https://github.com/rust-lang/rust-clippy/issues/6164
        #[allow(clippy::needless_collect)]
        let secondary_lines: Vec<_> = doc
            .selection(view.id)
            .iter()
            .map(|range| range.cursor_line(text))
            .collect();

        let primary_style = theme.get("ui.cursorline.primary");
        let secondary_style = theme.get("ui.cursorline.secondary");
        let viewport = view.area;

        move |renderer: &mut TextRenderer, pos: LinePos| {
            let area = Rect::new(viewport.x, pos.visual_line, viewport.width, 1);
            if primary_line == pos.doc_line {
                renderer.set_style(area, primary_style);
            } else if secondary_lines.binary_search(&pos.doc_line).is_ok() {
                renderer.set_style(area, secondary_style);
            }
        }
    }

    /// Apply the highlighting on the columns where a cursor is active
    pub fn highlight_cursorcolumn(
        doc: &Document,
        view: &View,
        surface: &mut Surface,
        theme: &Theme,
        viewport: Rect,
        text_annotations: &TextAnnotations,
    ) {
        let text = doc.text().slice(..);

        // Manual fallback behaviour:
        // ui.cursorcolumn.{p/s} -> ui.cursorcolumn -> ui.cursorline.{p/s}
        let primary_style = theme
            .try_get_exact("ui.cursorcolumn.primary")
            .or_else(|| theme.try_get_exact("ui.cursorcolumn"))
            .unwrap_or_else(|| theme.get("ui.cursorline.primary"));
        let secondary_style = theme
            .try_get_exact("ui.cursorcolumn.secondary")
            .or_else(|| theme.try_get_exact("ui.cursorcolumn"))
            .unwrap_or_else(|| theme.get("ui.cursorline.secondary"));

        let inner_area = view.inner_area(doc);

        let selection = doc.selection(view.id);
        let view_offset = doc.view_offset(view.id);
        let primary = selection.primary();
        let text_format = doc.text_format(viewport.width, None);
        for range in selection.iter() {
            let is_primary = primary == *range;
            let cursor = range.cursor(text);

            let Position { col, .. } =
                visual_offset_from_block(text, cursor, cursor, &text_format, text_annotations).0;

            // if the cursor is horizontally in the view
            if col >= view_offset.horizontal_offset
                && inner_area.width > (col - view_offset.horizontal_offset) as u16
            {
                let area = Rect::new(
                    inner_area.x + (col - view_offset.horizontal_offset) as u16,
                    view.area.y,
                    1,
                    view.area.height,
                );
                if is_primary {
                    surface.set_style(area, primary_style)
                } else {
                    surface.set_style(area, secondary_style)
                }
            }
        }
    }

    /// Handle events by looking them up in `self.keymaps`. Returns None
    /// if event was handled (a command was executed or a subkeymap was
    /// activated). Only KeymapResult::{NotFound, Cancelled} is returned
    /// otherwise.
    fn handle_keymap_event(
        &mut self,
        mode: Mode,
        cxt: &mut commands::Context,
        event: KeyEvent,
    ) -> Option<KeymapResult> {
        let mut last_mode = mode;
        self.pseudo_pending.extend(self.keymaps.pending());
        if event == ctrl!('w')
            && self.keymaps.pending().is_empty()
            && self
                .keymaps
                .sticky
                .as_ref()
                .is_some_and(Self::is_debug_menu)
        {
            self.window_sticky = self.keymaps.sticky.take();
        }
        let key_result = self.keymaps.get(mode, event);
        if self.keymaps.pending().is_empty() {
            if let Some(sticky) = self.window_sticky.take() {
                if cxt.editor.is_dap_console_focused() {
                    self.parked_sticky = Some(sticky);
                } else {
                    self.keymaps.sticky = Some(sticky);
                }
            }
        }
        cxt.editor.autoinfo = self.keymaps.sticky().map(|node| node.infobox());

        let mut execute_command = |command: &commands::MappableCommand| {
            // A macro can switch buffers between commands.
            cxt.editor.sync_register_source();
            command.execute(cxt);
            helix_event::dispatch(PostCommand { command, cx: cxt });

            let current_mode = cxt.editor.mode();
            if current_mode != last_mode {
                helix_event::dispatch(OnModeSwitch {
                    old_mode: last_mode,
                    new_mode: current_mode,
                    cx: cxt,
                });

                // HAXX: if we just entered insert mode from normal, clear key buf
                // and record the command that got us into this mode.
                if current_mode == Mode::Insert {
                    // how we entered insert mode is important, and we should track that so
                    // we can repeat the side effect.
                    self.last_insert.0 = command.clone();
                    self.last_insert.1.clear();
                }
            }

            last_mode = current_mode;
        };

        match &key_result {
            KeymapResult::Matched(command) => {
                execute_command(command);
            }
            KeymapResult::Pending(node) => cxt.editor.autoinfo = Some(node.infobox()),
            KeymapResult::MatchedSequence(commands) => {
                for command in commands {
                    execute_command(command);
                }
            }
            KeymapResult::NotFound | KeymapResult::Cancelled(_) => return Some(key_result),
        }
        None
    }

    /// Parks the sticky debug menu while the debug console is on screen, and puts
    /// it back once the console is hidden -- so switching between the console and
    /// the source leaves normal navigation (`hjkl`, etc.) working, while hiding
    /// the console returns to debug mode.
    ///
    /// A sticky menu entered while the console is open (`<space>G` or `Z`) works
    /// as usual, and is set aside if focus moves back into the console.
    fn sync_dap_console_sticky(&mut self, editor: &mut Editor) {
        let visible = editor.is_dap_console_visible();
        let focused = editor.is_dap_console_focused();

        if (!self.console_was_visible && visible) || (!self.console_had_focus && focused) {
            if let Some(sticky) = self.keymaps.sticky.take() {
                self.parked_sticky = Some(sticky);
                editor.autoinfo = None;
            }
        } else if self.console_was_visible && !visible {
            // A menu already open (e.g. `<space>G` when pressing `D`) wins.
            if let Some(sticky) = self.parked_sticky.take() {
                if self.keymaps.sticky.is_none() {
                    editor.autoinfo = Some(sticky.infobox());
                    self.keymaps.sticky = Some(sticky);
                }
            }
        }

        self.console_was_visible = visible;
        self.console_had_focus = focused;
    }

    fn dap_debug_menu(&self) -> Option<KeyTrieNode> {
        self.keymaps.map()[&Mode::Normal]
            .search(&[key!(' '), key!('G')])
            .and_then(KeyTrie::node)
            .cloned()
    }

    /// The console focus or visibility command bound to `key` in the debug menu.
    /// A rebinding there is honored from the console too.
    ///
    /// A toggle bound to a plain character, `D` by default, is text while typing:
    /// it only closes the console from normal mode.
    fn dap_console_key_command(
        &self,
        mode: Mode,
        key: KeyEvent,
    ) -> Option<commands::MappableCommand> {
        if mode == Mode::Insert && matches!(key.code, KeyCode::Char(_)) && key.modifiers.is_empty()
        {
            return None;
        }
        let command = |node: &KeyTrieNode| match node.get(&key) {
            Some(KeyTrie::MappableCommand(cmd))
                if matches!(
                    cmd.name(),
                    "dap_console_focus" | "dap_console_toggle" | "dap_console_hide"
                ) =>
            {
                Some(cmd.clone())
            }
            _ => None,
        };
        match &self.parked_sticky {
            Some(node) => command(node),
            None => self.dap_debug_menu().as_ref().and_then(command),
        }
    }

    fn is_debug_menu(node: &KeyTrieNode) -> bool {
        node.iter().any(|(_, command)| {
            matches!(command,
            KeyTrie::MappableCommand(cmd) if cmd.name() == "dap_continue")
        })
    }

    /// The keys that belong to the debug console rather than to editing: focus
    /// and visibility shortcuts, and on the input line `<ret>`, history and
    /// completion. Returns whether the key was taken.
    fn handle_dap_console_key(
        &mut self,
        cx: &mut commands::Context,
        mode: Mode,
        key: KeyEvent,
    ) -> bool {
        use commands::dap::console;

        let focused = cx.editor.is_dap_console_focused();
        if let Some(command) = self.dap_console_key_command(mode, key).filter(|command| {
            self.keymaps.pending().is_empty()
                && self.on_next_key.is_none()
                && self.keymaps.sticky.as_ref().is_none_or(Self::is_debug_menu)
                && (focused
                    || (mode != Mode::Insert
                        && command.name() == "dap_console_focus"
                        && cx.editor.is_dap_console_visible()))
        }) {
            if self.completion.is_some() {
                self.clear_completion(cx.editor);
            }
            command.execute(cx);
            if command.name() == "dap_console_focus" && !cx.editor.is_dap_console_focused() {
                if let Some(sticky) = self.keymaps.sticky.take() {
                    self.parked_sticky = Some(sticky);
                    cx.editor.autoinfo = None;
                }
            } else if matches!(command.name(), "dap_console_toggle" | "dap_console_hide")
                && !cx.editor.is_dap_console_visible()
                && self.parked_sticky.is_none()
                && self.keymaps.sticky.is_none()
            {
                self.parked_sticky = self.dap_debug_menu();
            }
            let new_mode = cx.editor.mode();
            if new_mode != mode {
                helix_event::dispatch(OnModeSwitch {
                    old_mode: mode,
                    new_mode,
                    cx,
                });
            }
            return true;
        }
        if !focused {
            return false;
        }
        // Keys a half-typed command is waiting for, e.g. the register after `C-r`,
        // are not the console's, nor are those of a sticky menu opened in it.
        if !self.keymaps.pending().is_empty()
            || self.on_next_key.is_some()
            || self.keymaps.sticky.is_some()
        {
            return false;
        }

        match (mode, key) {
            // With nothing picked in the completion menu, `<ret>` would insert a
            // line break into the input; run it instead.
            (Mode::Insert, key!(Enter))
                if self
                    .completion
                    .as_ref()
                    .is_some_and(|completion| !completion.has_selection()) =>
            {
                self.clear_completion(cx.editor);
                console::submit(cx);
                true
            }
            // An open completion menu keeps its keys.
            (Mode::Insert, _) if self.completion.is_some() => false,
            (Mode::Insert, key!(Enter)) => {
                console::submit(cx);
                true
            }
            (Mode::Insert, key!(Up) | ctrl!('p')) if console::on_input_line(cx.editor) => {
                console::history(cx.editor, true);
                true
            }
            (Mode::Insert, key!(Down) | ctrl!('n')) if console::on_input_line(cx.editor) => {
                console::history(cx.editor, false);
                true
            }
            (Mode::Insert, key!(Tab)) if console::on_input_line(cx.editor) => {
                self.complete_in_dap_console(cx.editor, cx.jobs);
                true
            }
            (Mode::Insert, key) if key.char().is_some() => {
                console::snap_to_input(cx.editor);
                false
            }
            (Mode::Normal, key!(Esc)) => {
                console::leave(cx.editor);
                true
            }
            _ => false,
        }
    }

    /// `Tab` on the debug console's input line: complete from the debug adapter. A
    /// single candidate is taken straight away; several open the completion menu.
    fn complete_in_dap_console(&mut self, editor: &mut Editor, jobs: &mut crate::job::Jobs) {
        use commands::dap::{console::CompletionRequest, spawn_inspection};
        let request = match CompletionRequest::new(editor) {
            Ok(request) => request,
            Err(err) => {
                editor.set_error(err.to_string());
                return;
            }
        };
        let adapter = request.adapter;
        let handle = request.requests.clone();
        let args = helix_dap::requests::CompletionsArguments {
            frame_id: request.frame_id,
            text: request.input.clone(),
            column: request.column,
            line: None,
        };
        spawn_inspection(
            editor,
            jobs,
            adapter,
            "completing…",
            None,
            async move {
                Ok(handle
                    .request::<helix_dap::requests::Completions>(args)
                    .await?
                    .targets)
            },
            move |editor, compositor, result| {
                if !request.is_current(editor) {
                    return;
                }
                match result {
                    Ok(targets) => {
                        let items = request.items(editor, targets);
                        let ui = compositor.find::<EditorView>().unwrap();
                        if ui.completion.is_none() {
                            ui.apply_dap_console_completions(editor, items);
                        }
                    }
                    Err(err) => editor.set_error(err.to_string()),
                }
            },
        );
    }

    fn apply_dap_console_completions(
        &mut self,
        editor: &mut Editor,
        items: Vec<helix_core::CompletionItem>,
    ) {
        use helix_core::completion::CompletionProvider;
        use helix_view::handlers::completion::ResponseContext;

        let (view, doc) = current!(editor);
        match items.len() {
            0 => editor.set_status("No completions"),
            1 => {
                doc.apply(&items[0].transaction, view.id);
            }
            _ => {
                // The menu rewinds to this point before applying what is picked.
                let savepoint = doc.savepoint(view);
                let trigger_offset = doc
                    .selection(view.id)
                    .primary()
                    .cursor(doc.text().slice(..));
                editor.handlers.completions.active_completions.insert(
                    CompletionProvider::Debugger,
                    ResponseContext {
                        is_incomplete: false,
                        priority: 0,
                        savepoint,
                    },
                );
                let items = items.into_iter().map(CompletionItem::Other).collect();
                let area = editor.tree.area();
                self.set_completion(editor, items, trigger_offset, false, area);
            }
        }
    }

    fn insert_mode(&mut self, cx: &mut commands::Context, event: KeyEvent) {
        if let Some(keyresult) = self.handle_keymap_event(Mode::Insert, cx, event) {
            match keyresult {
                KeymapResult::NotFound => {
                    if !self.on_next_key(OnKeyCallbackKind::Fallback, cx, event) {
                        if let Some(ch) = event.char() {
                            commands::insert::insert_char(cx, ch)
                        }
                    }
                }
                KeymapResult::Cancelled(pending) => {
                    for ev in pending {
                        match ev.char() {
                            Some(ch) => commands::insert::insert_char(cx, ch),
                            None => {
                                if let KeymapResult::Matched(command) =
                                    self.keymaps.get(Mode::Insert, ev)
                                {
                                    command.execute(cx);
                                }
                            }
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
    }

    fn command_mode(&mut self, mode: Mode, cxt: &mut commands::Context, event: KeyEvent) {
        match (event, cxt.editor.count) {
            // If the count is already started and the input is a number, always continue the count.
            (key!(i @ '0'..='9'), Some(count)) => {
                let i = i.to_digit(10).unwrap() as usize;
                let count = count.get() * 10 + i;
                if count > 100_000_000 {
                    return;
                }
                cxt.editor.count = NonZeroUsize::new(count);
            }
            // A non-zero digit will start the count if that number isn't used by a keymap.
            (key!(i @ '1'..='9'), None) if !self.keymaps.contains_key(mode, event) => {
                let i = i.to_digit(10).unwrap() as usize;
                cxt.editor.count = NonZeroUsize::new(i);
            }
            // special handling for repeat operator
            (key!('.'), _) if self.keymaps.pending().is_empty() => {
                for _ in 0..cxt.editor.count.map_or(1, NonZeroUsize::into) {
                    // first execute whatever put us into insert mode
                    self.last_insert.0.execute(cxt);
                    let mut last_savepoint = None;
                    let mut last_request_savepoint = None;
                    // then replay the inputs
                    for key in self.last_insert.1.clone() {
                        match key {
                            InsertEvent::Key(key) => self.insert_mode(cxt, key),
                            InsertEvent::CompletionApply {
                                trigger_offset,
                                changes,
                            } => {
                                let (view, doc) = current!(cxt.editor);

                                if let Some(last_savepoint) = last_savepoint.as_deref() {
                                    doc.restore(view, last_savepoint, true);
                                }

                                let text = doc.text().slice(..);
                                let cursor = doc.selection(view.id).primary().cursor(text);

                                let shift_position = |pos: usize| -> usize {
                                    (pos + cursor).saturating_sub(trigger_offset)
                                };

                                let tx = Transaction::change(
                                    doc.text(),
                                    changes.iter().cloned().map(|(start, end, t)| {
                                        (shift_position(start), shift_position(end), t)
                                    }),
                                );
                                doc.apply(&tx, view.id);
                            }
                            InsertEvent::TriggerCompletion => {
                                last_savepoint = take(&mut last_request_savepoint);
                            }
                            InsertEvent::RequestCompletion => {
                                let (view, doc) = current!(cxt.editor);
                                last_request_savepoint = Some(doc.savepoint(view));
                            }
                        }
                    }
                }
                cxt.editor.count = None;
            }
            _ => {
                // set the count
                cxt.count = cxt.editor.count;
                // TODO: edge case: 0j -> reset to 1
                // if this fails, count was Some(0)
                // debug_assert!(cxt.count != 0);

                // set the register
                cxt.register = cxt.editor.selected_register.take();

                let res = self.handle_keymap_event(mode, cxt, event);
                if matches!(&res, Some(KeymapResult::NotFound)) {
                    self.on_next_key(OnKeyCallbackKind::Fallback, cxt, event);
                }
                if self.keymaps.pending().is_empty() {
                    cxt.editor.count = None
                } else {
                    cxt.editor.selected_register = cxt.register.take();
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_completion(
        &mut self,
        editor: &mut Editor,
        items: Vec<CompletionItem>,
        trigger_offset: usize,
        whole_word: bool,
        size: Rect,
    ) -> Option<Rect> {
        let mut completion = Completion::new(editor, items, trigger_offset, whole_word);

        if completion.is_empty() {
            // skip if we got no completion results
            return None;
        }

        let area = completion.area(size, editor);
        editor.last_completion = Some(CompleteAction::Triggered);
        self.last_insert.1.push(InsertEvent::TriggerCompletion);

        // TODO : propagate required size on resize to completion too
        self.completion = Some(completion);
        self.sync_statusline_height(editor);
        Some(area)
    }

    pub fn clear_completion(&mut self, editor: &mut Editor) -> Option<OnKeyCallback> {
        self.statusline_completion_mouse_down = None;
        self.popup_completion_mouse_down = None;
        self.completion = None;
        self.sync_statusline_height(editor);
        let mut on_next_key: Option<OnKeyCallback> = None;
        editor.handlers.completions.request_controller.restart();
        editor.handlers.completions.active_completions.clear();
        if let Some(last_completion) = editor.last_completion.take() {
            match last_completion {
                CompleteAction::Triggered => (),
                CompleteAction::Applied {
                    trigger_offset,
                    changes,
                    placeholder,
                } => {
                    self.last_insert.1.push(InsertEvent::CompletionApply {
                        trigger_offset,
                        changes,
                    });
                    on_next_key = placeholder.then_some(Box::new(|cx, key| {
                        if let Some(c) = key.char() {
                            let (view, doc) = current!(cx.editor);
                            if let Some(snippet) = &doc.active_snippet {
                                doc.apply(&snippet.delete_placeholder(doc.text()), view.id);
                            }
                            commands::insert::insert_char(cx, c);
                        }
                    }))
                }
                CompleteAction::Selected { savepoint } => {
                    let (view, doc) = current!(editor);
                    doc.restore(view, &savepoint, false);
                }
            }
        }
        on_next_key
    }

    pub fn handle_idle_timeout(&mut self, cx: &mut commands::Context) -> EventResult {
        let auto_reloaded = auto_reload_current_buffer(cx.editor);
        watch_current_file(cx.editor);
        commands::compute_inlay_hints_for_all_views(cx.editor, cx.jobs);

        if auto_reloaded {
            EventResult::Consumed(None)
        } else {
            EventResult::Ignored(None)
        }
    }
}

/// Reloads the current buffer when its file changed on disk, or warns when the
/// buffer has unsaved changes that a reload would throw away. Returns whether
/// it did either, or reported an error.
fn auto_reload_current_buffer(editor: &mut Editor) -> bool {
    if !editor.config().auto_reload {
        return false;
    }

    match doc!(editor).external_file_change() {
        Ok(helix_view::document::ExternalFileChange::Modified) => {}
        Ok(helix_view::document::ExternalFileChange::Deleted) => {
            editor.set_warning("File was deleted on disk. Use :w! to recreate it.");
            return true;
        }
        Ok(helix_view::document::ExternalFileChange::Unchanged) => return false,
        Err(err) => {
            editor.set_error(format!("failed to check file for auto-reload: {err}"));
            return true;
        }
    }

    if doc!(editor).is_modified() {
        editor.set_warning(
            "File changed on disk; buffer has unsaved changes. Use :reload to discard changes.",
        );
        return true;
    }

    // Move review threads to the currently checked-out branch before the text
    // changes, while anchors still match the previous branch's lines.
    editor.follow_review_branch();

    let scrolloff = editor.config().scrolloff;
    let doc_id = doc!(editor).id();
    let reload_result = {
        let (view, doc) = current!(editor);
        doc.reload(view, &editor.diff_providers).map(|()| {
            view.ensure_cursor_in_view(doc, scrolloff);
            doc.path().map(|path| path.to_owned())
        })
    };

    match reload_result {
        Ok(Some(path)) => {
            editor
                .language_servers
                .file_event_handler
                .file_changed(path);
            editor.seed_review_anchors(doc_id);
            true
        }
        Ok(None) => {
            editor.seed_review_anchors(doc_id);
            true
        }
        Err(err) => {
            editor.set_error(format!("auto-reload failed: {err}"));
            true
        }
    }
}

/// How often an idle editor looks at the current file for changes on disk.
const AUTO_RELOAD_POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// Watches the current buffer's file while the editor sits idle, so a change on
/// disk is reloaded, or reported when the buffer has unsaved changes, without
/// waiting for the next keypress. Each call replaces the watch before it, and a
/// watch ends after the first change it sees.
fn watch_current_file(editor: &Editor) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static WATCH: AtomicU64 = AtomicU64::new(0);
    let watch = WATCH.fetch_add(1, Ordering::Relaxed) + 1;

    if !editor.config().auto_reload {
        return;
    }
    let Some(path) = doc!(editor).path().cloned() else {
        return;
    };
    let seen = path
        .metadata()
        .and_then(|metadata| metadata.modified())
        .ok();

    tokio::spawn(async move {
        loop {
            tokio::time::sleep(AUTO_RELOAD_POLL).await;
            if WATCH.load(Ordering::Relaxed) != watch {
                return;
            }
            let modified = tokio::fs::metadata(&path)
                .await
                .and_then(|metadata| metadata.modified())
                .ok();
            if modified != seen {
                break;
            }
        }
        crate::job::dispatch(move |editor, _compositor| {
            if WATCH.load(Ordering::Relaxed) == watch {
                // A change seen while idle may be a checkout in another
                // terminal, so the review threads move to the branch now
                // checked out before any reload, as on focus gain.
                editor.follow_review_branch();
                auto_reload_current_buffer(editor);
                watch_current_file(editor);
            }
        })
        .await;
    });
}

impl EditorView {
    /// must be called whenever the editor processed input that
    /// is not a `KeyEvent`. In these cases any pending keys/on next
    /// key callbacks must be canceled.
    fn handle_non_key_input(&mut self, cxt: &mut commands::Context, preserve_status: bool) {
        if !preserve_status {
            cxt.editor.status_msg = None;
        }
        cxt.editor.reset_idle_timer();
        // HACKS: create a fake key event that will never trigger any actual map
        // and therefore simply acts as "dismiss"
        let null_key_event = KeyEvent {
            code: KeyCode::Null,
            modifiers: KeyModifiers::empty(),
        };
        // dismiss any pending keys
        if let Some((on_next_key, _)) = self.on_next_key.take() {
            on_next_key(cxt, null_key_event);
        }
        self.handle_keymap_event(cxt.editor.mode, cxt, null_key_event);
        self.pseudo_pending.clear();
    }

    fn sync_statusline_height(&self, editor: &mut Editor) {
        let (_, doc) = current_ref!(editor);
        let takeover = statusline::completions_take_over(editor, doc, self.completion.as_ref());
        let scrolloff = editor.config().scrolloff;
        let (view, doc) = current!(editor);
        let new_height = if takeover {
            statusline::COMPLETION_STRIP_HEIGHT
                .min(view.area.height)
                .max(1)
        } else {
            1
        };
        if view.statusline_height != new_height {
            view.statusline_height = new_height;
            view.ensure_cursor_in_view(doc, scrolloff);
        }
    }

    fn statusline_area(&self, editor: &Editor) -> Rect {
        let (view, doc) = current_ref!(editor);
        let view_area = view.area;
        let height =
            statusline::strip_height(editor, doc, self.completion.as_ref(), view_area.height);
        let height = height.min(view_area.height).max(1);
        view_area.clip_top(view_area.height.saturating_sub(height))
    }

    fn statusline_completion_index_at(
        &self,
        editor: &Editor,
        row: u16,
        column: u16,
    ) -> Option<usize> {
        let completion = self.completion.as_ref()?;
        let statusline_area = self.statusline_area(editor);
        let (view, doc) = current_ref!(editor);
        let mut context = statusline::RenderContext::new(
            editor,
            doc,
            view,
            true,
            &self.spinners,
            Some(completion),
        );

        statusline::completion_suggestion_index_at(&mut context, statusline_area, column, row)
    }

    fn statusline_area_contains(&self, editor: &Editor, row: u16, column: u16) -> bool {
        let statusline_area = self.statusline_area(editor);

        row >= statusline_area.y
            && row < statusline_area.y.saturating_add(statusline_area.height)
            && column >= statusline_area.left()
            && column < statusline_area.right()
    }

    fn popup_completion_index_at(&self, row: u16, column: u16) -> Option<usize> {
        self.completion.as_ref()?.index_at(row, column)
    }

    fn select_completion(&mut self, editor: &mut Editor, index: usize, event: PromptEvent) -> bool {
        let Some(completion) = self.completion.as_mut() else {
            return false;
        };

        completion.select(index, editor, event)
    }

    /// Insert a single space after a mouse-selected statusline completion.
    /// No-op unless `completion-mouse-append-whitespace` is enabled and the
    /// active `completion-display` is `statusline`. Skipped when the accepted
    /// item left an active snippet placeholder, since the cursor is inside
    /// the snippet body rather than after the inserted text.
    fn append_whitespace_after_statusline_completion(&self, editor: &mut Editor) {
        use helix_view::editor::CompletionDisplay;
        let config = editor.config();
        let (view, doc) = current!(editor);
        if !config.completion_mouse_append_whitespace
            || !matches!(doc.completion_display(), CompletionDisplay::Statusline)
        {
            return;
        }
        if doc.active_snippet.is_some() {
            return;
        }
        let selection = doc.selection(view.id).clone();
        let cursors = selection.cursors(doc.text().slice(..));
        let transaction = Transaction::insert(doc.text(), &cursors, helix_core::Tendril::from(" "));
        doc.apply(&transaction, view.id);
    }

    fn cursor_overlaps_diagnostic(editor: &Editor) -> bool {
        let (view, doc) = current_ref!(editor);
        let text = doc.text().slice(..);
        let cursor = doc.selection(view.id).primary().cursor(text);

        doc.diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.range.start <= cursor && diagnostic.range.end >= cursor)
    }

    fn trigger_completion_at_cursor(editor: &Editor) {
        let (view, doc) = current_ref!(editor);
        let text = doc.text().slice(..);
        let cursor = doc.selection(view.id).primary().cursor(text);
        editor
            .handlers
            .trigger_word_completions(cursor, doc.id(), view.id);
    }

    fn clear_completion_for_mouse_reposition(&mut self, editor: &mut Editor) -> bool {
        if self.completion.is_none() {
            return false;
        }

        if let Some(cb) = self.clear_completion(editor) {
            self.on_next_key = Some((cb, OnKeyCallbackKind::Fallback));
        }
        true
    }

    fn handle_mouse_event(
        &mut self,
        event: &MouseEvent,
        cxt: &mut commands::Context,
    ) -> EventResult {
        let mut preserve_status = false;
        if event.kind == MouseEventKind::Down(MouseButton::Left) {
            let command_row = cxt.editor.tree.area().bottom();
            if event.row == command_row && cxt.editor.dap_eval_result.is_some() {
                let is_double_click = matches!(
                    self.last_left_click,
                    Some((r, c, t)) if r == event.row && c == event.column && t.elapsed() < DOUBLE_CLICK_TIMEOUT
                );
                if is_double_click {
                    self.last_left_click = None;
                    let result = cxt.editor.dap_eval_result.take().unwrap();
                    if let Err(err) = cxt.editor.registers.write('+', vec![result.value.clone()]) {
                        cxt.editor.set_error(err.to_string());
                        return EventResult::Consumed(None);
                    }
                    // A big collection is no use on the status line even untrimmed,
                    // so park the whole value in a buffer that can be scrolled and
                    // searched.
                    commands::dap::append_eval_result(cxt.editor, &result);
                    let status = match result.value.contains("...") {
                        true => "yanked evaluate result to clipboard and debug console (adapter elided the value)",
                        false => "yanked evaluate result to clipboard and debug console",
                    };
                    cxt.editor.set_status(status);
                    return EventResult::Consumed(None);
                }
                preserve_status = true;
                self.last_left_click = Some((event.row, event.column, Instant::now()));
            }
        }

        if event.kind != MouseEventKind::Moved {
            self.handle_non_key_input(cxt, preserve_status)
        }

        let config = cxt.editor.config();
        let MouseEvent {
            kind,
            row,
            column,
            modifiers,
            ..
        } = *event;

        let pos_and_view = |editor: &Editor, row, column, ignore_virtual_text| {
            editor.tree.views().find_map(|(view, _focus)| {
                view.pos_at_screen_coords(
                    &editor.documents[&view.doc],
                    row,
                    column,
                    ignore_virtual_text,
                )
                .map(|pos| (pos, view.id))
            })
        };

        let gutter_coords_and_view = |editor: &Editor, row, column| {
            editor.tree.views().find_map(|(view, _focus)| {
                view.gutter_coords_at_screen_coords(row, column)
                    .map(|coords| (coords, view.id))
            })
        };

        match kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let (_, doc) = current_ref!(cxt.editor);
                if statusline::completions_take_over(cxt.editor, doc, self.completion.as_ref())
                    && self.statusline_area_contains(cxt.editor, row, column)
                {
                    if let Some(index) =
                        self.statusline_completion_index_at(cxt.editor, row, column)
                    {
                        if self.select_completion(cxt.editor, index, PromptEvent::Update) {
                            self.statusline_completion_mouse_down = Some(index);
                        }
                    }

                    return EventResult::Consumed(None);
                }

                if let Some(index) = self.popup_completion_index_at(row, column) {
                    if self.select_completion(cxt.editor, index, PromptEvent::Update) {
                        self.popup_completion_mouse_down = Some(index);
                    }

                    return EventResult::Consumed(None);
                }

                // Ctrl+click on a box row follows the path it lands on, the way
                // `gf` does from the in-box cursor.
                if modifiers == KeyModifiers::CONTROL
                    && commands::review::review_mouse_goto(cxt, row, column)
                {
                    return EventResult::Consumed(None);
                }

                // A review box is painted into virtual rows, which no document
                // position corresponds to, so it has to be asked first: mapping
                // the click to text would put the cursor somewhere arbitrary
                // underneath it.
                let editor = &mut cxt.editor;
                if commands::review::review_mouse_down(editor, row, column) {
                    return EventResult::Consumed(None);
                }

                if let Some((pos, view_id)) = pos_and_view(editor, row, column, true) {
                    let had_completion = self.clear_completion_for_mouse_reposition(editor);
                    let prev_view_id = view!(editor).id;
                    editor.focus(view_id);

                    {
                        let doc = doc_mut!(editor, &view!(editor, view_id).doc);

                        if modifiers == KeyModifiers::ALT {
                            let selection = doc.selection(view_id).clone();
                            doc.set_selection(view_id, selection.push(Range::point(pos)));
                        } else if editor.mode == Mode::Select {
                            // Discards non-primary selections for consistent UX with normal mode
                            let primary = doc.selection(view_id).primary().put_cursor(
                                doc.text().slice(..),
                                pos,
                                true,
                            );
                            editor.mouse_down_range = Some(primary);
                            doc.set_selection(
                                view_id,
                                Selection::single(primary.anchor, primary.head),
                            );
                        } else {
                            doc.set_selection(view_id, Selection::point(pos));
                        }
                    }

                    if view_id != prev_view_id {
                        self.clear_completion(editor);
                    }

                    editor.ensure_cursor_in_view(view_id);

                    // In insert mode, a click on an underlined diagnostic should
                    // request completions at the new cursor. Statusline display
                    // opens a session even if one was not already active; popup
                    // display only retriggers an existing session.
                    let diagnostic_click = editor.mode == Mode::Insert
                        && modifiers != KeyModifiers::ALT
                        && Self::cursor_overlaps_diagnostic(editor);
                    let (_, doc) = current_ref!(editor);
                    let statusline_completion = matches!(
                        doc.completion_display(),
                        helix_view::editor::CompletionDisplay::Statusline
                    );
                    if diagnostic_click && (had_completion || statusline_completion) {
                        Self::trigger_completion_at_cursor(editor);
                    }

                    return EventResult::Consumed(
                        (had_completion || (diagnostic_click && statusline_completion))
                            .then(full_redraw_callback),
                    );
                }

                if let Some((coords, view_id)) = gutter_coords_and_view(editor, row, column) {
                    let had_completion = self.clear_completion_for_mouse_reposition(editor);
                    editor.focus(view_id);

                    let (view, doc) = current!(cxt.editor);

                    let path = match doc.path() {
                        Some(path) => path.clone(),
                        None => {
                            return if had_completion {
                                EventResult::Consumed(Some(full_redraw_callback()))
                            } else {
                                EventResult::Ignored(None)
                            };
                        }
                    };

                    if let Some(char_idx) =
                        view.pos_at_visual_coords(doc, coords.row as u16, coords.col as u16, true)
                    {
                        let line = doc.text().char_to_line(char_idx);
                        commands::dap_toggle_breakpoint_impl(cxt, path, line);
                        return EventResult::Consumed(had_completion.then(full_redraw_callback));
                    }

                    return if had_completion {
                        EventResult::Consumed(Some(full_redraw_callback()))
                    } else {
                        EventResult::Ignored(None)
                    };
                }

                if self.clear_completion_for_mouse_reposition(editor) {
                    EventResult::Consumed(Some(full_redraw_callback()))
                } else {
                    EventResult::Ignored(None)
                }
            }

            MouseEventKind::Drag(MouseButton::Left) => {
                if self.statusline_completion_mouse_down.is_some() {
                    if let Some(index) =
                        self.statusline_completion_index_at(cxt.editor, row, column)
                    {
                        if self.select_completion(cxt.editor, index, PromptEvent::Update) {
                            self.statusline_completion_mouse_down = Some(index);
                        }
                    }

                    return EventResult::Consumed(None);
                }

                if self.popup_completion_mouse_down.is_some() {
                    if let Some(index) = self.popup_completion_index_at(row, column) {
                        if self.select_completion(cxt.editor, index, PromptEvent::Update) {
                            self.popup_completion_mouse_down = Some(index);
                        }
                    }

                    return EventResult::Consumed(None);
                }

                if commands::review::review_mouse_drag(cxt.editor, row) {
                    return EventResult::Consumed(None);
                }

                let (view, doc) = current!(cxt.editor);

                let pos = match view.pos_at_screen_coords(doc, row, column, true) {
                    Some(pos) => pos,
                    None => return EventResult::Ignored(None),
                };

                let mut selection = doc.selection(view.id).clone();
                let primary = selection.primary_mut();
                *primary = primary.put_cursor(doc.text().slice(..), pos, true);
                doc.set_selection(view.id, selection);
                let view_id = view.id;
                cxt.editor.ensure_cursor_in_view(view_id);
                EventResult::Consumed(None)
            }

            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let current_view = cxt.editor.tree.focus;

                let direction = match event.kind {
                    MouseEventKind::ScrollUp => Direction::Backward,
                    MouseEventKind::ScrollDown => Direction::Forward,
                    _ => unreachable!(),
                };
                let offset = config.scroll_lines.unsigned_abs();

                // A box under the pointer scrolls before the buffer does, the
                // way a scrollable panel on a page does.
                if commands::review::review_mouse_scroll(
                    cxt.editor,
                    row,
                    column,
                    direction == Direction::Forward,
                    offset,
                ) {
                    return EventResult::Consumed(None);
                }

                let hovered = cxt.editor.tree.views().find_map(|(view, _)| {
                    (column >= view.area.x
                        && column < view.area.right()
                        && row >= view.area.y
                        && row < view.area.bottom())
                    .then_some(view.id)
                });
                match hovered {
                    Some(view_id) => cxt.editor.tree.focus = view_id,
                    None => return EventResult::Ignored(None),
                }

                commands::scroll(cxt, offset, direction, false);
                let scrolled = cxt.editor.tree.focus;
                cxt.editor.sync_scroll_to_linked_views(scrolled);
                let paired = cxt.editor.diff.views.get(&scrolled).is_some_and(|state| {
                    state.sync_scroll && state.paired_view(scrolled) == Some(current_view)
                }) || cxt
                    .editor
                    .diff
                    .merge_views
                    .get(&scrolled)
                    .is_some_and(|state| state.sync_scroll && state.contains_view(current_view));
                if paired && scrolled != current_view {
                    // Map the focused cursor too, so visibility enforcement
                    // does not immediately undo the wheel's viewport change.
                    let source_doc_id = cxt.editor.tree.get(scrolled).doc;
                    let target_doc_id = cxt.editor.tree.get(current_view).doc;
                    let source = cxt.editor.document(source_doc_id).unwrap();
                    let cursor = source
                        .selection(scrolled)
                        .primary()
                        .cursor(source.text().slice(..));
                    if cxt.editor.diff.views.contains_key(&scrolled) {
                        if let Some(pos) = cxt.editor.map_position_between_documents(
                            scrolled,
                            source_doc_id,
                            target_doc_id,
                            cursor,
                        ) {
                            cxt.editor
                                .document_mut(target_doc_id)
                                .unwrap()
                                .set_selection(current_view, Selection::point(pos));
                        }
                    }
                }
                cxt.editor.tree.focus = current_view;
                cxt.editor.ensure_cursor_in_view(current_view);

                EventResult::Consumed(None)
            }

            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(down_index) = self.statusline_completion_mouse_down.take() {
                    // The word was already there, and so is whatever follows it.
                    let replaced_word =
                        self.completion.as_ref().is_some_and(Completion::whole_word);
                    if self.statusline_area_contains(cxt.editor, row, column)
                        && self.select_completion(cxt.editor, down_index, PromptEvent::Validate)
                    {
                        if let Some(cb) = self.clear_completion(cxt.editor) {
                            self.on_next_key = Some((cb, OnKeyCallbackKind::Fallback));
                        }
                        if !replaced_word {
                            self.append_whitespace_after_statusline_completion(cxt.editor);
                        }
                    }

                    return EventResult::Consumed(None);
                }

                if let Some(down_index) = self.popup_completion_mouse_down.take() {
                    if self.popup_completion_index_at(row, column).is_some()
                        && self.select_completion(cxt.editor, down_index, PromptEvent::Validate)
                    {
                        if let Some(cb) = self.clear_completion(cxt.editor) {
                            self.on_next_key = Some((cb, OnKeyCallbackKind::Fallback));
                        }

                        return EventResult::Consumed(Some(full_redraw_callback()));
                    }

                    return EventResult::Consumed(None);
                }

                // Ending a drag inside a box: the document's selection never
                // moved, so none of what follows applies to it.
                if commands::review::review_mouse_up(cxt.editor) {
                    return EventResult::Consumed(None);
                }

                if !config.middle_click_paste {
                    return EventResult::Ignored(None);
                }

                let (view, doc) = current!(cxt.editor);

                let should_yank = match cxt.editor.mouse_down_range.take() {
                    Some(down_range) => doc.selection(view.id).primary() != down_range,
                    None => {
                        // This should not happen under normal cases. We fall back to the original
                        // behavior of yanking on non-single-char selections.
                        doc.selection(view.id)
                            .primary()
                            .slice(doc.text().slice(..))
                            .len_chars()
                            > 1
                    }
                };

                if should_yank {
                    commands::MappableCommand::yank_main_selection_to_primary_clipboard
                        .execute(cxt);
                    EventResult::Consumed(None)
                } else {
                    EventResult::Ignored(None)
                }
            }

            MouseEventKind::Up(MouseButton::Right) => {
                if let Some((pos, view_id)) = gutter_coords_and_view(cxt.editor, row, column) {
                    cxt.editor.focus(view_id);

                    if let Some((pos, _)) = pos_and_view(cxt.editor, row, column, true) {
                        doc_mut!(cxt.editor).set_selection(view_id, Selection::point(pos));
                    } else {
                        let (view, doc) = current!(cxt.editor);

                        if let Some(pos) = view.pos_at_visual_coords(doc, pos.row as u16, 0, true) {
                            doc.set_selection(view_id, Selection::point(pos));
                            match modifiers {
                                KeyModifiers::ALT => {
                                    commands::MappableCommand::dap_edit_log.execute(cxt)
                                }
                                _ => commands::MappableCommand::dap_edit_condition.execute(cxt),
                            };
                        }
                    }

                    cxt.editor.ensure_cursor_in_view(view_id);
                    return EventResult::Consumed(None);
                }
                EventResult::Ignored(None)
            }

            MouseEventKind::Up(MouseButton::Middle) => {
                let editor = &mut cxt.editor;
                if !config.middle_click_paste {
                    return EventResult::Ignored(None);
                }

                if modifiers == KeyModifiers::ALT {
                    commands::MappableCommand::replace_selections_with_primary_clipboard
                        .execute(cxt);

                    return EventResult::Consumed(None);
                }

                if let Some((pos, view_id)) = pos_and_view(editor, row, column, true) {
                    let doc = doc_mut!(editor, &view!(editor, view_id).doc);
                    doc.set_selection(view_id, Selection::point(pos));
                    cxt.editor.focus(view_id);
                    commands::MappableCommand::paste_primary_clipboard_before.execute(cxt);

                    return EventResult::Consumed(None);
                }

                EventResult::Ignored(None)
            }

            _ => EventResult::Ignored(None),
        }
    }
    fn on_next_key(
        &mut self,
        kind: OnKeyCallbackKind,
        ctx: &mut commands::Context,
        event: KeyEvent,
    ) -> bool {
        if let Some((on_next_key, kind_)) = self.on_next_key.take() {
            if kind == kind_ {
                on_next_key(ctx, event);
                true
            } else {
                self.on_next_key = Some((on_next_key, kind_));
                false
            }
        } else {
            false
        }
    }
}

impl Component for EditorView {
    fn handle_event(
        &mut self,
        event: &Event,
        context: &mut crate::compositor::Context,
    ) -> EventResult {
        let mut cx = commands::Context {
            editor: context.editor,
            count: None,
            register: None,
            callback: Vec::new(),
            on_next_key_callback: None,
            jobs: context.jobs,
        };

        match event {
            // Pasting into the debug console reads as typing on its input line.
            Event::Paste(contents) if cx.editor.is_dap_console_focused() => {
                self.handle_non_key_input(&mut cx, false);
                if self.completion.is_some() {
                    self.clear_completion(cx.editor);
                }
                commands::dap::console::paste(&mut cx, contents);

                let config = cx.editor.config();
                let (view, doc) = current!(cx.editor);
                view.ensure_cursor_in_view(doc, config.scrolloff);
                EventResult::Consumed(None)
            }
            Event::Paste(contents) => {
                cx.editor.diff.reviews.focused = None;
                self.handle_non_key_input(&mut cx, false);
                cx.count = cx.editor.count;
                commands::paste_bracketed_value(&mut cx, contents.clone());
                cx.editor.count = None;

                let config = cx.editor.config();
                let mode = cx.editor.mode();
                let view_id = {
                    let (view, doc) = current!(cx.editor);
                    view.ensure_cursor_in_view(doc, config.scrolloff);

                    // Store a history state if not in insert mode. Otherwise wait till we exit insert
                    // to include any edits to the paste in the history state.
                    if mode != Mode::Insert {
                        doc.append_changes_to_history(view);
                    }
                    view.id
                };
                cx.editor.sync_scroll_to_linked_views(view_id);

                EventResult::Consumed(None)
            }
            Event::Resize(_width, _height) => {
                // Ignore this event, we handle resizing just before rendering to screen.
                // Handling it here but not re-rendering will cause flashing
                EventResult::Consumed(None)
            }
            Event::Key(mut key) => {
                cx.editor.reset_idle_timer();
                canonicalize_key(&mut key);

                // clear status
                cx.editor.status_msg = None;

                let mode = cx.editor.mode();

                self.sync_dap_console_sticky(cx.editor);
                let console_key = self.handle_dap_console_key(&mut cx, mode, key);

                if !console_key && !self.on_next_key(OnKeyCallbackKind::PseudoPending, &mut cx, key)
                {
                    match mode {
                        Mode::Insert => {
                            // let completion swallow the event if necessary
                            let mut consumed = false;
                            if let Some(completion) = &mut self.completion {
                                let res = {
                                    // use a fake context here
                                    let mut cx = Context {
                                        editor: cx.editor,
                                        jobs: cx.jobs,
                                        scroll: None,
                                    };

                                    if let EventResult::Consumed(callback) =
                                        completion.handle_event(event, &mut cx)
                                    {
                                        consumed = true;
                                        Some(callback)
                                    } else if let EventResult::Consumed(callback) =
                                        completion.handle_event(&Event::Key(key!(Enter)), &mut cx)
                                    {
                                        Some(callback)
                                    } else {
                                        None
                                    }
                                };

                                if let Some(callback) = res {
                                    if callback.is_some() {
                                        // assume close_fn
                                        if let Some(cb) = self.clear_completion(cx.editor) {
                                            if consumed {
                                                cx.on_next_key_callback =
                                                    Some((cb, OnKeyCallbackKind::Fallback))
                                            } else {
                                                self.on_next_key =
                                                    Some((cb, OnKeyCallbackKind::Fallback));
                                            }
                                        }
                                    }
                                }
                            }

                            // if completion didn't take the event, we pass it onto commands
                            if !consumed {
                                self.insert_mode(&mut cx, key);

                                // record last_insert key
                                self.last_insert.1.push(InsertEvent::Key(key));
                            }
                        }
                        mode => self.command_mode(mode, &mut cx, key),
                    }
                }

                self.on_next_key = cx.on_next_key_callback.take();
                match self.on_next_key {
                    Some((_, OnKeyCallbackKind::PseudoPending)) => self.pseudo_pending.push(key),
                    _ => self.pseudo_pending.clear(),
                }

                // Typing in the console always happens on its input line.
                if mode != Mode::Insert
                    && cx.editor.mode() == Mode::Insert
                    && cx.editor.is_dap_console_focused()
                {
                    commands::dap::console::snap_to_input(cx.editor);
                }
                self.sync_dap_console_sticky(cx.editor);

                // appease borrowck
                let callbacks = take(&mut cx.callback);

                // if the command consumed the last view, skip the render.
                // on the next loop cycle the Application will then terminate.
                if cx.editor.should_close() {
                    return EventResult::Ignored(None);
                }

                let config = cx.editor.config();
                let mode = cx.editor.mode();
                let in_review = cx.editor.focused_review_thread().is_some();
                let view_id = {
                    let (view, doc) = current!(cx.editor);

                    if !in_review {
                        view.ensure_cursor_in_view(doc, config.scrolloff);
                    }

                    // Store a history state if not in insert mode. This also takes care of
                    // committing changes when leaving insert mode.
                    if mode != Mode::Insert {
                        doc.append_changes_to_history(view);
                    }
                    view.id
                };
                commands::review::ensure_box_in_view(cx.editor);
                cx.editor.sync_scroll_to_linked_views(view_id);
                let callback = if callbacks.is_empty() {
                    None
                } else {
                    let callback: crate::compositor::Callback = Box::new(move |compositor, cx| {
                        for callback in callbacks {
                            callback(compositor, cx)
                        }
                        if !cx.editor.should_close() {
                            let view_id = cx.editor.tree.focus;
                            cx.editor.sync_scroll_to_linked_views(view_id);
                        }
                    });
                    Some(callback)
                };

                EventResult::Consumed(callback)
            }

            Event::Mouse(event) => self.handle_mouse_event(event, &mut cx),
            Event::IdleTimeout => self.handle_idle_timeout(&mut cx),
            Event::FocusGained => {
                cx.editor.refresh_comparison_state();
                self.terminal_focused = true;
                // Coming back from a terminal is where a checkout usually shows
                // up, so the review threads move to the branch now checked out.
                // Before any auto-reload: reloading moves open threads through
                // the diff onto the new branch's code. See
                // `Editor::follow_review_branch`.
                cx.editor.follow_review_branch();
                auto_reload_current_buffer(cx.editor);
                watch_current_file(cx.editor);
                EventResult::Consumed(None)
            }
            Event::FocusLost => {
                if context.editor.config().auto_save.focus_lost {
                    let options = commands::WriteAllOptions {
                        force: false,
                        write_scratch: false,
                        auto_format: false,
                    };
                    if let Err(e) = commands::typed::write_all_impl(context, options) {
                        context.editor.set_error(format!("{}", e));
                    }
                }
                self.terminal_focused = false;
                EventResult::Consumed(None)
            }
        }
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, cx: &mut Context) {
        // Focus can also move without a key reaching this view: a `:` command, a
        // picker, a mouse click.
        self.sync_dap_console_sticky(cx.editor);

        // clear with background color
        surface.set_style(area, cx.editor.theme.get("ui.background"));
        let config = cx.editor.config();

        // check if bufferline should be rendered
        use helix_view::editor::BufferLine;
        let use_bufferline = match config.bufferline {
            BufferLine::Always => true,
            BufferLine::Multiple if cx.editor.documents.len() > 1 => true,
            _ => false,
        };

        // -1 for commandline and -1 for bufferline
        let mut editor_area = area.clip_bottom(1);
        if use_bufferline {
            editor_area = editor_area.clip_top(1);
        }

        // if the terminal size suddenly changed, we need to trigger a resize
        cx.editor.resize(editor_area);
        self.sync_statusline_height(cx.editor);

        if use_bufferline {
            Self::render_bufferline(cx.editor, area.with_height(1), surface);
        }

        for (view, _) in cx.editor.tree.views() {
            let doc = cx.editor.document(view.doc).unwrap();
            Self::update_virtual_rows(cx.editor, doc, view);
        }
        if cx.editor.focused_review_thread().is_some() {
            commands::review::ensure_box_in_view(cx.editor);
            cx.editor.sync_scroll_to_linked_views(cx.editor.tree.focus);
        }

        for (view, is_focused) in cx.editor.tree.views() {
            let doc = cx.editor.document(view.doc).unwrap();
            self.render_view(cx.editor, doc, view, area, surface, is_focused);
        }

        let compact_debug = cx.editor.is_dap_console_visible()
            && self.keymaps.pending().is_empty()
            && self
                .keymaps
                .sticky
                .as_ref()
                .is_some_and(Self::is_debug_menu);
        if config.auto_info && !compact_debug {
            if let Some(mut info) = cx.editor.autoinfo.take() {
                info.render(area, surface, cx);
                cx.editor.autoinfo = Some(info)
            }
        }

        let key_width = 15u16; // for showing pending keys
        let mut status_msg_width = 0;

        if cx.editor.status_msg.is_none() {
            let hint = if compact_debug {
                Some("Debug · n next · i in · o out · p eval · v vars · C-d console · D hide · C-w window · Esc browse · ? help".to_string())
            } else if cx.editor.is_dap_console_focused() {
                Some(match cx.editor.mode() {
                    Mode::Insert => "Enter run · Up/Down history · Tab complete · C-d source · Esc browse · h help",
                    _ => "i input · gF preview · C-d source · D hide · Esc source",
                }.to_string())
            } else {
                None
            };
            if let Some(hint) = hint {
                let hint: String = hint.chars().take(area.width as usize).collect();
                status_msg_width = hint.width();
                surface.set_string(
                    area.x,
                    area.y + area.height.saturating_sub(1),
                    hint,
                    cx.editor.theme.get("ui.text.info"),
                );
            }
        }

        // render status msg
        if let Some((status_msg, severity)) = &cx.editor.status_msg {
            status_msg_width = status_msg.width();
            use helix_view::editor::Severity;
            let style = if *severity == Severity::Error {
                cx.editor.theme.get("error")
            } else {
                cx.editor.theme.get("ui.text")
            };

            surface.set_string(
                area.x,
                area.y + area.height.saturating_sub(1),
                status_msg,
                style,
            );
        }

        if area.width.saturating_sub(status_msg_width as u16) > key_width {
            let mut disp = String::new();
            if let Some(count) = cx.editor.count {
                disp.push_str(&count.to_string())
            }
            for key in self.keymaps.pending() {
                disp.push_str(&key.key_sequence_format());
            }
            for key in &self.pseudo_pending {
                disp.push_str(&key.key_sequence_format());
            }
            let style = cx.editor.theme.get("ui.text");
            let macro_width = if cx.editor.macro_recording.is_some() {
                3
            } else {
                0
            };
            surface.set_string(
                area.x + area.width.saturating_sub(key_width + macro_width),
                area.y + area.height.saturating_sub(1),
                disp.get(disp.len().saturating_sub(key_width as usize)..)
                    .unwrap_or(&disp),
                style,
            );
            if let Some((reg, _)) = cx.editor.macro_recording {
                let disp = format!("[{}]", reg);
                let style = style
                    .fg(helix_view::graphics::Color::Yellow)
                    .add_modifier(Modifier::BOLD);
                surface.set_string(
                    area.x + area.width.saturating_sub(3),
                    area.y + area.height.saturating_sub(1),
                    &disp,
                    style,
                );
            }
        }

        if let Some(completion) = self.completion.as_mut() {
            use helix_view::editor::CompletionDisplay;
            let (_, doc) = current_ref!(cx.editor);
            if !matches!(doc.completion_display(), CompletionDisplay::Statusline) {
                completion.render(area, surface, cx);
            }
        }
    }

    fn cursor(&self, _area: Rect, editor: &Editor) -> (Option<Position>, CursorKind) {
        if let Some(thread) = editor.focused_review_thread() {
            let hits = editor.diff.reviews.hits.borrow();
            let hit = hits
                .iter()
                .find(|hit| {
                    hit.view == editor.tree.focus
                        && hit.thread == thread.id
                        && hit.body == Some(thread.cursor)
                })
                .or_else(|| {
                    hits.iter()
                        .find(|hit| hit.view == editor.tree.focus && hit.thread == thread.id)
                });
            let pos = hit.map(|hit| Position::new(hit.row as usize, hit.x as usize + 1));
            return (pos, CursorKind::Hidden);
        }
        match editor.cursor() {
            // all block cursors are drawn manually
            (pos, CursorKind::Block) => {
                if self.terminal_focused {
                    (pos, CursorKind::Hidden)
                } else {
                    // use terminal cursor when terminal loses focus
                    (pos, CursorKind::Underline)
                }
            }
            cursor => cursor,
        }
    }
}

fn canonicalize_key(key: &mut KeyEvent) {
    if let KeyEvent {
        code: KeyCode::Char(_),
        modifiers: _,
    } = key
    {
        key.modifiers.remove(KeyModifiers::SHIFT)
    }
}

/// How far a line highlight's background may stray from the editor's before it
/// is toned down, as a distance between RGB colours: about a quarter of one
/// channel's range. That is plain to see without drowning the text out.
const MAX_LINE_TINT: f32 = 64.0;

/// `color` moved towards `base`, the editor's background, until it is no further
/// than [`MAX_LINE_TINT`] from it, or `None` when it is that close already.
fn tint(color: [u8; 3], base: [u8; 3]) -> Option<[u8; 3]> {
    let offset: [f32; 3] = std::array::from_fn(|i| f32::from(color[i]) - f32::from(base[i]));
    let distance = offset.iter().map(|c| c * c).sum::<f32>().sqrt();
    if distance <= MAX_LINE_TINT {
        return None;
    }
    let scale = MAX_LINE_TINT / distance;
    Some(std::array::from_fn(|i| {
        (f32::from(base[i]) + offset[i] * scale).round() as u8
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regression_highlights_extend_below_a_large_fold() {
        let text = helix_core::Rope::from(format!("header\n{}\nvisible\n", "x".repeat(200_000)));
        let fold = helix_core::fold::Fold::new(text.slice(..), 0, 1).unwrap();
        let range = EditorView::viewport_byte_range(
            text.slice(..),
            0,
            3,
            20,
            0,
            &TextFormat::default(),
            &[fold],
        );
        assert_eq!(range.end, text.len_bytes());
        let plain = EditorView::viewport_byte_range(
            text.slice(..),
            0,
            3,
            20,
            0,
            &TextFormat::default(),
            &[],
        );
        assert!(
            plain.end < 2000,
            "unfolded long lines keep their rendering budget"
        );
    }

    fn distance(a: [u8; 3], b: [u8; 3]) -> f32 {
        (0..3)
            .map(|i| (f32::from(a[i]) - f32::from(b[i])).powi(2))
            .sum::<f32>()
            .sqrt()
    }

    #[test]
    fn a_loud_line_highlight_becomes_a_tint() {
        // zed_onelight's frame line: zed_onedark's dark red on a near-white page.
        let page = [0xfa, 0xfa, 0xfa];
        let toned = tint([0x97, 0x20, 0x2a], page).unwrap();
        assert_eq!(toned, [230, 206, 208]);
        assert!((distance(toned, page) - MAX_LINE_TINT).abs() < 1.0);

        // The same red on onedark's background stays a red, only darker.
        let toned = tint([0x97, 0x20, 0x2a], [0x28, 0x2c, 0x34]).unwrap();
        assert!(toned[0] > toned[1] && toned[0] > toned[2]);
        assert!(toned[0] < 0x97);
    }

    #[test]
    fn a_quiet_line_highlight_is_left_alone() {
        // zed_onelight's `ui.highlight`, and ayu_light's frame line.
        assert_eq!(tint([0xea, 0xea, 0xed], [0xfa, 0xfa, 0xfa]), None);
        assert_eq!(tint([0xcf, 0xe0, 0xf2], [0xfa, 0xfa, 0xfa]), None);
    }
}
