use std::cmp::min;

use helix_core::doc_formatter::{DocumentFormatter, GraphemeSource, TextFormat};
use helix_core::graphemes::Grapheme;
use helix_core::str_utils::char_to_byte_idx;
use helix_core::syntax::{self, HighlightEvent, Highlighter, OverlayHighlights};
use helix_core::text_annotations::TextAnnotations;
use helix_core::{Position, RopeSlice};
use helix_stdx::rope::RopeSliceExt;
use helix_view::editor::{WhitespaceConfig, WhitespaceRenderValue};
use helix_view::graphics::Rect;
use helix_view::theme::Style;
use helix_view::view::ViewPosition;
use helix_view::{Document, Theme};
use tui::buffer::Buffer as Surface;

use crate::ui::text_decorations::DecorationManager;

#[cfg(test)]
mod virtual_row_tests {
    use super::*;
    use helix_view::annotations::rows::{
        Attention, CommentRowKind, RowMark, VirtualRow, VirtualRowLines, VirtualRowPlanBuilder,
    };
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    #[tokio::test]
    async fn regression_scrolled_wrapped_comments_do_not_cover_document_text() {
        let text = helix_core::Rope::from(format!("{}\ntail\n", "word ".repeat(8)));
        let doc = Document::from(
            text.clone(),
            None,
            Arc::new(arc_swap::ArcSwap::from_pointee(
                helix_view::editor::Config::default(),
            )),
            Arc::new(arc_swap::ArcSwap::from_pointee(
                helix_core::syntax::Loader::default(),
            )),
        );
        for soft_wrap in [false, true] {
            let format = TextFormat {
                soft_wrap,
                viewport_width: 12,
                ..TextFormat::default()
            };
            let plain = TextAnnotations::default();
            let tail_row =
                DocumentFormatter::new_at_prev_checkpoint(text.slice(..), &format, &plain, 0)
                    .find(|g| g.line_idx == 1)
                    .unwrap()
                    .visual_pos
                    .row;
            for offset in 0..=tail_row.min(2) {
                let mut builder = VirtualRowPlanBuilder::new();
                builder.add_comment_rows(
                    0,
                    vec![VirtualRow::Comment {
                        thread: helix_view::review::ThreadId(1),
                        kind: CommentRowKind::User,
                        text: "review".into(),
                        spans: Vec::new(),
                        attention: Attention::Idle,
                        mark: RowMark::None,
                        body: Some(0),
                    }],
                );
                let plan = Rc::new(builder.build());
                let mut annotations = TextAnnotations::default();
                annotations.add_line_annotation(Box::new(VirtualRowLines::new(plan.clone())));
                let theme = &helix_view::theme::DEFAULT_THEME;
                let hits = Rc::new(RefCell::new(Vec::new()));
                let mut decorations = DecorationManager::default();
                let area = Rect::new(0, 0, 12, 12);
                decorations.add_decoration(crate::ui::diff::VirtualRowDecoration::new(
                    plan,
                    area,
                    theme,
                    helix_view::ViewId::default(),
                    hits.clone(),
                ));
                let mut surface = Surface::empty(area);
                let mut renderer =
                    TextRenderer::new(&mut surface, &doc, theme, Position::new(offset, 0), area);
                render_text(
                    &mut renderer,
                    text.slice(..),
                    0,
                    &format,
                    &annotations,
                    None,
                    Vec::new(),
                    theme,
                    decorations,
                );
                assert_eq!(hits.borrow()[0].row as usize, tail_row - offset);
                let tail = (0..4)
                    .map(|x| {
                        surface
                            .get(x, (tail_row + 1 - offset) as u16)
                            .unwrap()
                            .symbol
                            .as_str()
                    })
                    .collect::<String>();
                assert_eq!(tail, "tail");
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub struct LinePos {
    /// Indicates whether the given visual line
    /// is the first visual line of the given document line
    pub first_visual_line: bool,
    /// Whether this visual row ends the document line (including EOF).
    pub last_visual_line: bool,
    /// The line index of the document line that contains the given visual line
    pub doc_line: usize,
    /// Vertical offset from the top of the inner view area
    pub visual_line: u16,
}

#[allow(clippy::too_many_arguments)]
pub fn render_document(
    surface: &mut Surface,
    viewport: Rect,
    doc: &Document,
    offset: ViewPosition,
    doc_annotations: &TextAnnotations,
    syntax_highlighter: Option<Highlighter<'_>>,
    overlay_highlights: Vec<syntax::OverlayHighlights>,
    theme: &Theme,
    decorations: DecorationManager,
) {
    let mut renderer = TextRenderer::new(
        surface,
        doc,
        theme,
        Position::new(offset.vertical_offset, offset.horizontal_offset),
        viewport,
    );
    render_text(
        &mut renderer,
        doc.text().slice(..),
        offset.anchor,
        &doc.text_format(viewport.width, Some(theme)),
        doc_annotations,
        syntax_highlighter,
        overlay_highlights,
        theme,
        decorations,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn render_text(
    renderer: &mut TextRenderer,
    text: RopeSlice<'_>,
    anchor: usize,
    text_fmt: &TextFormat,
    text_annotations: &TextAnnotations,
    syntax_highlighter: Option<Highlighter<'_>>,
    overlay_highlights: Vec<syntax::OverlayHighlights>,
    theme: &Theme,
    mut decorations: DecorationManager,
) {
    let mut formatter =
        DocumentFormatter::new_at_prev_checkpoint(text, text_fmt, text_annotations, anchor);
    if anchor == 0 && text_annotations.leading_virtual_lines(0) > 0 {
        decorations.render_leading_virtual_lines(renderer);
    }

    // Seek to the visual row the anchor lands on. The rows of the block above it are off
    // screen, but the part of the anchor's own row that precedes the anchor still has to be
    // drawn, so that row is buffered rather than discarded -- it is at most a viewport wide.
    //
    // Doing this on the render formatter rather than through a second
    // `visual_offset_from_block` call is what stops a frame formatting the block prefix
    // twice, and stops both highlighters being driven across it twice.
    //
    // With soft wrap off there is nothing to seek: a block is one document line, rows only
    // advance on a line break, and the anchor precedes this block's line break.
    let mut buffered = Vec::new();
    let mut row_off = 0;
    if text_fmt.soft_wrap && anchor > 0 {
        while let Some(grapheme) = formatter.next() {
            if grapheme.visual_pos.row != row_off {
                buffered.clear();
                row_off = grapheme.visual_pos.row;
            }
            let reached_anchor = formatter.next_char_pos() > anchor;
            buffered.push(grapheme);
            if reached_anchor {
                break;
            }
        }
    }
    let mut buffered = buffered.into_iter();

    let mut syntax_highlighter =
        SyntaxHighlighter::new(syntax_highlighter, text, theme, renderer.text_style);
    let mut overlay_highlighter = OverlayHighlighter::new(overlay_highlights, theme);

    let mut last_line_pos = LinePos {
        first_visual_line: false,
        last_visual_line: false,
        doc_line: usize::MAX,
        visual_line: u16::MAX,
    };
    let mut last_line_end = 0;
    let mut is_in_indent_area = true;
    let mut last_line_indent_level = 0;
    let mut reached_view_top = false;

    // Nothing at or past this column can be visible. `draw_grapheme` discards such
    // graphemes anyway, but only after they have been segmented, looked up in every
    // annotation layer, advanced through both highlighters, styled and passed to every
    // decoration. Skipping the rest of the line instead makes a frame cost
    // `O(viewport area)` rather than `O(length of every visible line)`.
    let clip_col = renderer.offset.col + renderer.viewport.width as usize;
    let can_clip = !text_fmt.soft_wrap && renderer.viewport.width != 0;
    // cleared for lines that refuse to be skipped, so a line does not re-probe on every
    // one of its remaining graphemes
    let mut clip_current_line = can_clip;

    loop {
        // the buffered graphemes are the head of the anchor's row and go through the whole
        // body below exactly as if they had come from the formatter
        let Some(mut grapheme) = buffered.next().or_else(|| formatter.next()) else {
            break;
        };

        grapheme.visual_pos.row -= row_off;
        if !reached_view_top {
            decorations.prepare_for_rendering(grapheme.char_idx);
            reached_view_top = true;
        }

        // Looking at the next row also handles renderers that skip a clipped
        // line's tail without yielding its newline.
        if grapheme.visual_pos.row as u16 != last_line_pos.visual_line {
            last_line_pos.last_visual_line = grapheme.line_idx != last_line_pos.doc_line;
        }

        // if the end of the viewport is reached stop rendering
        if grapheme.visual_pos.row as u16 >= renderer.viewport.height + renderer.offset.row as u16 {
            break;
        }

        // apply decorations before rendering a new line
        if grapheme.visual_pos.row as u16 != last_line_pos.visual_line {
            // we initiate doc_line with usize::MAX because no file
            // can reach that size (memory allocations are limited to isize::MAX)
            // initially there is no "previous" line (so doc_line is set to usize::MAX)
            // in that case we don't need to draw indent guides/virtual text
            if last_line_pos.doc_line != usize::MAX {
                // draw indent guides for the last line
                renderer.draw_indent_guides(last_line_indent_level, last_line_pos.visual_line);
                is_in_indent_area = true;
                decorations.render_virtual_lines(renderer, last_line_pos, last_line_end)
            }
            last_line_pos = LinePos {
                first_visual_line: grapheme.line_idx != last_line_pos.doc_line,
                last_visual_line: false,
                doc_line: grapheme.line_idx,
                visual_line: grapheme.visual_pos.row as u16,
            };
            decorations.decorate_line(renderer, last_line_pos);
            clip_current_line = can_clip;
        }

        // Discard the off-screen tail of this line. Safe to test here because
        // `visual_pos.col` only grows within a visual line and every line starts at
        // column 0, so the line transition above has always run first.
        if clip_current_line
            && grapheme.visual_pos.col >= clip_col
            // `last_line_indent_level` is only updated inside `draw_grapheme`, so if the
            // visible part of the line is still all indentation we would draw the wrong
            // number of indent guides. Free in the default config.
            && !(renderer.draw_indent_guides && is_in_indent_area)
        {
            if formatter.skip_to_next_line().is_some() {
                // `render_virtual_lines` hands this to `draw_eol_diagnostic` as the anchor
                // column. Reporting the last drawn column instead would let an end of line
                // diagnostic be squeezed against the right edge of an over-wide line,
                // where the unclipped path draws nothing. `clip_col` keeps it suppressed
                // and keeps the `col - offset.col` subtraction from underflowing.
                last_line_end = clip_col;
                continue;
            }
            clip_current_line = false;
        }

        last_line_pos.last_visual_line = !grapheme.is_virtual()
            && (grapheme.raw == Grapheme::Newline || grapheme.source.is_eof());

        // acquire the correct grapheme style
        while grapheme.char_idx >= syntax_highlighter.pos {
            syntax_highlighter.advance();
        }
        while grapheme.char_idx >= overlay_highlighter.pos {
            overlay_highlighter.advance();
        }

        let grapheme_style = if let GraphemeSource::VirtualText { highlight } = grapheme.source {
            let mut style = renderer.text_style;
            if let Some(highlight) = highlight {
                style = style.patch(theme.highlight(highlight));
            }
            GraphemeStyle {
                syntax_style: style,
                overlay_style: Style::default(),
            }
        } else {
            GraphemeStyle {
                syntax_style: syntax_highlighter.style,
                overlay_style: overlay_highlighter.style,
            }
        };
        decorations.decorate_grapheme(renderer, &grapheme);

        let virt = grapheme.is_virtual();
        let grapheme_width = renderer.draw_grapheme(
            grapheme.raw,
            grapheme_style,
            virt,
            &mut last_line_indent_level,
            &mut is_in_indent_area,
            grapheme.visual_pos,
        );
        last_line_end = grapheme.visual_pos.col + grapheme_width;
    }

    renderer.draw_indent_guides(last_line_indent_level, last_line_pos.visual_line);
    decorations.render_virtual_lines(renderer, last_line_pos, last_line_end)
}

#[derive(Debug)]
pub struct TextRenderer<'a> {
    surface: &'a mut Surface,
    pub text_style: Style,
    pub whitespace_style: Style,
    pub indent_guide_char: String,
    pub indent_guide_style: Style,
    pub newline: String,
    pub nbsp: String,
    pub nnbsp: String,
    pub space: String,
    pub tab: String,
    pub virtual_tab: String,
    pub indent_width: u16,
    pub starting_indent: usize,
    pub draw_indent_guides: bool,
    pub viewport: Rect,
    pub offset: Position,
}

pub struct GraphemeStyle {
    syntax_style: Style,
    overlay_style: Style,
}

impl<'a> TextRenderer<'a> {
    pub fn new(
        surface: &'a mut Surface,
        doc: &Document,
        theme: &Theme,
        offset: Position,
        viewport: Rect,
    ) -> TextRenderer<'a> {
        let editor_config = doc.config.load();
        let WhitespaceConfig {
            render: ws_render,
            characters: ws_chars,
        } = &editor_config.whitespace;

        let tab_width = doc.tab_width();
        let tab = if ws_render.tab() == WhitespaceRenderValue::All {
            std::iter::once(ws_chars.tab)
                .chain(std::iter::repeat_n(ws_chars.tabpad, tab_width - 1))
                .collect()
        } else {
            " ".repeat(tab_width)
        };
        let virtual_tab = " ".repeat(tab_width);
        let newline = if ws_render.newline() == WhitespaceRenderValue::All {
            ws_chars.newline.into()
        } else {
            " ".to_owned()
        };

        let space = if ws_render.space() == WhitespaceRenderValue::All {
            ws_chars.space.into()
        } else {
            " ".to_owned()
        };
        let nbsp = if ws_render.nbsp() == WhitespaceRenderValue::All {
            ws_chars.nbsp.into()
        } else {
            " ".to_owned()
        };
        let nnbsp = if ws_render.nnbsp() == WhitespaceRenderValue::All {
            ws_chars.nnbsp.into()
        } else {
            " ".to_owned()
        };

        let text_style = theme.get("ui.text");

        let indent_width = doc.indent_style.indent_width(tab_width) as u16;

        TextRenderer {
            surface,
            indent_guide_char: editor_config.indent_guides.character.into(),
            newline,
            nbsp,
            nnbsp,
            space,
            tab,
            virtual_tab,
            whitespace_style: theme.get("ui.virtual.whitespace"),
            indent_width,
            starting_indent: offset.col / indent_width as usize
                + (offset.col % indent_width as usize != 0) as usize
                + editor_config.indent_guides.skip_levels as usize,
            indent_guide_style: text_style.patch(
                theme
                    .try_get("ui.virtual.indent-guide")
                    .unwrap_or_else(|| theme.get("ui.virtual.whitespace")),
            ),
            text_style,
            draw_indent_guides: editor_config.indent_guides.render,
            viewport,
            offset,
        }
    }
    /// Draws a single `grapheme` at the current render position with a specified `style`.
    pub fn draw_decoration_grapheme(
        &mut self,
        grapheme: Grapheme,
        mut style: Style,
        mut row: u16,
        col: u16,
    ) -> bool {
        if (row as usize) < self.offset.row
            || row - self.offset.row as u16 >= self.viewport.height
            || col >= self.viewport.width
        {
            return false;
        }
        row -= self.offset.row as u16;
        // TODO is it correct to apply the whitspace style to all unicode white spaces?
        if grapheme.is_whitespace() {
            style = style.patch(self.whitespace_style);
        }

        let grapheme = match grapheme {
            Grapheme::Tab { width } => {
                let grapheme_tab_width = char_to_byte_idx(&self.virtual_tab, width);
                &self.virtual_tab[..grapheme_tab_width]
            }
            Grapheme::Other { ref g } if g == "\u{00A0}" => " ",
            Grapheme::Other { ref g } => g,
            Grapheme::Newline => " ",
        };

        self.surface.set_string(
            self.viewport.x + col,
            self.viewport.y + row,
            grapheme,
            style,
        );
        true
    }

    /// Draws a single `grapheme` at the current render position with a specified `style`.
    pub fn draw_grapheme(
        &mut self,
        grapheme: Grapheme,
        grapheme_style: GraphemeStyle,
        is_virtual: bool,
        last_indent_level: &mut usize,
        is_in_indent_area: &mut bool,
        mut position: Position,
    ) -> usize {
        if position.row < self.offset.row {
            return 0;
        }
        position.row -= self.offset.row;
        let cut_off_start = self.offset.col.saturating_sub(position.col);
        let is_whitespace = grapheme.is_whitespace();

        // TODO is it correct to apply the whitespace style to all unicode white spaces?
        let mut style = grapheme_style.syntax_style;
        if is_whitespace {
            style = style.patch(self.whitespace_style);
        }
        style = style.patch(grapheme_style.overlay_style);

        let width = grapheme.width();
        let space = if is_virtual { " " } else { &self.space };
        let nbsp = if is_virtual { " " } else { &self.nbsp };
        let nnbsp = if is_virtual { " " } else { &self.nnbsp };
        let tab = if is_virtual {
            &self.virtual_tab
        } else {
            &self.tab
        };
        let grapheme = match grapheme {
            Grapheme::Tab { width } => {
                let grapheme_tab_width = char_to_byte_idx(tab, width);
                &tab[..grapheme_tab_width]
            }
            // TODO special rendering for other whitespaces?
            Grapheme::Other { ref g } if g == " " => space,
            Grapheme::Other { ref g } if g == "\u{00A0}" => nbsp,
            Grapheme::Other { ref g } if g == "\u{202F}" => nnbsp,
            Grapheme::Other { ref g } => g,
            Grapheme::Newline => &self.newline,
        };

        let in_bounds = self.column_in_bounds(position.col, width);

        if in_bounds {
            self.surface.set_string(
                self.viewport.x + (position.col - self.offset.col) as u16,
                self.viewport.y + position.row as u16,
                grapheme,
                style,
            );
        } else if cut_off_start != 0 && cut_off_start < width {
            // partially on screen
            let rect = Rect::new(
                self.viewport.x,
                self.viewport.y + position.row as u16,
                (width - cut_off_start) as u16,
                1,
            );
            self.surface.set_style(rect, style);
        }
        if *is_in_indent_area && !is_whitespace {
            *last_indent_level = position.col;
            *is_in_indent_area = false;
        }

        width
    }

    pub fn column_in_bounds(&self, colum: usize, width: usize) -> bool {
        self.offset.col <= colum && colum + width <= self.offset.col + self.viewport.width as usize
    }

    /// Overlay indentation guides ontop of a rendered line
    /// The indentation level is computed in `draw_lines`.
    /// Therefore this function must always be called afterwards.
    pub fn draw_indent_guides(&mut self, indent_level: usize, mut row: u16) {
        if !self.draw_indent_guides || self.offset.row > row as usize {
            return;
        }
        row -= self.offset.row as u16;

        // Don't draw indent guides outside of view
        let end_indent = min(
            indent_level,
            // Add indent_width - 1 to round up, since the first visible
            // indent might be a bit after offset.col
            self.offset.col + self.viewport.width as usize + (self.indent_width as usize - 1),
        ) / self.indent_width as usize;

        for i in self.starting_indent..end_indent {
            let x = (self.viewport.x as usize + (i * self.indent_width as usize) - self.offset.col)
                as u16;
            let y = self.viewport.y + row;
            debug_assert!(self.surface.in_bounds(x, y));
            self.surface
                .set_string(x, y, &self.indent_guide_char, self.indent_guide_style);
        }
    }

    /// The terminal row that text row `y` is drawn on, or `None` when it is
    /// scrolled off the top.
    ///
    /// Text rows count from the anchor line. When the view starts partway
    /// through the virtual rows below that line, the first `offset.row` of them
    /// are above the viewport, and every later row sits that much higher.
    pub fn screen_row(&self, y: u16) -> Option<u16> {
        let y = (y as usize).checked_sub(self.offset.row)?;
        Some(self.viewport.y + y as u16)
    }

    pub fn set_string(&mut self, x: u16, y: u16, string: impl AsRef<str>, style: Style) {
        let Some(y) = self.screen_row(y) else {
            return;
        };
        self.surface.set_string(x, y, string, style)
    }

    pub fn set_stringn(
        &mut self,
        x: u16,
        y: u16,
        string: impl AsRef<str>,
        width: usize,
        style: Style,
    ) {
        let Some(y) = self.screen_row(y) else {
            return;
        };
        self.surface.set_stringn(x, y, string, width, style);
    }

    /// Sets the style of an area **within the text viewport* this accounts
    /// both for the renderers vertical offset and its viewport
    pub fn set_style(&mut self, mut area: Rect, style: Style) {
        let top = self.offset.row as u16;
        area = area.clip_top(top.saturating_sub(area.y));
        area.y = area.y.saturating_sub(top) + self.viewport.y;
        // A row below the viewport is the next split's or the statusline's, or
        // off the surface altogether. Columns are not clipped to it: the gutter
        // sits left of the viewport and is painted through here too.
        let rows = Rect {
            x: self.surface.area.x,
            width: self.surface.area.width,
            ..self.viewport
        };
        self.surface.set_style(area.intersection(rows), style);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_string_truncated(
        &mut self,
        x: u16,
        y: u16,
        string: &str,
        width: usize,
        style: impl Fn(usize) -> Style, // Map a grapheme's string offset to a style
        ellipsis: bool,
        truncate_start: bool,
    ) -> (u16, u16) {
        let Some(y) = self.screen_row(y) else {
            return (x, y);
        };
        self.surface
            .set_string_truncated(x, y, string, width, style, ellipsis, truncate_start)
    }
}

struct SyntaxHighlighter<'h, 'r, 't> {
    inner: Option<Highlighter<'h>>,
    text: RopeSlice<'r>,
    /// The character index of the next highlight event, or `usize::MAX` if the highlighter is
    /// finished.
    pos: usize,
    theme: &'t Theme,
    text_style: Style,
    style: Style,
}

impl<'h, 'r, 't> SyntaxHighlighter<'h, 'r, 't> {
    fn new(
        inner: Option<Highlighter<'h>>,
        text: RopeSlice<'r>,
        theme: &'t Theme,
        text_style: Style,
    ) -> Self {
        let mut highlighter = Self {
            inner,
            text,
            pos: 0,
            theme,
            style: text_style,
            text_style,
        };
        highlighter.update_pos();
        highlighter
    }

    fn update_pos(&mut self) {
        self.pos = self
            .inner
            .as_ref()
            .and_then(|highlighter| {
                let next_byte_idx = highlighter.next_event_offset();
                (next_byte_idx != u32::MAX).then(|| {
                    // Move the byte index to the nearest character boundary (rounding up) and
                    // convert it to a character index.
                    self.text
                        .byte_to_char(self.text.ceil_char_boundary(next_byte_idx as usize))
                })
            })
            .unwrap_or(usize::MAX);
    }

    fn advance(&mut self) {
        let Some(highlighter) = self.inner.as_mut() else {
            return;
        };

        let (event, highlights) = highlighter.advance();
        let base = match event {
            HighlightEvent::Refresh => self.text_style,
            HighlightEvent::Push => self.style,
        };

        self.style = highlights.fold(base, |acc, highlight| {
            acc.patch(self.theme.highlight(highlight))
        });
        self.update_pos();
    }
}

struct OverlayHighlighter<'t> {
    inner: syntax::OverlayHighlighter,
    pos: usize,
    theme: &'t Theme,
    style: Style,
}

impl<'t> OverlayHighlighter<'t> {
    fn new(overlays: Vec<OverlayHighlights>, theme: &'t Theme) -> Self {
        let inner = syntax::OverlayHighlighter::new(overlays);
        let mut highlighter = Self {
            inner,
            pos: 0,
            theme,
            style: Style::default(),
        };
        highlighter.update_pos();
        highlighter
    }

    fn update_pos(&mut self) {
        self.pos = self.inner.next_event_offset();
    }

    fn advance(&mut self) {
        let (event, highlights) = self.inner.advance();
        let base = match event {
            HighlightEvent::Refresh => Style::default(),
            HighlightEvent::Push => self.style,
        };

        self.style = highlights.fold(base, |acc, highlight| {
            acc.patch(self.theme.highlight(highlight))
        });
        self.update_pos();
    }
}
