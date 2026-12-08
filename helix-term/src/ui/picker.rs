mod handlers;
mod query;

use crate::{
    alt,
    compositor::{self, Component, Compositor, Context, Event, EventResult},
    ctrl, key, shift,
    ui::{
        self,
        document::{render_document, LinePos, TextRenderer},
        picker::query::PickerQuery,
        text_decorations::DecorationManager,
        EditorView,
    },
};
use futures_util::future::BoxFuture;
use helix_event::AsyncHook;
use nucleo::pattern::{CaseMatching, Normalization};
use nucleo::{Config, Nucleo};
use thiserror::Error;
use tokio::sync::mpsc::Sender;
use tui::{
    buffer::Buffer as Surface,
    layout::{Constraint, Direction as LayoutDirection, Layout},
    text::{Span, Spans, Text},
    widgets::{Block, BorderType, Cell, Row, Table},
};

use tui::widgets::Widget;

use std::{
    borrow::Cow,
    collections::HashMap,
    io::Read,
    path::Path,
    sync::{
        atomic::{self, AtomicUsize},
        Arc,
    },
};

use crate::ui::{Prompt, PromptEvent};
use helix_core::{
    char_idx_at_visual_offset, fuzzy::MATCHER, movement::Direction,
    text_annotations::TextAnnotations, unicode::segmentation::UnicodeSegmentation,
    unicode::width::UnicodeWidthStr, Position,
};
use helix_view::{
    editor::Action,
    graphics::{CursorKind, Margin, Modifier, Rect},
    theme::Style,
    view::ViewPosition,
    Document, DocumentId, Editor,
};

use self::handlers::{DynamicQueryChange, DynamicQueryHandler, PreviewHighlightHandler};

pub const ID: &str = "picker";

pub const MIN_AREA_WIDTH_FOR_PREVIEW: u16 = 72;
pub const MIN_AREA_WIDTH_FOR_SIDE_BY_SIDE: u16 = 100;
/// Overlay height needed to stack the picker list and a file preview.
///
/// Picker box: 2 border + 2 prompt/separator + 1 item. Preview box: 2 border +
/// 1 content row. `overlaid()` also keeps 2 rows for the statusline, so a
/// 12-row terminal is the practical floor.
pub const MIN_AREA_HEIGHT_FOR_VERTICAL_PREVIEW: u16 = 10;
/// Fewest list rows the stacked layout has to leave. Below this, an area wide
/// enough for a preview beside the list gets one there instead.
pub const MIN_LIST_ROWS_FOR_VERTICAL_PREVIEW: u16 = 5;
/// Biggest file size to preview in bytes
pub const MAX_FILE_SIZE_FOR_PREVIEW: u64 = 10 * 1024 * 1024;

#[derive(PartialEq, Eq, Hash)]
pub enum PathOrId<'a> {
    Id(DocumentId),
    Path(&'a Path),
}

impl<'a> From<&'a Path> for PathOrId<'a> {
    fn from(path: &'a Path) -> Self {
        Self::Path(path)
    }
}

impl From<DocumentId> for PathOrId<'_> {
    fn from(v: DocumentId) -> Self {
        Self::Id(v)
    }
}

type FileCallback<T> = Box<dyn for<'a> Fn(&'a Editor, &'a T) -> Option<FileLocation<'a>>>;

/// File path and range of lines (used to align and highlight lines)
pub type FileLocation<'a> = (PathOrId<'a>, Option<(usize, usize)>);

pub enum CachedPreview {
    Document(Box<Document>),
    Directory(Vec<(String, bool)>),
    Binary,
    LargeFile,
    NotFound,
}

// We don't store this enum in the cache so as to avoid lifetime constraints
// from borrowing a document already opened in the editor.
pub enum Preview<'picker, 'editor> {
    Cached(&'picker CachedPreview),
    EditorDocument(&'editor Document),
}

impl Preview<'_, '_> {
    fn document(&self) -> Option<&Document> {
        match self {
            Preview::EditorDocument(doc) => Some(doc),
            Preview::Cached(CachedPreview::Document(doc)) => Some(doc),
            _ => None,
        }
    }

    fn dir_content(&self) -> Option<&Vec<(String, bool)>> {
        match self {
            Preview::Cached(CachedPreview::Directory(dir_content)) => Some(dir_content),
            _ => None,
        }
    }

    /// Alternate text to show for the preview.
    fn placeholder(&self) -> &str {
        match *self {
            Self::EditorDocument(_) => "<Invalid file location>",
            Self::Cached(preview) => match preview {
                CachedPreview::Document(_) => "<Invalid file location>",
                CachedPreview::Directory(_) => "<Invalid directory location>",
                CachedPreview::Binary => "<Binary file>",
                CachedPreview::LargeFile => "<File too large to preview>",
                CachedPreview::NotFound => "<File not found>",
            },
        }
    }
}

fn inject_nucleo_item<T, D>(
    injector: &nucleo::Injector<T>,
    columns: &[Column<T, D>],
    item: T,
    editor_data: &D,
) {
    injector.push(item, |item, dst| {
        for (column, text) in columns.iter().filter(|column| column.filter).zip(dst) {
            *text = column.format_text(item, editor_data).into()
        }
    });
}

pub struct Injector<T, D> {
    dst: nucleo::Injector<T>,
    columns: Arc<[Column<T, D>]>,
    editor_data: Arc<D>,
    version: usize,
    picker_version: Arc<AtomicUsize>,
    /// A marker that requests a redraw when the injector drops.
    /// This marker causes the "running" indicator to disappear when a background job
    /// providing items is finished and drops. This could be wrapped in an [Arc] to ensure
    /// that the redraw is only requested when all Injectors drop for a Picker (which removes
    /// the "running" indicator) but the redraw handle is debounced so this is unnecessary.
    _redraw: helix_event::RequestRedrawOnDrop,
}

impl<I, D> Clone for Injector<I, D> {
    fn clone(&self) -> Self {
        Injector {
            dst: self.dst.clone(),
            columns: self.columns.clone(),
            editor_data: self.editor_data.clone(),
            version: self.version,
            picker_version: self.picker_version.clone(),
            _redraw: helix_event::RequestRedrawOnDrop,
        }
    }
}

#[derive(Error, Debug)]
#[error("picker has been shut down")]
pub struct InjectorShutdown;

impl<T, D> Injector<T, D> {
    pub fn push(&self, item: T) -> Result<(), InjectorShutdown> {
        if self.version != self.picker_version.load(atomic::Ordering::Relaxed) {
            return Err(InjectorShutdown);
        }

        inject_nucleo_item(&self.dst, &self.columns, item, &self.editor_data);
        Ok(())
    }
}

type ColumnFormatFn<T, D> = for<'a> fn(&'a T, &'a D) -> Cell<'a>;

pub struct Column<T, D> {
    name: Arc<str>,
    format: ColumnFormatFn<T, D>,
    /// Whether the column should be passed to nucleo for matching and filtering.
    /// `DynamicPicker` uses this so that the dynamic column (for example regex in
    /// global search) is not used for filtering twice.
    filter: bool,
    hidden: bool,
    wraps: bool,
}

impl<T, D> Column<T, D> {
    pub fn new(name: impl Into<Arc<str>>, format: ColumnFormatFn<T, D>) -> Self {
        Self {
            name: name.into(),
            format,
            filter: true,
            hidden: false,
            wraps: false,
        }
    }

    /// A column which does not display any contents
    pub fn hidden(name: impl Into<Arc<str>>) -> Self {
        let format = |_: &T, _: &D| unreachable!();

        Self {
            name: name.into(),
            format,
            filter: false,
            hidden: true,
            wraps: false,
        }
    }

    pub fn without_filtering(mut self) -> Self {
        self.filter = false;
        self
    }

    pub fn wrap(mut self) -> Self {
        self.wraps = true;
        self
    }

    fn format<'a>(&self, item: &'a T, data: &'a D) -> Cell<'a> {
        (self.format)(item, data)
    }

    fn format_text<'a>(&self, item: &'a T, data: &'a D) -> Cow<'a, str> {
        let text: String = self.format(item, data).content.into();
        text.into()
    }
}

/// Returns a new list of options to replace the contents of the picker
/// when called with the current picker query,
type DynQueryCallback<T, D> =
    fn(&str, &mut Editor, Arc<D>, &Injector<T, D>) -> BoxFuture<'static, anyhow::Result<()>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerSortMode {
    /// Normal fuzzy match score ranking (Nucleo's default)
    Score,
    /// Sort by file modification time (most recent first)
    Modified,
}

pub struct Picker<T: 'static + Send + Sync, D: 'static> {
    columns: Arc<[Column<T, D>]>,
    primary_column: usize,
    editor_data: Arc<D>,
    version: Arc<AtomicUsize>,
    matcher: Nucleo<T>,

    /// Current height of the completions box
    completion_height: u16,

    cursor: u32,
    prompt: Prompt,
    query: PickerQuery,

    /// Whether to show the preview panel (default true)
    show_preview: bool,
    /// Constraints for tabular formatting
    widths: Vec<Constraint>,

    callback_fn: PickerCallback<T>,
    default_action: Action,

    pub truncate_start: bool,
    /// Caches paths to documents
    preview_cache: HashMap<Arc<Path>, CachedPreview>,
    read_buffer: Vec<u8>,
    /// Given an item in the picker, return the file path and line number to display.
    file_fn: Option<FileCallback<T>>,
    /// An event handler for syntax highlighting the currently previewed file.
    preview_highlight_handler: Sender<Arc<Path>>,
    dynamic_query_handler: Option<Sender<DynamicQueryChange>>,

    /// One-shot predicate to pre-select a matching item once items are loaded.
    pre_select_fn: Option<Box<dyn Fn(&T) -> bool + Send>>,
    /// Optional delete handler triggered on `Ctrl-x`; returns the updated list
    /// of items (empty closes the picker).
    delete_fn: Option<Box<dyn Fn(&mut Context, &T) -> Option<Vec<T>>>>,
    /// Optional refresh handler triggered on `Ctrl-r`; returns the updated list
    /// of items to re-display in place.
    refresh_fn: Option<Box<dyn Fn(&mut Context, &T) -> Option<Vec<T>>>>,

    /// Current sort mode for the picker
    pub sort_mode: PickerSortMode,
    /// Cache of file modification times for timestamp sorting (thread-safe for background population)
    pub mtime_cache: std::sync::Arc<std::sync::Mutex<HashMap<std::path::PathBuf, std::time::SystemTime>>>,
    /// The matches' indices in modification-time order, newest first. The
    /// cursor indexes into this in [`PickerSortMode::Modified`]. Kept in step
    /// with the matches by [`Self::refresh_mtime_order`]. Empty in the other
    /// modes.
    mtime_order: Vec<u32>,
}

/// The indices of all of `snapshot`'s matches, sorted by modification time,
/// newest first. Matches without a known time go last, and ties keep their
/// fuzzy-score order. Empty when no times are known, as in pickers whose
/// items aren't files.
fn mtime_order<T: 'static + Send + Sync>(
    snapshot: &nucleo::Snapshot<T>,
    mtime_cache: &std::sync::Mutex<HashMap<std::path::PathBuf, std::time::SystemTime>>,
) -> Vec<u32> {
    use std::any::Any;

    let Ok(cache) = mtime_cache.lock() else {
        return Vec::new();
    };
    if cache.is_empty() {
        return Vec::new();
    }

    let mut order: Vec<u32> = (0..snapshot.matched_item_count()).collect();
    order.sort_by_cached_key(|&idx| {
        let mtime = snapshot
            .get_matched_item(idx)
            .and_then(|item| (item.data as &dyn Any).downcast_ref::<std::path::PathBuf>())
            .and_then(|path| cache.get(path).copied());
        std::cmp::Reverse(mtime)
    });
    order
}

/// Whether the preview goes under the list rather than beside it.
///
/// Narrow and tall areas stack, which halves the list's height. On a short,
/// wide area that would leave the list a row or two (two at 100x16), so when
/// the area is also wide enough for a preview beside the list, it goes there,
/// as it does on master. Areas too narrow for that still stack.
fn stacks_preview(area: Rect, header_height: u16) -> bool {
    let narrow = area.height > area.width || area.width < MIN_AREA_WIDTH_FOR_SIDE_BY_SIDE;
    let stacked_list_rows = (area.height / 2).saturating_sub(4 + header_height);
    let starved = stacked_list_rows < MIN_LIST_ROWS_FOR_VERTICAL_PREVIEW;
    narrow && !(starved && area.width > MIN_AREA_WIDTH_FOR_PREVIEW)
}

impl<T: 'static + Send + Sync, D: 'static + Send + Sync> Picker<T, D> {
    pub fn stream(
        columns: impl IntoIterator<Item = Column<T, D>>,
        editor_data: D,
    ) -> (Nucleo<T>, Injector<T, D>) {
        let columns: Arc<[_]> = columns.into_iter().collect();
        let matcher_columns = columns.iter().filter(|col| col.filter).count() as u32;
        assert!(matcher_columns > 0);
        let matcher = Nucleo::new(
            Config::DEFAULT,
            Arc::new(helix_event::request_redraw),
            None,
            matcher_columns,
        );
        let streamer = Injector {
            dst: matcher.injector(),
            columns,
            editor_data: Arc::new(editor_data),
            version: 0,
            picker_version: Arc::new(AtomicUsize::new(0)),
            _redraw: helix_event::RequestRedrawOnDrop,
        };
        (matcher, streamer)
    }

    pub fn new<C, O, F>(
        columns: C,
        primary_column: usize,
        options: O,
        editor_data: D,
        callback_fn: F,
    ) -> Self
    where
        C: IntoIterator<Item = Column<T, D>>,
        O: IntoIterator<Item = T>,
        F: Fn(&mut Context, &T, Action) + 'static,
    {
        let columns: Arc<[_]> = columns.into_iter().collect();
        let matcher_columns = columns
            .iter()
            .filter(|col: &&Column<T, D>| col.filter)
            .count() as u32;
        assert!(matcher_columns > 0);
        let matcher = Nucleo::new(
            Config::DEFAULT,
            Arc::new(helix_event::request_redraw),
            None,
            matcher_columns,
        );
        let injector = matcher.injector();
        for item in options {
            inject_nucleo_item(&injector, &columns, item, &editor_data);
        }
        Self::with(
            matcher,
            columns,
            primary_column,
            Arc::new(editor_data),
            Arc::new(AtomicUsize::new(0)),
            callback_fn,
        )
    }

    pub fn with_stream(
        matcher: Nucleo<T>,
        primary_column: usize,
        injector: Injector<T, D>,
        callback_fn: impl Fn(&mut Context, &T, Action) + 'static,
    ) -> Self {
        Self::with(
            matcher,
            injector.columns,
            primary_column,
            injector.editor_data,
            injector.picker_version,
            callback_fn,
        )
    }

    fn with(
        matcher: Nucleo<T>,
        columns: Arc<[Column<T, D>]>,
        default_column: usize,
        editor_data: Arc<D>,
        version: Arc<AtomicUsize>,
        callback_fn: impl Fn(&mut Context, &T, Action) + 'static,
    ) -> Self {
        assert!(!columns.is_empty());

        let prompt = Prompt::new(
            "".into(),
            None,
            ui::completers::none,
            |_editor: &mut Context, _pattern: &str, _event: PromptEvent| {},
        );

        let widths = columns
            .iter()
            .map(|column| {
                if column.wraps {
                    Constraint::Min(0)
                } else {
                    Constraint::Length(column.name.chars().count() as u16)
                }
            })
            .collect();

        let query = PickerQuery::new(columns.iter().map(|col| &col.name).cloned(), default_column);

        Self {
            columns,
            primary_column: default_column,
            matcher,
            editor_data,
            version,
            cursor: 0,
            prompt,
            query,
            truncate_start: true,
            show_preview: true,
            callback_fn: Box::new(callback_fn),
            default_action: Action::Replace,
            completion_height: 0,
            widths,
            preview_cache: HashMap::new(),
            read_buffer: Vec::with_capacity(1024),
            file_fn: None,
            preview_highlight_handler: PreviewHighlightHandler::<T, D>::default().spawn(),
            dynamic_query_handler: None,

            pre_select_fn: None,
            delete_fn: None,
            refresh_fn: None,

            sort_mode: PickerSortMode::Score,  // Default to normal fuzzy scoring
            mtime_cache: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            mtime_order: Vec::new(),
        }
    }

    pub fn with_pre_select(mut self, f: impl Fn(&T) -> bool + Send + 'static) -> Self {
        self.pre_select_fn = Some(Box::new(f));
        self
    }

    pub fn with_delete_callback(
        mut self,
        f: impl Fn(&mut Context, &T) -> Option<Vec<T>> + 'static,
    ) -> Self {
        self.delete_fn = Some(Box::new(f));
        self
    }

    pub fn with_refresh_callback(
        mut self,
        f: impl Fn(&mut Context, &T) -> Option<Vec<T>> + 'static,
    ) -> Self {
        self.refresh_fn = Some(Box::new(f));
        self
    }

    pub fn injector(&self) -> Injector<T, D> {
        Injector {
            dst: self.matcher.injector(),
            columns: self.columns.clone(),
            editor_data: self.editor_data.clone(),
            version: self.version.load(atomic::Ordering::Relaxed),
            picker_version: self.version.clone(),
            _redraw: helix_event::RequestRedrawOnDrop,
        }
    }

    /// Replace every item in the picker with `options`, cancelling any items a
    /// previous population (such as a background refresh) might still be
    /// streaming in. The active query is preserved, and the previous results
    /// stay on screen until the replacements are matched, so there's no flash
    /// of an empty list. Used to reconcile an instantly-shown cached listing
    /// with a freshly recomputed one.
    pub fn replace_options(&mut self, options: impl IntoIterator<Item = T>) {
        // Bump the shared version so any outstanding `Injector`s stop pushing.
        self.version.fetch_add(1, atomic::Ordering::Relaxed);
        // Drop the matched items but keep the current snapshot visible until
        // the replacements are matched in.
        self.matcher.restart(false);
        let injector = self.matcher.injector();
        for item in options {
            inject_nucleo_item(&injector, &self.columns, item, &self.editor_data);
        }
    }

    pub fn truncate_start(mut self, truncate_start: bool) -> Self {
        self.truncate_start = truncate_start;
        self
    }

    pub fn with_preview(
        mut self,
        preview_fn: impl for<'a> Fn(&'a Editor, &'a T) -> Option<FileLocation<'a>> + 'static,
    ) -> Self {
        self.file_fn = Some(Box::new(preview_fn));
        // assumption: if we have a preview we are matching paths... If this is ever
        // not true this could be a separate builder function
        self.matcher.update_config(Config::DEFAULT.match_paths());
        self
    }

    pub fn with_history_register(mut self, history_register: Option<char>) -> Self {
        self.prompt.with_history_register(history_register);
        self
    }

    pub fn with_initial_cursor(mut self, cursor: u32) -> Self {
        self.cursor = cursor;
        self
    }

    pub fn with_dynamic_query(
        mut self,
        callback: DynQueryCallback<T, D>,
        debounce_ms: Option<u64>,
    ) -> Self {
        let handler = DynamicQueryHandler::new(callback, debounce_ms).spawn();
        let event = DynamicQueryChange {
            query: self.primary_query(),
            // Treat the initial query as a paste.
            is_paste: true,
        };
        helix_event::send_blocking(&handler, event);
        self.dynamic_query_handler = Some(handler);
        self
    }

    pub fn with_default_action(mut self, action: Action) -> Self {
        self.default_action = action;
        self
    }

    /// Move the cursor by a number of lines, either down (`Forward`) or up (`Backward`)
    pub fn move_by(&mut self, amount: u32, direction: Direction) {
        // Explicit navigation takes priority over a pending pre-selection.
        self.pre_select_fn = None;
        let len = self.matcher.snapshot().matched_item_count();

        if len == 0 {
            // No results, can't move.
            return;
        }

        match direction {
            Direction::Forward => {
                self.cursor = self.cursor.saturating_add(amount) % len;
            }
            Direction::Backward => {
                self.cursor = self.cursor.saturating_add(len).saturating_sub(amount) % len;
            }
        }
    }

    /// Move the cursor down by exactly one page. After the last page comes the first page.
    pub fn page_up(&mut self) {
        self.move_by(self.completion_height as u32, Direction::Backward);
    }

    /// Move the cursor up by exactly one page. After the first page comes the last page.
    pub fn page_down(&mut self) {
        self.move_by(self.completion_height as u32, Direction::Forward);
    }

    /// Move the cursor to the first entry
    pub fn to_start(&mut self) {
        self.pre_select_fn = None;
        self.cursor = 0;
    }

    /// Move the cursor to the last entry
    pub fn to_end(&mut self) {
        self.pre_select_fn = None;
        self.cursor = self
            .matcher
            .snapshot()
            .matched_item_count()
            .saturating_sub(1);
    }

    pub fn selection(&self) -> Option<&T> {
        let snapshot = self.matcher.snapshot();
        let index = self.match_index(self.cursor)?;
        snapshot.get_matched_item(index).map(|item| item.data)
    }

    /// Brings [`Self::mtime_order`] up to date. Call it after every
    /// `matcher.tick`, with whether the tick changed the matches.
    ///
    /// Sorting by modification time orders the whole match list, not just
    /// the rows on screen, or the newest file would only come first if its
    /// fuzzy score already put it on the cursor's page.
    fn refresh_mtime_order(&mut self, matches_changed: bool) {
        let snapshot = self.matcher.snapshot();
        if self.sort_mode != PickerSortMode::Modified {
            self.mtime_order.clear();
        } else if matches_changed
            || self.mtime_order.len() != snapshot.matched_item_count() as usize
        {
            self.mtime_order = mtime_order(snapshot, &self.mtime_cache);
        }
    }

    /// The match shown at row `row` of the list, which differs from the
    /// matcher's own order when sorting by modification time.
    fn match_index(&self, row: u32) -> Option<u32> {
        if self.mtime_order.is_empty() {
            Some(row)
        } else {
            self.mtime_order.get(row as usize).copied()
        }
    }

    /// Pull nucleo results into the current snapshot and clamp the cursor.
    ///
    /// Matching runs on worker threads; without a tick, `selection()` can be
    /// empty even though items were injected. The picker used to tick only
    /// while painting, so applying several keys before a redraw (typeahead
    /// coalescing) would confirm against a stale snapshot.
    fn tick_matcher(&mut self, timeout: u64) -> nucleo::Status {
        let status = self.matcher.tick(timeout);
        self.refresh_mtime_order(status.changed);
        if status.changed {
            self.cursor = self.cursor.min(
                self.matcher
                    .snapshot()
                    .matched_item_count()
                    .saturating_sub(1),
            );
        }
        status
    }

    fn tick_matcher_until_idle(&mut self) {
        for _ in 0..50 {
            if !self.tick_matcher(10).running {
                break;
            }
        }
    }

    fn primary_query(&self) -> Arc<str> {
        self.query
            .get(&self.columns[self.primary_column].name)
            .cloned()
            .unwrap_or_else(|| "".into())
    }

    fn header_height(&self) -> u16 {
        if self.columns.len() > 1 {
            1
        } else {
            0
        }
    }

    pub fn is_vertical(&self, area: Rect) -> bool {
        stacks_preview(area, self.header_height())
    }

    fn should_render_preview(&self, area: Rect) -> bool {
        if !self.show_preview || self.file_fn.is_none() {
            return false;
        }

        if self.is_vertical(area) {
            area.height >= MIN_AREA_HEIGHT_FOR_VERTICAL_PREVIEW
        } else {
            area.width > MIN_AREA_WIDTH_FOR_PREVIEW
        }
    }

    pub fn toggle_preview(&mut self) {
        self.show_preview = !self.show_preview;
    }

    /// Toggle between timestamp-based and fuzzy-score-based sorting
    pub fn toggle_sort_mode(&mut self) {
        self.sort_mode = match self.sort_mode {
            PickerSortMode::Score => PickerSortMode::Modified,
            PickerSortMode::Modified => PickerSortMode::Score,
        };
        // Reset cursor to top when changing sort mode so preview updates correctly
        self.cursor = 0;
        // Rebuilt for the new mode on the next render.
        self.mtime_order.clear();
    }

    fn prompt_handle_event(&mut self, event: &Event, cx: &mut Context) -> EventResult {
        if let EventResult::Consumed(_) = self.prompt.handle_event(event, cx) {
            self.handle_prompt_change(matches!(event, Event::Paste(_)));
        }
        EventResult::Consumed(None)
    }

    fn handle_prompt_change(&mut self, is_paste: bool) {
        // TODO: better track how the pattern has changed
        let line = self.prompt.line();
        let old_query = self.query.parse(line);
        if self.query == old_query {
            return;
        }
        // If the query has meaningfully changed, reset the cursor to the top of the results.
        self.cursor = 0;
        self.pre_select_fn = None;
        // Have nucleo reparse each changed column.
        for (i, column) in self
            .columns
            .iter()
            .filter(|column| column.filter)
            .enumerate()
        {
            let pattern = self
                .query
                .get(&column.name)
                .map(|f| &**f)
                .unwrap_or_default();
            let old_pattern = old_query
                .get(&column.name)
                .map(|f| &**f)
                .unwrap_or_default();
            // Fastlane: most columns will remain unchanged after each edit.
            if pattern == old_pattern {
                continue;
            }
            let is_append = pattern.starts_with(old_pattern);
            self.matcher.pattern.reparse(
                i,
                pattern,
                CaseMatching::Smart,
                Normalization::Smart,
                is_append,
            );
        }
        // If this is a dynamic picker, notify the query hook that the primary
        // query might have been updated.
        if let Some(handler) = &self.dynamic_query_handler {
            let event = DynamicQueryChange {
                query: self.primary_query(),
                is_paste,
            };
            helix_event::send_blocking(handler, event);
        }
    }

    /// Get (cached) preview for the currently selected item. If a document corresponding
    /// to the path is already open in the editor, it is used instead.
    fn get_preview<'picker, 'editor>(
        &'picker mut self,
        editor: &'editor Editor,
    ) -> Option<(Preview<'picker, 'editor>, Option<(usize, usize)>)> {
        let current = self.selection()?;
        let (path_or_id, range) = (self.file_fn.as_ref()?)(editor, current)?;

        match path_or_id {
            PathOrId::Path(path) => {
                if let Some(doc) = editor.document_by_path(path) {
                    return Some((Preview::EditorDocument(doc), range));
                }

                if self.preview_cache.contains_key(path) {
                    // NOTE: we use `HashMap::get_key_value` here instead of indexing so we can
                    // retrieve the `Arc<Path>` key. The `path` in scope here is a `&Path` and
                    // we can cheaply clone the key for the preview highlight handler.
                    let (path, preview) = self.preview_cache.get_key_value(path).unwrap();
                    if matches!(preview, CachedPreview::Document(doc) if doc.syntax().is_none()) {
                        helix_event::send_blocking(&self.preview_highlight_handler, path.clone());
                    }
                    return Some((Preview::Cached(preview), range));
                }

                let path: Arc<Path> = path.into();
                let preview = std::fs::metadata(&path)
                    .and_then(|metadata| {
                        if metadata.is_dir() {
                            let files = super::directory_content(&path, editor)?;
                            let file_names: Vec<_> = files
                                .iter()
                                .filter_map(|(file_path, is_dir)| {
                                    let name = file_path
                                        .strip_prefix(&path)
                                        .map(|p| Some(p.as_os_str()))
                                        .unwrap_or_else(|_| file_path.file_name())?
                                        .to_string_lossy();
                                    if *is_dir {
                                        Some((format!("{}/", name), true))
                                    } else {
                                        Some((name.into_owned(), false))
                                    }
                                })
                                .collect();
                            Ok(CachedPreview::Directory(file_names))
                        } else if metadata.is_file() {
                            if metadata.len() > MAX_FILE_SIZE_FOR_PREVIEW {
                                return Ok(CachedPreview::LargeFile);
                            }
                            let content_type = std::fs::File::open(&path).and_then(|file| {
                                // Read up to 1kb to detect the content type
                                let n = file.take(1024).read_to_end(&mut self.read_buffer)?;
                                let content_type =
                                    content_inspector::inspect(&self.read_buffer[..n]);
                                self.read_buffer.clear();
                                Ok(content_type)
                            })?;
                            if content_type.is_binary() {
                                return Ok(CachedPreview::Binary);
                            }
                            let mut doc = Document::open(
                                &path,
                                None,
                                false,
                                editor.config.clone(),
                                editor.syn_loader.clone(),
                            )
                            .or(Err(std::io::Error::new(
                                std::io::ErrorKind::NotFound,
                                "Cannot open document",
                            )))?;
                            let loader = editor.syn_loader.load();
                            if let Some(language_config) = doc.detect_language_config(&loader) {
                                doc.language = Some(language_config);
                                // Asynchronously highlight the new document
                                helix_event::send_blocking(
                                    &self.preview_highlight_handler,
                                    path.clone(),
                                );
                            }
                            Ok(CachedPreview::Document(Box::new(doc)))
                        } else {
                            Err(std::io::Error::new(
                                std::io::ErrorKind::NotFound,
                                "Neither a dir, nor a file",
                            ))
                        }
                    })
                    .unwrap_or(CachedPreview::NotFound);
                self.preview_cache.insert(path.clone(), preview);
                Some((Preview::Cached(&self.preview_cache[&path]), range))
            }
            PathOrId::Id(id) => {
                let doc = editor.documents.get(&id).unwrap();
                Some((Preview::EditorDocument(doc), range))
            }
        }
    }

    fn render_picker(&mut self, area: Rect, surface: &mut Surface, cx: &mut Context) {
        let status = self.tick_matcher(10);
        let snapshot = self.matcher.snapshot();

        // Pre-select: items may still be streaming in, so rescan every frame
        // until the target item shows up or everything has loaded. User
        // navigation or a query edit cancels the pre-selection.
        if let Some(pred) = self.pre_select_fn.as_deref() {
            // Search rows, not matches, so the cursor lands on the item when
            // sorting by modification time too.
            let found = (0..snapshot.matched_item_count()).find(|&row| {
                self.match_index(row)
                    .and_then(|idx| snapshot.get_matched_item(idx))
                    .is_some_and(|item| pred(item.data))
            });
            if let Some(row) = found {
                self.cursor = row;
                self.pre_select_fn = None;
            } else if !status.running && self.matcher.active_injectors() == 0 {
                self.pre_select_fn = None;
            }
        }

        let text_style = cx.editor.theme.get("ui.text");
        let selected = cx.editor.theme.get("ui.text.focus");
        let highlight_style = cx.editor.theme.get("special").add_modifier(Modifier::BOLD);

        // -- Render the frame:
        // clear area
        let background = cx.editor.theme.get("ui.background");
        surface.clear_with(area, background);

        const BLOCK: Block<'_> = Block::bordered();

        // calculate the inner area inside the box
        let inner = BLOCK.inner(area);

        BLOCK.render(area, surface);

        // -- Render the input bar:

        let has_mtime_cache = self.mtime_cache.lock().map(|c| !c.is_empty()).unwrap_or(false);
        let count = format!(
            "{}{}{}/{}",
            if status.running || self.matcher.active_injectors() > 0 {
                "(running) "
            } else {
                ""
            },
            if self.sort_mode == PickerSortMode::Modified && has_mtime_cache {
                "[mtime] "
            } else {
                ""
            },
            snapshot.matched_item_count(),
            snapshot.item_count(),
        );

        let area = inner.clip_left(1).with_height(1);
        let line_area = area.clip_right(count.len() as u16 + 1);

        // render the prompt first since it will clear its background
        self.prompt.render(line_area, surface, cx);

        surface.set_stringn(
            (area.x + area.width).saturating_sub(count.len() as u16 + 1),
            area.y,
            &count,
            (count.len()).min(area.width as usize),
            text_style,
        );

        // -- Separator
        let sep_style = cx.editor.theme.get("ui.background.separator");
        let borders = BorderType::line_symbols(BorderType::Plain);
        for x in inner.left()..inner.right() {
            if let Some(cell) = surface.get_mut(x, inner.y + 1) {
                cell.set_symbol(borders.horizontal).set_style(sep_style);
            }
        }

        // -- Render the contents:
        // subtract area of prompt from top
        let inner = inner.clip_top(2);

        // Calculate actual widths that Table will use to split columns
        let highlight_symbol_width = 3; // " > "
        let table_area_width = inner.width.saturating_sub(highlight_symbol_width);
        let mut constraints = Vec::with_capacity(self.widths.len() * 2);
        for w in &self.widths {
            constraints.push(*w);
            constraints.push(Constraint::Length(1)); // spacing
        }
        if !constraints.is_empty() {
            constraints.pop();
        }
        let actual_widths: Vec<u16> = Layout::default()
            .direction(LayoutDirection::Horizontal)
            .constraints(constraints)
            .split(Rect::new(0, 0, table_area_width, 1))
            .into_iter()
            .step_by(2)
            .map(|r| r.width)
            .collect();

        let rows = inner.height.saturating_sub(self.header_height()) as u32;
        let offset = self.cursor - (self.cursor % std::cmp::max(1, rows));
        let cursor = self.cursor.saturating_sub(offset);
        let end = offset
            .saturating_add(rows)
            .min(snapshot.matched_item_count());
        let mut indices = Vec::new();
        let mut matcher = MATCHER.lock();
        matcher.config = Config::DEFAULT;
        if self.file_fn.is_some() {
            matcher.config.set_match_paths()
        }

        let items: Vec<_> = if self.mtime_order.is_empty() {
            snapshot.matched_items(offset..end).collect()
        } else {
            (offset..end)
                .filter_map(|row| snapshot.get_matched_item(self.match_index(row)?))
                .collect()
        };

        let options = items.into_iter().map(|item| {
            let mut widths = self.widths.iter_mut();
            let mut matcher_index = 0;
            let mut row_height = 1;

            let cells = self.columns.iter().enumerate().map(|(i, column)| {
                if column.hidden {
                    return Cell::default();
                }

                let current_width_constraint = widths.next().unwrap();
                let mut cell = column.format(item.data, &self.editor_data);
                let actual_width = actual_widths[i];

                let mut width = 0;
                if column.filter {
                    snapshot.pattern().column_pattern(matcher_index).indices(
                        item.matcher_columns[matcher_index].slice(..),
                        &mut matcher,
                        &mut indices,
                    );
                    indices.sort_unstable();
                    indices.dedup();
                    let mut indices = indices.drain(..);
                    let mut next_highlight_idx = indices.next().unwrap_or(u32::MAX);

                    let mut lines = Vec::new();
                    let mut current_line_spans = Vec::new();
                    let mut current_line_width = 0;

                    let mut current_span_content = String::new();
                    let mut current_style = Style::default();
                    let mut grapheme_idx = 0u32;

                    for line in &cell.content.lines {
                        for span in &line.0 {
                            width += span.width();
                            for grapheme in span.content.graphemes(true) {
                                let g_width = grapheme.width() as u16;

                                if column.wraps && actual_width > 0 && current_line_width + g_width > actual_width && current_line_width > 0 {
                                    if !current_span_content.is_empty() {
                                        current_line_spans.push(Span::styled(std::mem::take(&mut current_span_content), current_style));
                                    }
                                    lines.push(Spans::from(std::mem::take(&mut current_line_spans)));
                                    current_line_width = 0;
                                }

                                let style = if grapheme_idx == next_highlight_idx {
                                    next_highlight_idx = indices.next().unwrap_or(u32::MAX);
                                    span.style.patch(highlight_style)
                                } else {
                                    span.style
                                };

                                if style != current_style {
                                    if !current_span_content.is_empty() {
                                        current_line_spans.push(Span::styled(std::mem::take(&mut current_span_content), current_style));
                                    }
                                    current_style = style;
                                }

                                current_span_content.push_str(grapheme);
                                current_line_width += g_width;
                                grapheme_idx += 1;
                            }
                        }
                        if !current_span_content.is_empty() {
                            current_line_spans.push(Span::styled(std::mem::take(&mut current_span_content), current_style));
                        }
                        lines.push(Spans::from(std::mem::take(&mut current_line_spans)));
                        current_line_width = 0;
                    }

                    cell = Cell::from(Text::from(lines));
                    matcher_index += 1;
                } else {
                    let text_width = cell.content
                        .lines
                        .first()
                        .map(|line| line.width())
                        .unwrap_or_default();
                    width = text_width;

                    if column.wraps && text_width as u16 > actual_width {
                        let text = String::from(&cell.content);
                        let wrapped = helix_core::wrap::reflow_hard_wrap(&text, actual_width as usize);
                        cell = Cell::from(wrapped.to_string());
                    }
                };

                if !column.wraps {
                    if let Constraint::Length(max_width) = current_width_constraint {
                        if width as u16 > *max_width {
                            *max_width = width as u16;
                        }
                    }
                }

                row_height = row_height.max(cell.content.lines.len() as u16);

                cell
            }).collect::<Vec<_>>();

            Row::new(cells).height(row_height)
        });

        let mut table = Table::new(options)
            .style(text_style)
            .highlight_style(selected)
            .highlight_symbol(" > ")
            .column_spacing(1)
            .widths(&self.widths);

        // -- Header
        if self.columns.len() > 1 {
            let active_column = self.query.active_column(self.prompt.position());
            let header_style = cx.editor.theme.get("ui.picker.header");
            let header_column_style = cx.editor.theme.get("ui.picker.header.column");

            table = table.header(
                Row::new(self.columns.iter().map(|column| {
                    if column.hidden {
                        Cell::default()
                    } else {
                        let style =
                            if active_column.is_some_and(|name| Arc::ptr_eq(name, &column.name)) {
                                cx.editor.theme.get("ui.picker.header.column.active")
                            } else {
                                header_column_style
                            };

                        Cell::from(Span::styled(Cow::from(&*column.name), style))
                    }
                }))
                .style(header_style),
            );
        }

        use tui::widgets::TableState;

        table.render_table(
            inner,
            surface,
            &mut TableState {
                offset: 0,
                selected: Some(cursor as usize),
            },
            self.truncate_start,
        );
    }

    fn render_preview(
        &mut self,
        area: Rect,
        surface: &mut Surface,
        cx: &mut Context,
        align_match_to_top: bool,
    ) {
        // -- Render the frame:
        // clear area
        let background = cx.editor.theme.get("ui.background");
        let text = cx.editor.theme.get("ui.text");
        let directory = cx.editor.theme.get("ui.text.directory");
        surface.clear_with(area, background);

        const BLOCK: Block<'_> = Block::bordered();

        // calculate the inner area inside the box
        let inner = BLOCK.inner(area);
        // 1 column gap on either side
        let margin = Margin::horizontal(1);
        let inner = inner.inner(margin);
        BLOCK.render(area, surface);

        if let Some((preview, range)) = self.get_preview(cx.editor) {
            let doc = match preview.document() {
                Some(doc)
                    if range.is_none_or(|(start, end)| {
                        start <= end && end <= doc.text().len_lines()
                    }) =>
                {
                    doc
                }
                _ => {
                    if let Some(dir_content) = preview.dir_content() {
                        for (i, (path, is_dir)) in
                            dir_content.iter().take(inner.height as usize).enumerate()
                        {
                            let style = if *is_dir { directory } else { text };
                            surface.set_stringn(
                                inner.x,
                                inner.y + i as u16,
                                path,
                                inner.width as usize,
                                style,
                            );
                        }
                        return;
                    }

                    let alt_text = preview.placeholder();
                    let x = inner.x + inner.width.saturating_sub(alt_text.len() as u16) / 2;
                    let y = inner.y + inner.height / 2;
                    surface.set_stringn(x, y, alt_text, inner.width as usize, text);
                    return;
                }
            };

            let mut offset = ViewPosition::default();
            if let Some((start_line, end_line)) = range {
                let text = doc.text().slice(..);
                let start = text.line_to_char(start_line);
                // Stacked (vertical) previews are short on phones; pin the match
                // to the first line so the following context is visible.
                if align_match_to_top {
                    offset.anchor = start;
                } else {
                    let height = end_line - start_line;
                    let middle = text.line_to_char(start_line + height / 2);
                    if height < inner.height as usize {
                        let text_fmt = doc.text_format(inner.width, None);
                        let annotations = TextAnnotations::default();
                        (offset.anchor, offset.vertical_offset) = char_idx_at_visual_offset(
                            text,
                            middle,
                            // align to middle
                            -(inner.height as isize / 2),
                            0,
                            &text_fmt,
                            &annotations,
                        );
                        if start < offset.anchor {
                            offset.anchor = start;
                            offset.vertical_offset = 0;
                        }
                    } else {
                        offset.anchor = start;
                    }
                }
            }

            let loader = cx.editor.syn_loader.load();

            let syntax_highlighter = EditorView::doc_syntax_highlighter(
                doc,
                offset.anchor,
                area.height,
                area.width,
                offset.horizontal_offset,
                &[],
                &loader,
            );
            let mut overlay_highlights = Vec::new();

            EditorView::doc_diagnostics_highlights_into(
                doc,
                &cx.editor.theme,
                &mut overlay_highlights,
            );

            let mut decorations = DecorationManager::default();

            if let Some((start, end)) = range {
                let style = cx
                    .editor
                    .theme
                    .try_get("ui.highlight")
                    .unwrap_or_else(|| cx.editor.theme.get("ui.selection"));
                let draw_highlight = move |renderer: &mut TextRenderer, pos: LinePos| {
                    if (start..=end).contains(&pos.doc_line) {
                        let area = Rect::new(
                            renderer.viewport.x,
                            pos.visual_line,
                            renderer.viewport.width,
                            1,
                        );
                        renderer.set_style(area, style)
                    }
                };
                decorations.add_decoration(draw_highlight);
            }

            render_document(
                surface,
                inner,
                doc,
                offset,
                // TODO: compute text annotations asynchronously here (like inlay hints)
                &TextAnnotations::default(),
                syntax_highlighter,
                overlay_highlights,
                &cx.editor.theme,
                decorations,
            );
        }
    }
}

impl<I: 'static + Send + Sync, D: 'static + Send + Sync> Component for Picker<I, D> {
    fn render(&mut self, area: Rect, surface: &mut Surface, cx: &mut Context) {
        // side-by-side (wide)          stacked (narrow/tall)
        // +---------+ +---------+      +-------------------+
        // |prompt   | |preview  |      |prompt             |
        // +---------+ |         |      |picker             |
        // |picker   | |         |      +-------------------+
        // |         | |         |      |preview            |
        // +---------+ +---------+      +-------------------+

        let render_preview = self.should_render_preview(area);

        if !render_preview {
            self.completion_height = area.height.saturating_sub(4 + self.header_height());
            self.render_picker(area, surface, cx);
            return;
        }

        if self.is_vertical(area) {
            let picker_height = area.height / 2;
            let picker_area = area.with_height(picker_height);
            self.completion_height = picker_area.height.saturating_sub(4 + self.header_height());
            self.render_picker(picker_area, surface, cx);

            let preview_area = area.clip_top(picker_height);
            self.render_preview(preview_area, surface, cx, true);
        } else {
            let picker_width = area.width / 2;
            let picker_area = area.with_width(picker_width);
            self.completion_height = picker_area.height.saturating_sub(4 + self.header_height());
            self.render_picker(picker_area, surface, cx);
            let preview_area = area.clip_left(picker_width);
            self.render_preview(preview_area, surface, cx, false);
        }
    }

    fn handle_event(&mut self, event: &Event, ctx: &mut Context) -> EventResult {
        // TODO: keybinds for scrolling preview

        let key_event = match event {
            Event::Key(event) => *event,
            Event::Paste(..) => return self.prompt_handle_event(event, ctx),
            Event::Resize(..) => return EventResult::Consumed(None),
            _ => return EventResult::Ignored(None),
        };

        self.tick_matcher(10);

        let close_fn = |picker: &mut Self| {
            // if the picker is very large don't store it as last_picker to avoid
            // excessive memory consumption
            let callback: compositor::Callback =
                if picker.matcher.snapshot().item_count() > 1_000_000 {
                    Box::new(|compositor: &mut Compositor, _ctx| {
                        // remove the layer
                        compositor.pop();
                    })
                } else {
                    // stop streaming in new items in the background, really we should
                    // be restarting the stream somehow once the picker gets
                    // reopened instead (like for an FS crawl) that would also remove the
                    // need for the special case above but that is pretty tricky
                    picker.version.fetch_add(1, atomic::Ordering::Relaxed);
                    Box::new(|compositor: &mut Compositor, _ctx| {
                        // remove the layer
                        compositor.last_picker = compositor.pop();
                    })
                };
            EventResult::Consumed(Some(callback))
        };

        match key_event {
            shift!(Tab) | key!(Up) | ctrl!('p') => {
                self.move_by(1, Direction::Backward);
            }
            key!(Tab) | key!(Down) | ctrl!('n') => {
                self.move_by(1, Direction::Forward);
            }
            key!(PageDown) | ctrl!('d') => {
                self.page_down();
            }
            key!(PageUp) | ctrl!('u') => {
                self.page_up();
            }
            key!(Home) => {
                self.to_start();
            }
            key!(End) => {
                self.to_end();
            }
            key!(Esc) | ctrl!('c') => return close_fn(self),
            alt!(Enter) => {
                self.tick_matcher_until_idle();
                if let Some(option) = self.selection() {
                    (self.callback_fn)(ctx, option, self.default_action);
                }
            }
            key!(Enter) => {
                self.tick_matcher_until_idle();
                // If the prompt has a history completion and is empty, use enter to accept
                // that completion
                if let Some(completion) = self
                    .prompt
                    .first_history_completion(ctx.editor)
                    .filter(|_| self.prompt.line().is_empty())
                {
                    // The percent character is used by the query language and needs to be
                    // escaped with a backslash.
                    let completion = if completion.contains('%') {
                        completion.replace('%', "\\%")
                    } else {
                        completion.into_owned()
                    };
                    self.prompt.set_line(completion, ctx.editor);

                    // Inserting from the history register is a paste.
                    self.handle_prompt_change(true);
                } else {
                    if let Some(option) = self.selection() {
                        (self.callback_fn)(ctx, option, self.default_action);
                    }
                    if let Some(history_register) = self.prompt.history_register() {
                        if let Err(err) = ctx
                            .editor
                            .registers
                            .push(history_register, self.primary_query().to_string())
                        {
                            ctx.editor.set_error(err.to_string());
                        }
                    }
                    return close_fn(self);
                }
            }
            ctrl!('s') => {
                if let Some(option) = self.selection() {
                    (self.callback_fn)(ctx, option, Action::HorizontalSplit);
                }
                return close_fn(self);
            }
            ctrl!('v') => {
                if let Some(option) = self.selection() {
                    (self.callback_fn)(ctx, option, Action::VerticalSplit);
                }
                return close_fn(self);
            }
            ctrl!('t') => {
                self.toggle_preview();
            }
            ctrl!('o') => {
                self.toggle_sort_mode();
            }
            ctrl!('x') if self.delete_fn.is_some() => {
                let remaining = {
                    let delete_fn = self.delete_fn.as_ref().unwrap();
                    self.selection().and_then(|option| delete_fn(ctx, option))
                };
                if let Some(remaining) = remaining {
                    if remaining.is_empty() {
                        return close_fn(self);
                    }
                    self.replace_options(remaining);
                    self.matcher.tick(10);
                    let max_idx = self
                        .matcher
                        .snapshot()
                        .matched_item_count()
                        .saturating_sub(1);
                    self.cursor = self.cursor.min(max_idx);
                }
            }
            ctrl!('r') if self.refresh_fn.is_some() => {
                let updated = {
                    let refresh_fn = self.refresh_fn.as_ref().unwrap();
                    self.selection().and_then(|option| refresh_fn(ctx, option))
                };
                if let Some(updated) = updated {
                    if updated.is_empty() {
                        return close_fn(self);
                    }
                    self.replace_options(updated);
                    self.matcher.tick(10);
                    let max_idx = self
                        .matcher
                        .snapshot()
                        .matched_item_count()
                        .saturating_sub(1);
                    self.cursor = self.cursor.min(max_idx);
                }
            }
            _ => {
                self.prompt_handle_event(event, ctx);
            }
        }

        EventResult::Consumed(None)
    }

    fn cursor(&self, area: Rect, editor: &Editor) -> (Option<Position>, CursorKind) {
        // prompt area
        let render_preview = self.should_render_preview(area);

        let picker_area = if render_preview {
            if self.is_vertical(area) {
                area.with_height(area.height / 2)
            } else {
                area.with_width(area.width / 2)
            }
        } else {
            area
        };

        let block = Block::bordered();
        let inner = block.inner(picker_area);
        let area = inner.clip_left(1).with_height(1);

        self.prompt.cursor(area, editor)
    }

    fn required_size(&mut self, (width, height): (u16, u16)) -> Option<(u16, u16)> {
        let area = Rect::new(0, 0, width, height);
        let picker_height = if self.should_render_preview(area) && self.is_vertical(area) {
            height / 2
        } else {
            height
        };
        self.completion_height = picker_height.saturating_sub(4 + self.header_height());
        Some((width, height))
    }

    fn id(&self) -> Option<&'static str> {
        Some(ID)
    }
}
impl<T: 'static + Send + Sync, D> Drop for Picker<T, D> {
    fn drop(&mut self) {
        // ensure we cancel any ongoing background threads streaming into the picker
        self.version.fetch_add(1, atomic::Ordering::Relaxed);
    }
}

type PickerCallback<T> = Box<dyn Fn(&mut Context, &T, Action)>;

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, sync::Arc, time::Duration};

    use arc_swap::{access::Map, ArcSwap};
    use helix_core::syntax;
    use helix_view::{editor::Action, graphics::Rect, theme, Editor};
    use tempfile::NamedTempFile;

    use crate::{
        compositor::{Component, Context},
        config::Config as AppConfig,
        handlers,
        job::Jobs,
        ui::overlay::{overlaid, overlay_area},
    };

    use super::*;

    const PREVIEW_MARKER: &str = "UNIQUE_VERTICAL_PREVIEW_BODY";

    struct Harness {
        _runtime: tokio::runtime::Runtime,
        editor: Editor,
        jobs: Jobs,
    }

    impl Harness {
        fn new(width: u16, height: u16) -> Self {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _guard = runtime.enter();

            let app_config = Arc::new(ArcSwap::from_pointee(AppConfig::default()));
            let handlers = handlers::setup(Arc::clone(&app_config));
            let editor_config =
                Arc::new(Map::new(Arc::clone(&app_config), |config: &AppConfig| {
                    &config.editor
                }));

            let mut editor = Editor::new(
                Rect::new(0, 0, width, height),
                Arc::new(theme::Loader::new(&[])),
                Arc::new(ArcSwap::from_pointee(syntax::Loader::default())),
                editor_config,
                handlers,
            );
            editor.new_file(Action::VerticalSplit);

            Self {
                _runtime: runtime,
                editor,
                jobs: Jobs::new(),
            }
        }
    }

    fn surface_lines(surface: &Surface, area: Rect) -> Vec<String> {
        (area.top()..area.bottom())
            .map(|y| {
                let mut line = String::new();
                for x in area.left()..area.right() {
                    if let Some(cell) = surface.get(x, y) {
                        line.push_str(&cell.symbol);
                    }
                }
                line.trim_end().to_owned()
            })
            .collect()
    }

    fn marker_pos(lines: &[String], marker: &str) -> Option<(usize, usize)> {
        lines.iter().enumerate().find_map(|(y, line)| {
            line.find(marker).map(|x| (x, y))
        })
    }

    fn render_preview_picker(width: u16, height: u16) -> (Vec<String>, Rect) {
        render_preview_picker_with(
            width,
            height,
            &format!("{PREVIEW_MARKER}\nsecond line\n"),
            None,
            PREVIEW_MARKER,
        )
    }

    fn render_preview_picker_with(
        width: u16,
        height: u16,
        contents: &str,
        range: Option<(usize, usize)>,
        wait_for: &str,
    ) -> (Vec<String>, Rect) {
        let file = NamedTempFile::new().unwrap();
        std::fs::write(file.path(), contents).unwrap();
        let path = file.path().to_path_buf();

        let mut harness = Harness::new(width, height);
        let _guard = harness._runtime.enter();
        let picker = Picker::new(
            [Column::new("path", |item: &PathBuf, _: &()| {
                item.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
                    .into()
            })],
            0,
            [path.clone()],
            (),
            |_, _, _| {},
        )
        .with_preview(move |_editor, path| Some((path.as_path().into(), range)));

        let mut overlay = overlaid(picker);
        let terminal = Rect::new(0, 0, width, height);
        overlay.required_size((width, height));

        let mut surface = Surface::empty(terminal);
        let mut cx = Context {
            editor: &mut harness.editor,
            scroll: None,
            jobs: &mut harness.jobs,
        };

        let overlay_rect = overlay_area(terminal);
        for _ in 0..30 {
            overlay.render(terminal, &mut surface, &mut cx);
            let lines = surface_lines(&surface, terminal);
            if marker_pos(&lines, wait_for).is_some() {
                return (lines, overlay_rect);
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        (surface_lines(&surface, terminal), overlay_rect)
    }

    fn ranged_preview_contents() -> (String, usize) {
        let mut contents = String::new();
        for i in 0..20 {
            contents.push_str(&format!("BEFORE_{i}\n"));
        }
        contents.push_str("MATCH_LINE_HERE\n");
        for i in 0..20 {
            contents.push_str(&format!("AFTER_{i}\n"));
        }
        (contents, 20)
    }

    #[test]
    fn phone_sized_picker_shows_preview_below_the_list() {
        let (lines, overlay) = render_preview_picker(40, 24);
        let (x, y) = marker_pos(&lines, PREVIEW_MARKER).unwrap_or_else(|| {
            panic!("preview body missing on 40x24 picker:\n{}", lines.join("\n"))
        });
        assert!(
            y >= overlay.y as usize + overlay.height as usize / 2,
            "preview should be in the bottom half, got ({x}, {y}) overlay={overlay:?}\n{}",
            lines.join("\n")
        );
        assert!(
            x < overlay.width as usize / 2 + overlay.x as usize,
            "narrow screens should stack, not split side-by-side: ({x}, {y})\n{}",
            lines.join("\n")
        );
    }

    #[test]
    fn short_phone_picker_still_shows_preview() {
        let (lines, overlay) = render_preview_picker(40, 18);
        let (_, y) = marker_pos(&lines, PREVIEW_MARKER).unwrap_or_else(|| {
            panic!("preview body missing on 40x18 picker:\n{}", lines.join("\n"))
        });
        assert!(
            y >= overlay.y as usize + overlay.height as usize / 2,
            "preview should still stack on a short Termux screen, y={y} overlay={overlay:?}\n{}",
            lines.join("\n")
        );
    }

    #[test]
    fn wide_picker_shows_preview_on_the_right() {
        let (lines, overlay) = render_preview_picker(120, 40);
        let (x, _) = marker_pos(&lines, PREVIEW_MARKER).unwrap_or_else(|| {
            panic!("preview body missing on 120x40 picker:\n{}", lines.join("\n"))
        });
        assert!(
            x >= overlay.x as usize + overlay.width as usize / 2,
            "wide screens should keep a side-by-side preview, x={x} overlay={overlay:?}\n{}",
            lines.join("\n")
        );
    }

    #[test]
    fn short_wide_picker_puts_preview_beside_the_list() {
        // Stacked, a 100x16 terminal left the list two rows.
        let (lines, overlay) = render_preview_picker(100, 16);
        let (x, _) = marker_pos(&lines, PREVIEW_MARKER).unwrap_or_else(|| {
            panic!(
                "preview body missing on 100x16 picker:\n{}",
                lines.join("\n")
            )
        });
        assert!(
            x >= overlay.x as usize + overlay.width as usize / 2,
            "a short, wide screen should put the preview on the right, x={x} overlay={overlay:?}\n{}",
            lines.join("\n")
        );
    }

    #[test]
    fn narrow_picker_with_room_for_the_list_stacks() {
        let (lines, overlay) = render_preview_picker(90, 30);
        let (_, y) = marker_pos(&lines, PREVIEW_MARKER).unwrap_or_else(|| {
            panic!(
                "preview body missing on 90x30 picker:\n{}",
                lines.join("\n")
            )
        });
        assert!(
            y >= overlay.y as usize + overlay.height as usize / 2,
            "a narrow screen with room for the list should stack, y={y} overlay={overlay:?}\n{}",
            lines.join("\n")
        );
    }

    #[test]
    fn stacking_needs_room_for_the_list_unless_the_area_is_narrow() {
        // (width, height) of the picker's own area, no column header.
        for (width, height, stacks) in [
            (90, 12, false), // 100x16 terminal: stacking left the list two rows
            (90, 18, true),  // five list rows when stacked
            (99, 17, false),
            (40, 16, true), // too narrow for a preview beside the list
            (40, 9, true),  // stacks, though `should_render_preview` hides it
            (80, 98, true), // portrait
            (108, 34, false),
        ] {
            assert_eq!(
                stacks_preview(Rect::new(0, 0, width, height), 0),
                stacks,
                "{width}x{height}"
            );
        }
    }

    #[test]
    fn tiny_picker_hides_preview_when_there_is_no_room() {
        let (lines, _) = render_preview_picker(40, 8);
        assert!(
            marker_pos(&lines, PREVIEW_MARKER).is_none(),
            "an 8-row terminal cannot fit a stacked preview:\n{}",
            lines.join("\n")
        );
    }

    #[test]
    fn vertical_preview_pins_match_to_the_top_line() {
        let (contents, match_line) = ranged_preview_contents();
        let (lines, overlay) = render_preview_picker_with(
            40,
            24,
            &contents,
            Some((match_line, match_line)),
            "MATCH_LINE_HERE",
        );
        let preview_top = overlay.y as usize + overlay.height as usize / 2;
        let (_, y) = marker_pos(&lines, "MATCH_LINE_HERE").unwrap_or_else(|| {
            panic!("match missing from stacked preview:\n{}", lines.join("\n"))
        });
        assert_eq!(
            y,
            preview_top + 1,
            "stacked preview should put the match on the first content line, y={y} preview_top={preview_top}\n{}",
            lines.join("\n")
        );
        assert!(
            lines.iter().any(|line| line.contains("AFTER_0")),
            "following context should be visible under the match:\n{}",
            lines.join("\n")
        );
        assert!(
            lines.iter().all(|line| !line.contains("BEFORE_")),
            "preceding context should be scrolled away on a stacked preview:\n{}",
            lines.join("\n")
        );
    }

    #[test]
    fn side_by_side_preview_still_centers_the_match() {
        let (contents, match_line) = ranged_preview_contents();
        let (lines, overlay) = render_preview_picker_with(
            120,
            40,
            &contents,
            Some((match_line, match_line)),
            "MATCH_LINE_HERE",
        );
        let (_, y) = marker_pos(&lines, "MATCH_LINE_HERE").unwrap_or_else(|| {
            panic!("match missing from side-by-side preview:\n{}", lines.join("\n"))
        });
        let preview_mid = overlay.y as usize + overlay.height as usize / 2;
        assert!(
            y > overlay.y as usize + 4,
            "wide preview should not pin the match to the top, y={y} overlay={overlay:?}\n{}",
            lines.join("\n")
        );
        assert!(
            (y as isize - preview_mid as isize).unsigned_abs() <= 3,
            "wide preview should keep the match near the vertical center, y={y} mid={preview_mid}\n{}",
            lines.join("\n")
        );
        assert!(
            lines.iter().any(|line| line.contains("BEFORE_")),
            "centered side-by-side preview should still show preceding context:\n{}",
            lines.join("\n")
        );
    }
}

#[cfg(test)]
mod mtime_order_tests {
    use super::mtime_order;
    use nucleo::{Config, Nucleo};
    use std::{
        collections::HashMap,
        path::PathBuf,
        sync::{Arc, Mutex},
        time::{Duration, SystemTime},
    };

    fn matcher_with(paths: &[&str]) -> Nucleo<PathBuf> {
        let mut matcher = Nucleo::new(Config::DEFAULT, Arc::new(|| {}), Some(1), 1);
        let injector = matcher.injector();
        for path in paths {
            injector.push(PathBuf::from(path), |path, columns| {
                columns[0] = path.to_string_lossy().as_ref().into();
            });
        }
        while matcher.tick(10).running {}
        matcher
    }

    #[test]
    fn mtime_order_sorts_every_match_newest_first() {
        // 200 files, oldest first, so in the matcher's own order the newest
        // one is far past the first page of rows.
        let names: Vec<String> = (0..200).map(|i| format!("f{i:03}")).collect();
        let mut paths: Vec<&str> = names.iter().map(String::as_str).collect();
        paths.push("no-time");
        let matcher = matcher_with(&paths);

        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let cache: HashMap<_, _> = names
            .iter()
            .zip(0..)
            .map(|(name, secs)| (PathBuf::from(name), base + Duration::from_secs(secs)))
            .collect();

        let snapshot = matcher.snapshot();
        let order = mtime_order(snapshot, &Mutex::new(cache));
        let sorted: Vec<PathBuf> = order
            .iter()
            .map(|&idx| snapshot.get_matched_item(idx).unwrap().data.clone())
            .collect();

        assert_eq!(sorted.len(), 201);
        assert_eq!(sorted[0], PathBuf::from("f199"));
        assert_eq!(sorted[1], PathBuf::from("f198"));
        assert_eq!(sorted[199], PathBuf::from("f000"));
        // A file whose time is unknown goes last.
        assert_eq!(sorted[200], PathBuf::from("no-time"));
    }

    #[test]
    fn mtime_order_is_empty_without_known_times() {
        let matcher = matcher_with(&["a", "b"]);
        assert!(mtime_order(matcher.snapshot(), &Mutex::new(HashMap::new())).is_empty());
    }
}
