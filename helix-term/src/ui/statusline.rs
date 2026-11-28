use std::borrow::Cow;

use helix_core::indent::IndentStyle;
use helix_core::{coords_at_pos, encoding, unicode::width::UnicodeWidthStr, Position};
use helix_dap::ConnectionType;
use helix_lsp::lsp::DiagnosticSeverity;
use helix_view::document::DEFAULT_LANGUAGE_NAME;
use helix_view::{
    document::Mode,
    graphics::{Color, Modifier, Rect},
    theme::Style,
    Document, Editor, View,
};

use crate::ui::{Completion, ProgressSpinners};

use helix_view::editor::StatusLineElement as StatusLineElementID;
use tui::buffer::Buffer as Surface;
use tui::text::{Span, Spans};

/// Extra statusline rows while completion chips are shown, so each chip is
/// easier to tap on a touch screen. Text is drawn on the middle row.
pub(crate) const COMPLETION_STRIP_HEIGHT: u16 = 3;
const COMPLETION_MAX_LABEL_WIDTH: usize = 16;
const COMPLETION_CHIP_PAD: usize = 1;

pub struct RenderContext<'a> {
    pub editor: &'a Editor,
    pub doc: &'a Document,
    pub view: &'a View,
    pub focused: bool,
    pub spinners: &'a ProgressSpinners,
    pub completion: Option<&'a Completion>,
    pub parts: RenderBuffer<'a>,
    available_width: u16,
}

impl<'a> RenderContext<'a> {
    pub fn new(
        editor: &'a Editor,
        doc: &'a Document,
        view: &'a View,
        focused: bool,
        spinners: &'a ProgressSpinners,
        completion: Option<&'a Completion>,
    ) -> Self {
        RenderContext {
            editor,
            doc,
            view,
            focused,
            spinners,
            completion,
            parts: RenderBuffer::default(),
            available_width: view.area.width,
        }
    }
}

#[derive(Default)]
pub struct RenderBuffer<'a> {
    pub left: Spans<'a>,
    pub center: Spans<'a>,
    pub right: Spans<'a>,
}

pub fn render(context: &mut RenderContext, viewport: Rect, surface: &mut Surface) {
    let base_style = if context.focused {
        context.editor.theme.get("ui.statusline")
    } else {
        context.editor.theme.get("ui.statusline.inactive")
    };

    let height = viewport.height.max(1);
    let text_y = viewport.y + height / 2;
    context.available_width = viewport.width;

    surface.set_style(viewport.with_height(height), base_style);

    // Left side of the status line.

    let config = context.editor.config();
    let mut reserved_spans = 0;

    for element_id in &config.statusline.left {
        let render = get_render_function(*element_id);
        (render)(context, |context, span| {
            append(&mut context.parts.left, span, base_style)
        });

        // The mode and the spinner stay visible however narrow the statusline
        // gets; the elements after them give up their columns first.
        if matches!(
            element_id,
            StatusLineElementID::Mode | StatusLineElementID::Spinner
        ) {
            reserved_spans = context.parts.left.0.len();
        }
    }

    // Right side of the status line.

    for element_id in &config.statusline.right {
        let render = get_render_function(*element_id);
        (render)(context, |context, span| {
            append(&mut context.parts.right, span, base_style)
        })
    }

    // Center of the status line.

    for element_id in &config.statusline.center {
        let render = get_render_function(*element_id);
        (render)(context, |context, span| {
            append(&mut context.parts.center, span, base_style)
        })
    }

    // Width of the empty space between the left and center area and between the center and right area.
    let spacing = 1u16;

    let right_reserved_width = context.parts.right.width().min(viewport.width as usize) as u16;
    let left_overflow = if suggestions_taking_over(context) {
        LeftSectionOverflow::PreserveStart
    } else {
        LeftSectionOverflow::PreserveEnd
    };

    if height > 1 {
        paint_completion_chips(context, viewport, surface, base_style);
    }

    let (reserved_width, left_width) = render_left_section(
        surface,
        viewport,
        text_y,
        &context.parts.left,
        reserved_spans,
        right_reserved_width,
        left_overflow,
    );

    let (right_x, right_width) = right_section(
        viewport.width,
        right_reserved_width,
        reserved_width,
    );

    let edge_width = left_width.max(right_width);
    let center_max_width = viewport
        .width
        .saturating_sub(edge_width.saturating_mul(2).saturating_add(2 * spacing));
    let center_width = center_max_width.min(context.parts.center.width() as u16);
    let center_start = viewport.x + viewport.width / 2 - center_width / 2;

    surface.set_spans(
        viewport.x + right_x,
        text_y,
        &context.parts.right,
        right_width,
    );

    surface.set_spans(center_start, text_y, &context.parts.center, center_width);
}

/// Draws the left section and returns `(reserved_width, rendered_width)`, where
/// `reserved_width` is the columns claimed by leading mode/spinner spans.
fn render_left_section(
    surface: &mut Surface,
    viewport: Rect,
    y: u16,
    left: &Spans<'_>,
    reserved_spans: usize,
    right_reserved_width: u16,
    overflow: LeftSectionOverflow,
) -> (u16, u16) {
    let reserved_width = (left.0[..reserved_spans]
        .iter()
        .map(|span| span.content.width())
        .sum::<usize>() as u16)
        .min(viewport.width);

    // The reserved columns are never given up, however little room is left over
    // for the section as a whole.
    let left_max_width = left_available_width(viewport, right_reserved_width).max(reserved_width);
    let content_width = left.width().min(u16::MAX as usize) as u16;

    if content_width <= left_max_width {
        surface.set_spans(viewport.x, y, left, left_max_width);
        return (reserved_width, content_width);
    }

    // Too narrow for the whole section: keep the reserved spans and truncate
    // only what follows them. Truncating the section as one would drop either
    // the mode and spinner (`PreserveEnd`) or the file name (`PreserveStart`).
    let reserved = Spans(left.0[..reserved_spans].to_vec());
    surface.set_spans(viewport.x, y, &reserved, reserved_width);

    let rest = Spans(left.0[reserved_spans..].to_vec());
    let rest_x = viewport.x + reserved_width;
    let rest_width = left_max_width.saturating_sub(reserved_width);

    match overflow {
        LeftSectionOverflow::PreserveStart => {
            surface.set_spans(rest_x, y, &rest, rest_width);
        }
        LeftSectionOverflow::PreserveEnd => {
            surface.set_spans_truncated(rest_x, y, &rest, rest_width);
        }
    }

    (reserved_width, left_max_width)
}

/// Where the right section starts and how many columns it may use.
///
/// It is right-aligned, but on a statusline too narrow to hold both sections it
/// would start left of `reserved` and paint over what is already there — at
/// phone width that means the diagnostics and position cover the mode and the
/// spinner, so a running command shows no activity at all. Keep it out of the
/// reserved columns and let it lose its own tail instead.
fn right_section(viewport_width: u16, right_width: u16, reserved: u16) -> (u16, u16) {
    let x = viewport_width
        .saturating_sub(right_width)
        .max(reserved.min(viewport_width));

    (x, viewport_width.saturating_sub(x))
}

#[derive(Clone, Copy)]
enum LeftSectionOverflow {
    PreserveStart,
    PreserveEnd,
}

fn left_available_width(viewport: Rect, right_reserved_width: u16) -> u16 {
    if right_reserved_width == 0 {
        viewport.width
    } else {
        viewport
            .width
            .saturating_sub(right_reserved_width.saturating_add(1))
    }
}

pub fn completion_suggestion_index_at(
    context: &mut RenderContext,
    viewport: Rect,
    column: u16,
    row: u16,
) -> Option<usize> {
    if row < viewport.y
        || row >= viewport.y.saturating_add(viewport.height)
        || column < viewport.left()
        || column >= viewport.right()
    {
        return None;
    }

    context.available_width = viewport.width;

    let (left_elements, center_elements, right_elements) = {
        let config = context.editor.config();
        let statusline = &config.statusline;
        (
            statusline.left.clone(),
            statusline.center.clone(),
            statusline.right.clone(),
        )
    };

    let left = section_layout(context, &left_elements);
    let right = section_layout(context, &right_elements);
    let center = section_layout(context, &center_elements);

    let spacing = 1u16;
    let left_width = left.width.min(u16::MAX as usize) as u16;
    let right_width = right.width.min(u16::MAX as usize) as u16;
    let edge_width = left_width.max(right_width);
    let center_max_width = viewport
        .width
        .saturating_sub(edge_width.saturating_mul(2).saturating_add(2 * spacing));
    let center_width = center_max_width.min(center.width.min(u16::MAX as usize) as u16);
    let left_visible_width = if suggestions_taking_over(context) {
        left_width.min(left_available_width(viewport, right_width))
    } else {
        left_width
    };

    let center_start = viewport.x + viewport.width / 2 - center_width / 2;
    let right_start = viewport.x + viewport.width.saturating_sub(right_width);

    hit_test_completion_suggestion(&center, center_start, center_width, viewport, column)
        .or_else(|| {
            hit_test_completion_suggestion(&right, right_start, right_width, viewport, column)
        })
        .or_else(|| {
            hit_test_completion_suggestion(&left, viewport.x, left_visible_width, viewport, column)
        })
}

#[derive(Default)]
struct SectionLayout {
    width: usize,
    suggestions: Vec<CompletionSuggestionRange>,
}

struct CompletionSuggestionRange {
    start: usize,
    end: usize,
    index: usize,
    style: Style,
}

fn section_layout(context: &mut RenderContext, elements: &[StatusLineElementID]) -> SectionLayout {
    let mut layout = SectionLayout::default();

    for element_id in elements {
        if matches!(element_id, StatusLineElementID::CompletionSuggestions) {
            for part in completion_suggestion_spans(context) {
                let span_width = part.span.content.width();
                if let Some(index) = part.index {
                    layout.suggestions.push(CompletionSuggestionRange {
                        start: layout.width,
                        end: layout.width + span_width,
                        index,
                        style: part.span.style,
                    });
                }
                layout.width += span_width;
            }
        } else {
            let render = get_render_function(*element_id);
            let span_count_before = context.parts.left.0.len();
            let width_before = context.parts.left.width();
            (render)(context, |context, span| {
                context.parts.left.0.push(span);
            });
            layout.width += context.parts.left.width() - width_before;
            context.parts.left.0.truncate(span_count_before);
        }
    }

    layout
}

fn hit_test_completion_suggestion(
    layout: &SectionLayout,
    section_start: u16,
    section_width: u16,
    viewport: Rect,
    column: u16,
) -> Option<usize> {
    let section_start = section_start as usize;
    let section_end = section_start + section_width as usize;
    let viewport_start = viewport.left() as usize;
    let viewport_end = viewport.right() as usize;
    let column = column as usize;

    if column < section_start.max(viewport_start) || column >= section_end.min(viewport_end) {
        return None;
    }

    let relative_column = column.saturating_sub(section_start);
    layout
        .suggestions
        .iter()
        .find(|range| relative_column >= range.start && relative_column < range.end)
        .map(|range| range.index)
}

fn paint_completion_chips(
    context: &mut RenderContext,
    viewport: Rect,
    surface: &mut Surface,
    base_style: Style,
) {
    let (left_elements, center_elements, right_elements) = {
        let config = context.editor.config();
        let statusline = &config.statusline;
        (
            statusline.left.clone(),
            statusline.center.clone(),
            statusline.right.clone(),
        )
    };

    let left = section_layout(context, &left_elements);
    let right = section_layout(context, &right_elements);
    let center = section_layout(context, &center_elements);

    let spacing = 1u16;
    let left_width = left.width.min(u16::MAX as usize) as u16;
    let right_width = right.width.min(u16::MAX as usize) as u16;
    let edge_width = left_width.max(right_width);
    let center_max_width = viewport
        .width
        .saturating_sub(edge_width.saturating_mul(2).saturating_add(2 * spacing));
    let center_width = center_max_width.min(center.width.min(u16::MAX as usize) as u16);
    let left_visible_width = if suggestions_taking_over(context) {
        left_width.min(left_available_width(viewport, right_width))
    } else {
        left_width
    };

    let center_start = viewport.x + viewport.width / 2 - center_width / 2;
    let right_start = viewport.x + viewport.width.saturating_sub(right_width);

    paint_section_chips(
        &center,
        center_start,
        center_width,
        viewport,
        surface,
        base_style,
    );
    paint_section_chips(
        &right,
        right_start,
        right_width,
        viewport,
        surface,
        base_style,
    );
    paint_section_chips(
        &left,
        viewport.x,
        left_visible_width,
        viewport,
        surface,
        base_style,
    );
}

fn paint_section_chips(
    layout: &SectionLayout,
    section_start: u16,
    section_width: u16,
    viewport: Rect,
    surface: &mut Surface,
    base_style: Style,
) {
    let section_end = section_start.saturating_add(section_width);
    let clip_start = viewport.left().max(section_start);
    let clip_end = viewport.right().min(section_end);

    for range in &layout.suggestions {
        let start = section_start.saturating_add(range.start.min(u16::MAX as usize) as u16);
        let end = section_start.saturating_add(range.end.min(u16::MAX as usize) as u16);
        let x = start.max(clip_start);
        let x_end = end.min(clip_end);
        if x_end <= x {
            continue;
        }
        surface.set_style(
            Rect::new(x, viewport.y, x_end - x, viewport.height),
            base_style.patch(range.style),
        );
    }
}

fn append<'a>(buffer: &mut Spans<'a>, mut span: Span<'a>, base_style: Style) {
    span.style = base_style.patch(span.style);
    buffer.0.push(span);
}

fn get_render_function<'a, F>(element_id: StatusLineElementID) -> impl Fn(&mut RenderContext<'a>, F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    match element_id {
        helix_view::editor::StatusLineElement::Mode => render_mode,
        helix_view::editor::StatusLineElement::DebugSession => render_debug_session,
        helix_view::editor::StatusLineElement::Spinner => render_spinner,
        helix_view::editor::StatusLineElement::FileBaseName => render_file_base_name,
        helix_view::editor::StatusLineElement::FileName => render_file_name,
        helix_view::editor::StatusLineElement::FileAbsolutePath => render_file_absolute_path,
        helix_view::editor::StatusLineElement::FileModificationIndicator => {
            render_file_modification_indicator
        }
        helix_view::editor::StatusLineElement::ReadOnlyIndicator => render_read_only_indicator,
        helix_view::editor::StatusLineElement::FileEncoding => render_file_encoding,
        helix_view::editor::StatusLineElement::FileLineEnding => render_file_line_ending,
        helix_view::editor::StatusLineElement::FileIndentStyle => render_file_indent_style,
        helix_view::editor::StatusLineElement::FileType => render_file_type,
        helix_view::editor::StatusLineElement::Diagnostics => render_diagnostics,
        helix_view::editor::StatusLineElement::WorkspaceDiagnostics => render_workspace_diagnostics,
        helix_view::editor::StatusLineElement::Selections => render_selections,
        helix_view::editor::StatusLineElement::PrimarySelectionLength => {
            render_primary_selection_length
        }
        helix_view::editor::StatusLineElement::Position => render_position,
        helix_view::editor::StatusLineElement::PositionPercentage => render_position_percentage,
        helix_view::editor::StatusLineElement::TotalLineNumbers => render_total_line_numbers,
        helix_view::editor::StatusLineElement::Separator => render_separator,
        helix_view::editor::StatusLineElement::Spacer => render_spacer,
        helix_view::editor::StatusLineElement::VersionControl => render_version_control,
        helix_view::editor::StatusLineElement::ReviewSession => render_review_session,
        helix_view::editor::StatusLineElement::Register => render_register,
        helix_view::editor::StatusLineElement::CurrentWorkingDirectory => render_cwd,
        helix_view::editor::StatusLineElement::CompletionSuggestions => {
            render_completion_suggestions
        }
    }
}

fn render_mode<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    if suggestions_taking_over(context) {
        return;
    }
    let visible = context.focused;
    let config = context.editor.config();
    let modenames = &config.statusline.mode;
    let mode_str: &str = if visible && context.editor.focused_review_thread().is_some() {
        if context.editor.diff.reviews.composing.is_some() {
            "COMMENT"
        } else {
            "REVIEW"
        }
    } else if context.editor.dap_console_doc() == Some(context.doc.id()) {
        match context.editor.mode() {
            Mode::Insert => "INPUT",
            Mode::Normal => "BROWSE",
            Mode::Select => "SELECT",
        }
    } else {
        match context.editor.mode() {
            Mode::Insert => &modenames.insert,
            Mode::Select => &modenames.select,
            Mode::Normal => &modenames.normal,
        }
    };
    let content = if visible {
        format!(" {mode_str} ")
    } else {
        // If not focused, explicitly leave an empty space instead of returning None.
        " ".repeat(mode_str.width() + 2)
    };
    let style = if visible && config.color_modes {
        match context.editor.mode() {
            Mode::Insert => context.editor.theme.get("ui.statusline.insert"),
            Mode::Select => context.editor.theme.get("ui.statusline.select"),
            Mode::Normal => context.editor.theme.get("ui.statusline.normal"),
        }
    } else {
        Style::default()
    };
    write(context, Span::styled(content, style));
}

/// While a debug session runs: ` DEBUG hython-bin pid 1234 · stopped `, in the
/// theme's `ui.statusline.debug`, or else in its error colour.
fn render_debug_session<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    let Some(debugger) = context.editor.debug_adapters.get_active_client() else {
        return;
    };
    let target = debugger
        .target
        .as_deref()
        .unwrap_or(match debugger.connection_type() {
            Some(ConnectionType::Launch) => "launched",
            _ => "attached",
        });
    // A thread is selected only while it is stopped.
    let state = match debugger.thread_id {
        Some(_) => "stopped",
        None => "running",
    };
    let busy = context
        .editor
        .dap_console_busy()
        .map(|label| format!(" · {label}"))
        .unwrap_or_default();
    let content = format!(" DEBUG {target} · {state}{busy} ");

    if !context.focused {
        // Like the mode, keep the room so the rest lines up across views.
        write(context, " ".repeat(content.width()).into());
        return;
    }
    let theme = &context.editor.theme;
    let style = theme
        .try_get_exact("ui.statusline.debug")
        .unwrap_or_else(|| {
            Style::default()
                .bg(theme.get("error").fg.unwrap_or(Color::Red))
                .fg(theme.get("ui.background").bg.unwrap_or(Color::Black))
                .add_modifier(Modifier::BOLD)
        });
    write(context, Span::styled(content, style));
}

// TODO think about handling multiple language servers
fn render_spinner<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    let frame = context
        .doc
        .language_servers()
        .next()
        .and_then(|srv| {
            context
                .spinners
                .get(srv.id())
                .and_then(|spinner| spinner.frame())
        })
        .map(Cow::Borrowed)
        // Fall back to the activity spinner of a running `:insert-stream-output`,
        // which also counts the commands queued behind it.
        .or_else(|| crate::commands::stream_spinner_frame(context.doc.id()).map(Cow::Owned));

    write(
        context,
        // Even if there's no spinner; reserve its space to avoid elements frequently shifting.
        frame.unwrap_or(Cow::Borrowed(" ")).into(),
    );
}

fn render_diagnostics<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    use helix_core::diagnostic::Severity;
    let (hints, info, warnings, errors) =
        context
            .doc
            .diagnostics()
            .iter()
            .fold((0, 0, 0, 0), |mut counts, diag| {
                match diag.severity {
                    Some(Severity::Hint) | None => counts.0 += 1,
                    Some(Severity::Info) => counts.1 += 1,
                    Some(Severity::Warning) => counts.2 += 1,
                    Some(Severity::Error) => counts.3 += 1,
                }
                counts
            });

    for sev in &context.editor.config().statusline.diagnostics {
        match sev {
            Severity::Hint if hints > 0 => {
                write(context, Span::styled("●", context.editor.theme.get("hint")));
                write(context, format!(" {} ", hints).into());
            }
            Severity::Info if info > 0 => {
                write(context, Span::styled("●", context.editor.theme.get("info")));
                write(context, format!(" {} ", info).into());
            }
            Severity::Warning if warnings > 0 => {
                write(
                    context,
                    Span::styled("●", context.editor.theme.get("warning")),
                );
                write(context, format!(" {} ", warnings).into());
            }
            Severity::Error if errors > 0 => {
                write(
                    context,
                    Span::styled("●", context.editor.theme.get("error")),
                );
                write(context, format!(" {} ", errors).into());
            }
            _ => {}
        }
    }
}

fn render_workspace_diagnostics<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    use helix_core::diagnostic::Severity;
    let (hints, info, warnings, errors) = context.editor.diagnostics.values().flatten().fold(
        (0u32, 0u32, 0u32, 0u32),
        |mut counts, (diag, _)| {
            match diag.severity {
                // PERF: For large workspace diagnostics, this loop can be very tight.
                //
                // Most often the diagnostics will be for warnings and errors.
                // Errors should tend to be fixed fast, leaving warnings as the most common.
                Some(DiagnosticSeverity::WARNING) => counts.2 += 1,
                Some(DiagnosticSeverity::ERROR) => counts.3 += 1,
                Some(DiagnosticSeverity::HINT) => counts.0 += 1,
                Some(DiagnosticSeverity::INFORMATION) => counts.1 += 1,
                // Fallback to `hint`.
                _ => counts.0 += 1,
            }
            counts
        },
    );

    let sevs_to_show = &context.editor.config().statusline.workspace_diagnostics;

    // Avoid showing the " W " if no diagnostic counts will be shown.
    if !sevs_to_show.iter().any(|sev| match sev {
        Severity::Hint => hints != 0,
        Severity::Info => info != 0,
        Severity::Warning => warnings != 0,
        Severity::Error => errors != 0,
    }) {
        return;
    }

    write(context, " W ".into());

    for sev in sevs_to_show {
        match sev {
            Severity::Hint if hints > 0 => {
                write(context, Span::styled("●", context.editor.theme.get("hint")));
                write(context, format!(" {} ", hints).into());
            }
            Severity::Info if info > 0 => {
                write(context, Span::styled("●", context.editor.theme.get("info")));
                write(context, format!(" {} ", info).into());
            }
            Severity::Warning if warnings > 0 => {
                write(
                    context,
                    Span::styled("●", context.editor.theme.get("warning")),
                );
                write(context, format!(" {} ", warnings).into());
            }
            Severity::Error if errors > 0 => {
                write(
                    context,
                    Span::styled("●", context.editor.theme.get("error")),
                );
                write(context, format!(" {} ", errors).into());
            }
            _ => {}
        }
    }
}

fn render_selections<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    if suggestions_taking_over(context) {
        return;
    }
    let selection = context.doc.selection(context.view.id);
    let count = selection.len();
    write(
        context,
        if count == 1 {
            " 1 sel ".into()
        } else {
            format!(" {}/{count} sels ", selection.primary_index() + 1).into()
        },
    );
}

fn render_primary_selection_length<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    if suggestions_taking_over(context) {
        return;
    }
    let tot_sel = context.doc.selection(context.view.id).primary().len();
    write(
        context,
        format!(" {} char{} ", tot_sel, if tot_sel == 1 { "" } else { "s" }).into(),
    );
}

fn get_position(context: &RenderContext) -> Position {
    coords_at_pos(
        context.doc.text().slice(..),
        context
            .doc
            .selection(context.view.id)
            .primary()
            .cursor(context.doc.text().slice(..)),
    )
}

fn render_position<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    if suggestions_taking_over(context) {
        return;
    }
    let position = get_position(context);
    write(
        context,
        format!(" {}:{} ", position.row + 1, position.col + 1).into(),
    );
}

fn render_total_line_numbers<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    if suggestions_taking_over(context) {
        return;
    }
    let total_line_numbers = context.doc.text().len_lines();

    write(context, format!(" {} ", total_line_numbers).into());
}

fn render_position_percentage<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    if suggestions_taking_over(context) {
        return;
    }
    let position = get_position(context);
    let maxrows = context.doc.text().len_lines();
    write(
        context,
        format!("{}%", (position.row + 1) * 100 / maxrows).into(),
    );
}

fn render_file_encoding<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    let enc = context.doc.encoding();

    if enc != encoding::UTF_8 {
        write(context, format!(" {} ", enc.name()).into());
    }
}

fn render_file_line_ending<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    use helix_core::LineEnding::*;
    let line_ending = match context.doc.line_ending {
        Crlf => "CRLF",
        LF => "LF",
        #[cfg(feature = "unicode-lines")]
        VT => "VT", // U+000B -- VerticalTab
        #[cfg(feature = "unicode-lines")]
        FF => "FF", // U+000C -- FormFeed
        #[cfg(feature = "unicode-lines")]
        CR => "CR", // U+000D -- CarriageReturn
        #[cfg(feature = "unicode-lines")]
        Nel => "NEL", // U+0085 -- NextLine
        #[cfg(feature = "unicode-lines")]
        LS => "LS", // U+2028 -- Line Separator
        #[cfg(feature = "unicode-lines")]
        PS => "PS", // U+2029 -- ParagraphSeparator
    };

    write(context, format!(" {} ", line_ending).into());
}

fn render_file_type<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    let file_type = context.doc.language_name().unwrap_or(DEFAULT_LANGUAGE_NAME);

    write(context, format!(" {} ", file_type).into());
}

fn render_file_name<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    if suggestions_taking_over(context) {
        return;
    }
    let title = console_title(context).unwrap_or_else(|| {
        format!(
            " {}{} ",
            context.editor.comparison_label(context.view.id),
            context.doc.display_name()
        )
    });

    write(context, title.into());
}

fn render_file_absolute_path<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    if suggestions_taking_over(context) {
        return;
    }
    let title = console_title(context).unwrap_or_else(|| {
        if context.doc.git_revision.is_some() {
            return format!(
                " {}{} ",
                context.editor.comparison_label(context.view.id),
                context.doc.display_name()
            );
        }
        let path = context.doc.path();
        let path = path
            .as_ref()
            .map(|p| p.to_string_lossy())
            .unwrap_or_else(|| context.doc.display_name());
        format!(
            " {}{} ",
            context.editor.comparison_label(context.view.id),
            path
        )
    });

    write(context, title.into());
}

fn render_file_modification_indicator<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    let title = if context.doc.is_modified() {
        "[+]"
    } else {
        "   "
    };

    write(context, title.into());
}

fn render_read_only_indicator<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    let title = if context.doc.readonly {
        " [readonly] "
    } else {
        ""
    };
    write(context, title.into());
}

fn render_file_base_name<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    if suggestions_taking_over(context) {
        return;
    }
    let title = console_title(context).unwrap_or_else(|| {
        if context.doc.git_revision.is_some() {
            return format!(
                " {}{} ",
                context.editor.comparison_label(context.view.id),
                context.doc.display_name()
            );
        }
        let rel_path = context.doc.relative_path();
        let path = rel_path
            .as_ref()
            .and_then(|p| p.file_name().map(|s| s.to_string_lossy()))
            .unwrap_or_else(|| context.doc.display_name());
        format!(
            " {}{} ",
            context.editor.comparison_label(context.view.id),
            path
        )
    });

    write(context, title.into());
}

fn console_title(context: &RenderContext<'_>) -> Option<String> {
    if context.editor.dap_console_doc() != Some(context.doc.id()) {
        return None;
    }
    let mut title = format!(" {}", context.doc.display_name());
    if let Some(debugger) = context.editor.debug_adapters.get_active_client() {
        if let Some(frame) = debugger.current_stack_frame() {
            let path = frame
                .source
                .as_ref()
                .and_then(|source| source.path.as_ref())
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy());
            title.push_str(&format!(
                " · #{} {}",
                debugger.active_frame.unwrap_or(0),
                frame.name
            ));
            if let Some(path) = path {
                title.push_str(&format!(" {path}:{}", frame.line));
            }
        }
    }
    title.push(' ');
    Some(title)
}

fn render_separator<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    let sep = &context.editor.config().statusline.separator;
    let style = context.editor.theme.get("ui.statusline.separator");

    write(context, Span::styled(sep.to_string(), style));
}

fn render_spacer<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    write(context, " ".into());
}

/// The active review conversation, and how many drafts are waiting to be sent.
///
/// Read-only: this must not claim a session, or merely showing the statusline
/// would start a conversation for every buffer that is opened.
fn render_review_session<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    let Some(session) = &context.editor.diff.session else {
        return;
    };
    let pending = context.editor.diff.reviews.pending_count();
    let display = if pending > 0 {
        format!("{} +{pending}", session.name)
    } else {
        session.name.clone()
    };
    write(context, display.into());
}

fn render_version_control<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    if suggestions_taking_over(context) {
        return;
    }
    let head = context
        .doc
        .version_control_head()
        .unwrap_or_default()
        .to_string();

    write(context, head.into());
}

fn render_register<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    if let Some(reg) = context.editor.selected_register {
        write(context, format!(" reg={} ", reg).into())
    }
}

fn render_file_indent_style<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    let style = context.doc.indent_style;

    write(
        context,
        match style {
            IndentStyle::Tabs => " tabs ".into(),
            IndentStyle::Spaces(indent) => {
                format!(" {} space{} ", indent, if indent == 1 { "" } else { "s" }).into()
            }
        },
    );
}

fn render_cwd<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    if suggestions_taking_over(context) {
        return;
    }
    let cwd = helix_stdx::env::current_working_dir();
    let cwd = cwd
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    write(context, cwd.into())
}

/// True when completion suggestions are currently being rendered in the statusline
/// and are therefore allowed to hide path elements to free up space.
fn suggestions_taking_over(context: &RenderContext) -> bool {
    context.focused && completions_take_over(context.editor, context.doc, context.completion)
}

pub(crate) fn completions_take_over(
    editor: &Editor,
    doc: &Document,
    completion: Option<&Completion>,
) -> bool {
    use helix_view::editor::CompletionDisplay;
    if editor.mode() != Mode::Insert {
        return false;
    }
    let Some(completion) = completion else {
        return false;
    };
    if completion.is_empty() {
        return false;
    }
    if matches!(doc.completion_display(), CompletionDisplay::Popup) {
        return false;
    }
    let cfg = &editor.config().statusline;
    cfg.left
        .iter()
        .chain(cfg.center.iter())
        .chain(cfg.right.iter())
        .any(|e| matches!(e, StatusLineElementID::CompletionSuggestions))
}

pub(crate) fn strip_height(
    editor: &Editor,
    doc: &Document,
    completion: Option<&Completion>,
    view_height: u16,
) -> u16 {
    if completions_take_over(editor, doc, completion) {
        COMPLETION_STRIP_HEIGHT.min(view_height).max(1)
    } else {
        1
    }
}

pub(crate) fn area_for_view(view: &View, height: u16) -> Rect {
    let height = height.min(view.area.height).max(1);
    view.area.clip_top(view.area.height.saturating_sub(height))
}

fn render_completion_suggestions<'a, F>(context: &mut RenderContext<'a>, write: F)
where
    F: Fn(&mut RenderContext<'a>, Span<'a>) + Copy,
{
    for part in completion_suggestion_spans(context) {
        write(context, part.span);
    }
}

struct CompletionSuggestionSpan<'a> {
    span: Span<'a>,
    index: Option<usize>,
}

fn completion_item_label(item: &crate::handlers::completion::CompletionItem) -> &str {
    use crate::handlers::completion::{CompletionItem, LspCompletionItem};
    use helix_core::CompletionItem as CoreCompletionItem;

    match item {
        CompletionItem::Lsp(LspCompletionItem { item, .. }) => item.label.as_str(),
        CompletionItem::Other(CoreCompletionItem { label, .. }) => label.as_ref(),
    }
}

fn format_completion_chip(label: &str) -> String {
    let mut chip = String::with_capacity(COMPLETION_MAX_LABEL_WIDTH + COMPLETION_CHIP_PAD * 2 + 1);
    for _ in 0..COMPLETION_CHIP_PAD {
        chip.push(' ');
    }
    for (i, ch) in label.chars().enumerate() {
        if i >= COMPLETION_MAX_LABEL_WIDTH {
            chip.push('…');
            break;
        }
        chip.push(ch);
    }
    for _ in 0..COMPLETION_CHIP_PAD {
        chip.push(' ');
    }
    chip
}

fn completion_suggestion_spans<'a>(
    context: &RenderContext<'a>,
) -> Vec<CompletionSuggestionSpan<'a>> {
    use helix_view::editor::CompletionDisplay;

    if !context.focused || context.editor.mode() != Mode::Insert {
        return Vec::new();
    }
    if matches!(context.doc.completion_display(), CompletionDisplay::Popup) {
        return Vec::new();
    }
    let Some(completion) = context.completion else {
        return Vec::new();
    };

    let items: Vec<_> = completion.matched_items().collect();
    if items.is_empty() {
        return Vec::new();
    }

    let max_width = context.available_width as usize;
    let selected = completion.cursor().unwrap_or(0).min(items.len() - 1);
    let chip_width =
        |index: usize| format_completion_chip(completion_item_label(items[index].0)).width();

    // Keep the selected item visible, fill left first, then pack leftovers to the right.
    let mut start = selected;
    let mut end = selected + 1;
    let mut used = chip_width(selected);
    while start > 0 {
        let width = chip_width(start - 1);
        if used.saturating_add(width) > max_width {
            break;
        }
        used += width;
        start -= 1;
    }
    while end < items.len() {
        let width = chip_width(end);
        if used.saturating_add(width) > max_width {
            break;
        }
        used += width;
        end += 1;
    }

    let unselected_style = context.editor.theme.get("ui.menu");
    let selected_style = context.editor.theme.get("ui.menu.selected");

    items[start..end]
        .iter()
        .enumerate()
        .map(|(relative_index, (item, is_selected))| {
            let style = if *is_selected {
                selected_style
            } else {
                unselected_style
            };
            CompletionSuggestionSpan {
                span: Span::styled(format_completion_chip(completion_item_label(item)), style),
                index: Some(start + relative_index),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{borrow::Cow, path::Path, sync::Arc};

    use arc_swap::{access::Map, ArcSwap};
    use helix_core::{completion::CompletionProvider, syntax, Selection, Transaction};
    use helix_view::{
        document::Mode,
        editor::{Action, CompletionDisplay, StatusLineElement},
        graphics::Rect,
        theme, Editor,
    };

    use crate::{
        config::Config as AppConfig,
        handlers,
        handlers::completion::CompletionItem,
        ui::{Completion, ProgressSpinners},
    };

    use super::{
        completion_suggestion_index_at, render, strip_height, RenderContext, Surface,
        COMPLETION_STRIP_HEIGHT,
    };

    struct TestHarness {
        _runtime: tokio::runtime::Runtime,
        app_config: Arc<ArcSwap<AppConfig>>,
        editor: Editor,
    }

    impl TestHarness {
        fn new() -> Self {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _guard = runtime.enter();

            let mut app_config = AppConfig::default();
            app_config.editor.statusline.left = vec![
                StatusLineElement::Mode,
                StatusLineElement::FileName,
                StatusLineElement::CompletionSuggestions,
            ];
            app_config.editor.statusline.right =
                vec![StatusLineElement::Position, StatusLineElement::Selections];

            let app_config = Arc::new(ArcSwap::from_pointee(app_config));
            let handlers = handlers::setup(Arc::clone(&app_config));
            let editor_config =
                Arc::new(Map::new(Arc::clone(&app_config), |config: &AppConfig| {
                    &config.editor
                }));

            let mut editor = Editor::new(
                Rect::new(0, 0, 40, 5),
                Arc::new(theme::Loader::new(&[])),
                Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
                editor_config,
                handlers,
            );
            editor.new_file(Action::VerticalSplit);
            editor.mode = Mode::Insert;

            let (view, doc) = current!(editor);
            doc.set_selection(view.id, Selection::point(0));
            doc.set_path(Some(Path::new("src/main.rs")));

            Self {
                _runtime: runtime,
                app_config,
                editor,
            }
        }

        fn set_completion_display(&self, completion_display: CompletionDisplay) {
            let mut config = (*self.app_config.load_full()).clone();
            config.editor.completion_display = completion_display;
            self.app_config.store(Arc::new(config));
        }

        fn set_statusline_left(&self, left: Vec<StatusLineElement>) {
            let mut config = (*self.app_config.load_full()).clone();
            config.editor.statusline.left = left;
            self.app_config.store(Arc::new(config));
        }
    }

    fn test_completion(editor: &Editor, labels: &[&str]) -> Completion {
        let (_, doc) = current_ref!(editor);
        let items = labels
            .iter()
            .map(|label| {
                CompletionItem::Other(helix_core::CompletionItem {
                    transaction: Transaction::new(doc.text()),
                    label: Cow::Owned((*label).to_owned()),
                    kind: Cow::Borrowed(""),
                    documentation: None,
                    provider: CompletionProvider::Word,
                })
            })
            .collect();

        Completion::new(editor, items, 0, false)
    }

    fn render_statusline(
        editor: &Editor,
        completion: Option<&Completion>,
        width: u16,
    ) -> Vec<String> {
        let (view, doc) = current_ref!(editor);
        let height = strip_height(editor, doc, completion, view.area.height);
        let viewport = Rect::new(0, 0, width, height);
        let mut surface = Surface::empty(viewport);
        let spinners = ProgressSpinners::default();
        let mut context = RenderContext::new(editor, doc, view, true, &spinners, completion);

        render(&mut context, viewport, &mut surface);

        (0..height)
            .map(|y| {
                let mut line = String::new();
                for x in 0..width {
                    line.push_str(&surface.get(x, y).unwrap().symbol);
                }
                line.trim_end().to_owned()
            })
            .collect()
    }

    fn text_row(rows: &[String]) -> &str {
        &rows[rows.len() / 2]
    }

    #[test]
    fn statusline_completion_respects_display_mode_and_editor_mode() {
        let mut harness = TestHarness::new();
        let completion = test_completion(&harness.editor, &["alpha", "beta", "gamma"]);

        harness.set_completion_display(CompletionDisplay::Statusline);
        harness.editor.mode = Mode::Insert;
        let rows = render_statusline(&harness.editor, Some(&completion), 26);
        assert_eq!(
            COMPLETION_STRIP_HEIGHT as usize,
            rows.len(),
            "completion strip should grow so chips are easier to tap: {rows:?}"
        );
        let line = text_row(&rows);
        assert!(line.contains("alpha"));
        assert!(line.contains("beta"));
        assert!(
            line.contains("alpha  beta"),
            "adjacent chips should be packed without an extra gap: {line:?}"
        );
        assert!(
            !line.contains("alpha   beta"),
            "packed chips should not keep a separator column: {line:?}"
        );
        assert!(!line.contains("src/main.rs"));
        assert!(!line.contains("1:1"));
        assert!(
            !line.contains("INS"),
            "mode indicator should be hidden while completion suggestions are shown: {line:?}"
        );
        assert!(
            !line.contains("1 sel"),
            "selection counter should be hidden while completion suggestions are shown: {line:?}"
        );
        assert!(
            line.contains("gamma"),
            "freed space should allow an extra completion entry: {line:?}"
        );
        for (i, row) in rows.iter().enumerate() {
            if i == rows.len() / 2 {
                continue;
            }
            assert!(
                !row.contains("alpha") && !row.contains("beta") && !row.contains("gamma"),
                "padding row {i} should be empty of labels: {row:?}"
            );
        }

        let beta_column = line.find("beta").expect("beta should render") as u16;
        let (view, doc) = current_ref!(harness.editor);
        let viewport = Rect::new(0, 0, 26, COMPLETION_STRIP_HEIGHT);
        let spinners = ProgressSpinners::default();
        let mut context = RenderContext::new(
            &harness.editor,
            doc,
            view,
            true,
            &spinners,
            Some(&completion),
        );
        for row in 0..COMPLETION_STRIP_HEIGHT {
            assert_eq!(
                Some(1),
                completion_suggestion_index_at(&mut context, viewport, beta_column, row),
                "padding rows should share the chip's tap target, row {row}"
            );
        }
        assert_eq!(
            None,
            completion_suggestion_index_at(
                &mut context,
                viewport,
                beta_column,
                COMPLETION_STRIP_HEIGHT
            )
        );

        // Packed chips: " alpha " (7) + " beta " (6) + " gamma " (7) = 20.
        let packed_rows = render_statusline(&harness.editor, Some(&completion), 20);
        let packed_line = text_row(&packed_rows);
        assert!(
            packed_line.contains("gamma"),
            "packing should fit an extra chip in the same width: {packed_line:?}"
        );

        let narrow_rows = render_statusline(&harness.editor, Some(&completion), 19);
        let narrow_line = text_row(&narrow_rows);
        assert!(
            narrow_line.contains("alpha"),
            "statusline row: {narrow_line:?}"
        );
        assert!(
            narrow_line.contains("beta"),
            "statusline row: {narrow_line:?}"
        );
        assert!(
            !narrow_line.contains("gamma"),
            "statusline row: {narrow_line:?}"
        );

        harness.set_completion_display(CompletionDisplay::Popup);
        harness.editor.mode = Mode::Insert;
        let rows = render_statusline(&harness.editor, Some(&completion), 40);
        assert_eq!(
            1,
            rows.len(),
            "popup display should keep a one-row statusline"
        );
        let line = text_row(&rows);
        assert!(line.contains("src/main.rs"));
        assert!(line.contains("1:1"));
        assert!(!line.contains("alpha"));
        assert!(
            line.contains("INS"),
            "mode indicator should reappear once statusline completions are not in use: {line:?}"
        );
        assert!(
            line.contains("1 sel"),
            "selection counter should reappear once statusline completions are not in use: {line:?}"
        );

        harness.set_completion_display(CompletionDisplay::Both);
        harness.editor.mode = Mode::Normal;
        let rows = render_statusline(&harness.editor, Some(&completion), 40);
        let line = text_row(&rows);
        assert!(line.contains("src/main.rs"));
        assert!(line.contains("1:1"));
        assert!(!line.contains("alpha"));
        assert!(
            line.contains("NOR"),
            "mode indicator should be visible outside insert mode: {line:?}"
        );
        assert!(line.contains("1 sel"));

        // Per-language override: markdown uses statusline while other languages keep default popup.
        let lang_config: syntax::config::Configuration = toml::from_str(
            r#"
            [[language]]
            name = "markdown"
            scope = "source.md"
            file-types = ["md"]
            completion-display = "statusline"

            [[language]]
            name = "rust"
            scope = "source.rust"
            file-types = ["rs"]
            "#,
        )
        .expect("language config should deserialize");
        let loader = syntax::Loader::new(lang_config).expect("syntax loader should initialize");
        harness.editor.syn_loader.store(Arc::new(loader));

        harness.set_completion_display(CompletionDisplay::Popup);
        harness.editor.mode = Mode::Insert;

        {
            let syn_loader = harness.editor.syn_loader.load();
            let (_, doc) = current!(harness.editor);
            doc.set_path(Some(Path::new("notes.md")));
            doc.detect_language(&syn_loader);
        }
        let rows = render_statusline(&harness.editor, Some(&completion), 30);
        assert_eq!(COMPLETION_STRIP_HEIGHT as usize, rows.len());
        assert!(text_row(&rows).contains("alpha"));
        assert!(!text_row(&rows).contains("notes.md"));

        {
            let syn_loader = harness.editor.syn_loader.load();
            let (_, doc) = current!(harness.editor);
            doc.set_path(Some(Path::new("src/main.rs")));
            doc.detect_language(&syn_loader);
        }
        let rows = render_statusline(&harness.editor, Some(&completion), 40);
        assert_eq!(1, rows.len());
        assert!(text_row(&rows).contains("src/main.rs"));
        assert!(!text_row(&rows).contains("alpha"));
    }

    #[test]
    fn statusline_spinner_falls_back_to_insert_stream_output() {
        const DOTS: [&str; 8] = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];

        let harness = TestHarness::new();
        harness.set_statusline_left(vec![
            StatusLineElement::Mode,
            StatusLineElement::Spinner,
            StatusLineElement::FileName,
        ]);

        let idle_rows = render_statusline(&harness.editor, None, 40);
        let idle = text_row(&idle_rows);
        assert!(
            DOTS.iter().all(|glyph| !idle.contains(glyph)),
            "idle statusline should not show a stream spinner: {idle:?}"
        );

        let doc_id = current_ref!(harness.editor).1.id();
        // Distinct generation so a parallel stream-spinner unit test cannot
        // Drop-clear this session if it overwrites the global.
        let _guard = crate::commands::StreamSpinnerGuard::start(u64::MAX, doc_id);
        let running_rows = render_statusline(&harness.editor, None, 40);
        let running = text_row(&running_rows);
        assert!(
            DOTS.iter().any(|glyph| running.contains(glyph)),
            "statusline spinner should fall back to insert-stream-output: {running:?}"
        );
    }

    #[test]
    fn long_left_section_is_truncated_from_the_left() {
        let mut harness = TestHarness::new();
        harness.editor.mode = Mode::Normal;
        harness.set_statusline_left(vec![
            StatusLineElement::Mode,
            StatusLineElement::Spinner,
            StatusLineElement::FileName,
        ]);
        {
            let (_, doc) = current!(harness.editor);
            doc.set_path(Some(Path::new(
                "very/long/nested/directory/structure/important_module.rs",
            )));
        }

        let rows = render_statusline(&harness.editor, None, 44);
        let line = text_row(&rows);
        assert!(
            line.starts_with(" NOR "),
            "mode indicator should stay reserved on the left: {line:?}"
        );
        assert!(
            line.contains("…"),
            "overflowing path should be left-truncated with an ellipsis: {line:?}"
        );
        assert!(
            line.contains("important_module.rs"),
            "filename tail should remain visible: {line:?}"
        );
        assert!(
            line.contains("1:1") && line.contains("1 sel"),
            "right statusline section should remain intact: {line:?}"
        );

        // Also verify truncation reaches the right edge safely when right is empty.
        let mut config = (*harness.app_config.load_full()).clone();
        config.editor.statusline.right.clear();
        harness.app_config.store(Arc::new(config));

        let rows = render_statusline(&harness.editor, None, 30);
        let line = text_row(&rows);
        assert!(
            line.starts_with(" NOR ") && line.contains("…") && line.ends_with("important_module.rs"),
            "empty right section should still left-truncate safely: {line:?}"
        );
    }
}
