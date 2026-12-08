use crate::{
    annotations::diagnostics::{DiagnosticFilter, InlineDiagnosticsConfig},
    clipboard::ClipboardProvider,
    document::{
        DocumentOpenError, DocumentSavedEventFuture, DocumentSavedEventResult, Mode, SavePoint,
    },
    events::{DocumentDidClose, DocumentDidOpen, DocumentFocusLost},
    graphics::{CursorKind, Rect},
    handlers::Handlers,
    info::Info,
    input::KeyEvent,
    register::Registers,
    theme::{self, Theme},
    tree::{self, Tree},
    Document, DocumentId, View, ViewId,
};
use helix_event::dispatch;
use helix_vcs::DiffProviderRegistry;

use futures_util::stream::select_all::SelectAll;
use futures_util::{future, StreamExt};
use helix_lsp::{Call, LanguageServerId};
use tokio_stream::wrappers::UnboundedReceiverStream;

use std::{
    borrow::Cow,
    cell::Cell,
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{self, stdin},
    num::{NonZeroU8, NonZeroUsize},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

use tokio::{
    sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
    time::{sleep, Duration, Instant, Sleep},
};

use anyhow::{anyhow, bail, Error};

pub use helix_core::diagnostic::Severity;
use helix_core::{
    auto_pairs::AutoPairs,
    diagnostic::DiagnosticProvider,
    syntax::{
        self,
        config::{AutoPairConfig, IndentationHeuristic, LanguageServerFeature, SoftWrap},
    },
    Change, LineEnding, Position, Range, Selection, Uri, NATIVE_LINE_ENDING,
};
use helix_dap::{self as dap, registry::DebugAdapterId};
use helix_lsp::lsp;
use helix_stdx::path::canonicalize;

use serde::{ser::SerializeMap, Deserialize, Deserializer, Serialize, Serializer};

use arc_swap::{
    access::{DynAccess, DynGuard},
    ArcSwap,
};

pub const DEFAULT_AUTO_SAVE_DELAY: u64 = 3000;

fn deserialize_duration_millis<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let millis = u64::deserialize(deserializer)?;
    Ok(Duration::from_millis(millis))
}

fn serialize_duration_millis<S>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_u64(
        duration
            .as_millis()
            .try_into()
            .map_err(|_| serde::ser::Error::custom("duration value overflowed u64"))?,
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default, deny_unknown_fields)]
pub struct GutterConfig {
    /// Gutter Layout
    pub layout: Vec<GutterType>,
    /// Options specific to the "line-numbers" gutter
    pub line_numbers: GutterLineNumbersConfig,
}

impl Default for GutterConfig {
    fn default() -> Self {
        Self {
            layout: vec![
                GutterType::Diagnostics,
                GutterType::Spacer,
                GutterType::LineNumbers,
                GutterType::Spacer,
                GutterType::Diff,
            ],
            line_numbers: GutterLineNumbersConfig::default(),
        }
    }
}

impl From<Vec<GutterType>> for GutterConfig {
    fn from(x: Vec<GutterType>) -> Self {
        GutterConfig {
            layout: x,
            ..Default::default()
        }
    }
}

fn deserialize_gutter_seq_or_struct<'de, D>(deserializer: D) -> Result<GutterConfig, D::Error>
where
    D: Deserializer<'de>,
{
    struct GutterVisitor;

    impl<'de> serde::de::Visitor<'de> for GutterVisitor {
        type Value = GutterConfig;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(
                formatter,
                "an array of gutter names or a detailed gutter configuration"
            )
        }

        fn visit_seq<S>(self, mut seq: S) -> Result<Self::Value, S::Error>
        where
            S: serde::de::SeqAccess<'de>,
        {
            let mut gutters = Vec::new();
            while let Some(gutter) = seq.next_element::<String>()? {
                gutters.push(
                    gutter
                        .parse::<GutterType>()
                        .map_err(serde::de::Error::custom)?,
                )
            }

            Ok(gutters.into())
        }

        fn visit_map<M>(self, map: M) -> Result<Self::Value, M::Error>
        where
            M: serde::de::MapAccess<'de>,
        {
            let deserializer = serde::de::value::MapAccessDeserializer::new(map);
            Deserialize::deserialize(deserializer)
        }
    }

    deserializer.deserialize_any(GutterVisitor)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default, deny_unknown_fields)]
pub struct GutterLineNumbersConfig {
    /// Minimum number of characters to use for line number gutter. Defaults to 3.
    pub min_width: usize,
}

impl Default for GutterLineNumbersConfig {
    fn default() -> Self {
        Self { min_width: 3 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default, deny_unknown_fields)]
pub struct FilePickerConfig {
    /// IgnoreOptions
    /// Enables ignoring hidden files.
    /// Whether to hide hidden files in file picker and global search results. Defaults to true.
    pub hidden: bool,
    /// Enables following symlinks.
    /// Whether to follow symbolic links in file picker and file or directory completions. Defaults to true.
    pub follow_symlinks: bool,
    /// Hides symlinks that point into the current directory. Defaults to true.
    pub deduplicate_links: bool,
    /// Enables reading ignore files from parent directories. Defaults to true.
    pub parents: bool,
    /// Enables reading `.ignore` files.
    /// Whether to hide files listed in .ignore in file picker and global search results. Defaults to true.
    pub ignore: bool,
    /// Enables reading `.gitignore` files.
    /// Whether to hide files listed in .gitignore in file picker and global search results. Defaults to true.
    pub git_ignore: bool,
    /// Enables reading global .gitignore, whose path is specified in git's config: `core.excludefile` option.
    /// Whether to hide files listed in global .gitignore in file picker and global search results. Defaults to true.
    pub git_global: bool,
    /// Enables reading `.git/info/exclude` files.
    /// Whether to hide files listed in .git/info/exclude in file picker and global search results. Defaults to true.
    pub git_exclude: bool,
    /// WalkBuilder options
    /// Maximum Depth to recurse directories in file picker and global search. Defaults to `None`.
    pub max_depth: Option<usize>,
}

impl Default for FilePickerConfig {
    fn default() -> Self {
        Self {
            hidden: true,
            follow_symlinks: true,
            deduplicate_links: true,
            parents: true,
            ignore: true,
            git_ignore: true,
            git_global: true,
            git_exclude: true,
            max_depth: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default, deny_unknown_fields)]
pub struct FileExplorerConfig {
    /// IgnoreOptions
    /// Enables ignoring hidden files.
    /// Whether to hide hidden files in file explorer and global search results. Defaults to false.
    pub hidden: bool,
    /// Enables following symlinks.
    /// Whether to follow symbolic links in file picker and file or directory completions. Defaults to false.
    pub follow_symlinks: bool,
    /// Enables reading ignore files from parent directories. Defaults to false.
    pub parents: bool,
    /// Enables reading `.ignore` files.
    /// Whether to hide files listed in .ignore in file picker and global search results. Defaults to false.
    pub ignore: bool,
    /// Enables reading `.gitignore` files.
    /// Whether to hide files listed in .gitignore in file picker and global search results. Defaults to false.
    pub git_ignore: bool,
    /// Enables reading global .gitignore, whose path is specified in git's config: `core.excludefile` option.
    /// Whether to hide files listed in global .gitignore in file picker and global search results. Defaults to false.
    pub git_global: bool,
    /// Enables reading `.git/info/exclude` files.
    /// Whether to hide files listed in .git/info/exclude in file picker and global search results. Defaults to false.
    pub git_exclude: bool,
    /// Whether to flatten single-child directories in file explorer. Defaults to true.
    pub flatten_dirs: bool,
}

impl Default for FileExplorerConfig {
    fn default() -> Self {
        Self {
            hidden: false,
            follow_symlinks: false,
            parents: false,
            ignore: false,
            git_ignore: false,
            git_global: false,
            git_exclude: false,
            flatten_dirs: true,
        }
    }
}

fn serialize_alphabet<S>(alphabet: &[char], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let alphabet: String = alphabet.iter().collect();
    serializer.serialize_str(&alphabet)
}

fn deserialize_alphabet<'de, D>(deserializer: D) -> Result<Vec<char>, D::Error>
where
    D: Deserializer<'de>,
{
    use serde::de::Error;

    let str = String::deserialize(deserializer)?;
    let chars: Vec<_> = str.chars().collect();
    let unique_chars: HashSet<_> = chars.iter().copied().collect();
    if unique_chars.len() != chars.len() {
        return Err(<D::Error as Error>::custom(
            "jump-label-alphabet must contain unique characters",
        ));
    }
    Ok(chars)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default, deny_unknown_fields)]
pub struct Config {
    /// Padding to keep between the edge of the screen and the cursor when scrolling. Defaults to 5.
    pub scrolloff: usize,
    /// Number of lines to scroll at once. Defaults to 3
    pub scroll_lines: isize,
    /// Mouse support. Defaults to true.
    pub mouse: bool,
    /// Shell to use for shell commands. Defaults to ["cmd", "/C"] on Windows and ["sh", "-c"] otherwise.
    pub shell: Vec<String>,
    /// Line number mode.
    pub line_number: LineNumber,
    /// Highlight the lines cursors are currently on. Defaults to false.
    pub cursorline: CursorlineConfig,
    /// Highlight the columns cursors are currently on. Defaults to false.
    pub cursorcolumn: bool,
    #[serde(deserialize_with = "deserialize_gutter_seq_or_struct")]
    pub gutters: GutterConfig,
    /// Middle click paste support. Defaults to true.
    pub middle_click_paste: bool,
    /// Automatic insertion of pairs to parentheses, brackets,
    /// etc. Optionally, this can be a list of 2-tuples to specify a
    /// global list of characters to pair. Defaults to true.
    pub auto_pairs: AutoPairConfig,
    /// Automatic auto-completion, automatically pop up without user trigger. Defaults to true.
    pub auto_completion: bool,
    /// Enable filepath completion.
    /// Show files and directories if an existing path at the cursor was recognized,
    /// either absolute or relative to the current opened document or current working directory (if the buffer is not yet saved).
    /// Defaults to true.
    pub path_completion: bool,
    /// Configures completion of words from open buffers.
    /// Defaults to enabled with a trigger length of 7.
    pub word_completion: WordCompletion,
    /// Automatic formatting on save. Defaults to true.
    pub auto_format: bool,
    /// Automatically reload the current buffer when its file changes on disk. Defaults to false.
    pub auto_reload: bool,
    /// Default register used for yank/paste. Defaults to '"'
    pub default_yank_register: char,
    /// Automatic save on focus lost and/or after delay.
    /// Time delay in milliseconds since last edit after which auto save timer triggers.
    /// Time delay defaults to false with 3000ms delay. Focus lost defaults to false.
    #[serde(deserialize_with = "deserialize_auto_save")]
    pub auto_save: AutoSave,
    /// Set a global text_width
    pub text_width: usize,
    /// Time in milliseconds since last keypress before idle timers trigger.
    /// Used for various UI timeouts. Defaults to 250ms.
    #[serde(
        serialize_with = "serialize_duration_millis",
        deserialize_with = "deserialize_duration_millis"
    )]
    pub idle_timeout: Duration,
    /// Time in milliseconds after typing a word character before auto completions
    /// are shown, set to 5 for instant. Defaults to 250ms.
    #[serde(
        serialize_with = "serialize_duration_millis",
        deserialize_with = "deserialize_duration_millis"
    )]
    pub completion_timeout: Duration,
    /// Whether to insert the completion suggestion on hover. Defaults to true.
    pub preview_completion_insert: bool,
    pub completion_trigger_len: u8,
    /// Whether to instruct the LSP to replace the entire word when applying a completion
    /// or to only insert new text
    pub completion_replace: bool,
    /// Where completion suggestions are rendered: the vertical popup (default),
    /// the statusline (via the `completion-suggestions` statusline element), or both.
    pub completion_display: CompletionDisplay,
    /// When `completion-display` is `statusline`, append a space after a completion
    /// selected via mouse click. Skipped when the accepted item is a snippet with
    /// remaining placeholders or replaces an existing word that was clicked.
    /// Defaults to `false`.
    pub completion_mouse_append_whitespace: bool,
    /// `true` if helix should automatically add a line comment token if you're currently in a comment
    /// and press `enter`.
    pub continue_comments: bool,
    /// Whether to display infoboxes. Defaults to true.
    pub auto_info: bool,
    pub file_picker: FilePickerConfig,
    pub file_explorer: FileExplorerConfig,
    /// Configuration of the statusline elements
    pub statusline: StatusLineConfig,
    /// Shape for cursor in each mode
    pub cursor_shape: CursorShapeConfig,
    /// Set to `true` to override automatic detection of terminal truecolor support in the event of a false negative. Defaults to `false`.
    pub true_color: bool,
    /// Set to `true` to override automatic detection of terminal undercurl support in the event of a false negative. Defaults to `false`.
    pub undercurl: bool,
    /// Search configuration.
    #[serde(default)]
    pub search: SearchConfig,
    pub lsp: LspConfig,
    #[serde(default)]
    pub diff: DiffConfig,
    /// Default agent for answering review comments. Defaults to Claude.
    pub review_agent: crate::review::agent::ReviewAgentKind,
    /// Overrides for how `:copy-path url` builds links to the git remote.
    #[serde(default)]
    pub git_remote: GitRemoteConfig,
    pub terminal: Option<TerminalConfig>,
    /// Column numbers at which to draw the rulers. Defaults to `[]`, meaning no rulers.
    pub rulers: Vec<u16>,
    #[serde(default)]
    pub whitespace: WhitespaceConfig,
    /// Persistently display open buffers along the top
    pub bufferline: BufferLine,
    /// Vertical indent width guides.
    pub indent_guides: IndentGuidesConfig,
    /// Whether to color modes with different colors. Defaults to `false`.
    pub color_modes: bool,
    pub soft_wrap: SoftWrap,
    /// Workspace specific lsp ceiling dirs
    pub workspace_lsp_roots: Vec<PathBuf>,
    /// Which line ending to choose for new documents. Defaults to `native`. i.e. `crlf` on Windows, otherwise `lf`.
    pub default_line_ending: LineEndingConfig,
    /// Whether to automatically insert a trailing line-ending on write if missing. Defaults to `true`.
    pub insert_final_newline: bool,
    /// Whether to use atomic operations to write documents to disk.
    /// This prevents data loss if the editor is interrupted while writing the file, but may
    /// confuse some file watching/hot reloading programs. Defaults to `true`.
    pub atomic_save: bool,
    /// Whether to automatically remove all trailing line-endings after the final one on write.
    /// Defaults to `false`.
    pub trim_final_newlines: bool,
    /// Whether to automatically remove all whitespace characters preceding line-endings on write.
    /// Defaults to `false`.
    pub trim_trailing_whitespace: bool,
    /// Enables smart tab
    pub smart_tab: Option<SmartTabConfig>,
    /// Draw border around popups.
    pub popup_border: PopupBorderConfig,
    /// Which indent heuristic to use when a new line is inserted
    #[serde(default)]
    pub indent_heuristic: IndentationHeuristic,
    /// labels characters used in jumpmode
    #[serde(
        serialize_with = "serialize_alphabet",
        deserialize_with = "deserialize_alphabet"
    )]
    pub jump_label_alphabet: Vec<char>,
    /// Display diagnostic below the line they occur.
    pub inline_diagnostics: InlineDiagnosticsConfig,
    pub end_of_line_diagnostics: DiagnosticFilter,
    // Set to override the default clipboard provider
    pub clipboard_provider: ClipboardProvider,
    /// Whether to read settings from [EditorConfig](https://editorconfig.org) files. Defaults to
    /// `true`.
    pub editor_config: bool,
    /// Whether to render rainbow colors for matching brackets. Defaults to `false`.
    pub rainbow_brackets: bool,
    /// Whether to enable Kitty Keyboard Protocol
    pub kitty_keyboard_protocol: KittyKeyboardProtocolConfig,
}

#[derive(Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
pub enum KittyKeyboardProtocolConfig {
    #[default]
    Auto,
    Disabled,
    Enabled,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, Eq, PartialOrd, Ord)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct SmartTabConfig {
    pub enable: bool,
    pub supersede_menu: bool,
}

impl Default for SmartTabConfig {
    fn default() -> Self {
        SmartTabConfig {
            enable: true,
            supersede_menu: false,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct TerminalConfig {
    pub command: String,
    #[serde(default)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

#[cfg(windows)]
pub fn get_terminal_provider() -> Option<TerminalConfig> {
    use helix_stdx::env::binary_exists;

    if binary_exists("wt") {
        return Some(TerminalConfig {
            command: "wt".to_string(),
            args: vec![
                "new-tab".to_string(),
                "--title".to_string(),
                "DEBUG".to_string(),
                "cmd".to_string(),
                "/C".to_string(),
            ],
        });
    }

    Some(TerminalConfig {
        command: "conhost".to_string(),
        args: vec!["cmd".to_string(), "/C".to_string()],
    })
}

#[cfg(not(any(windows, target_arch = "wasm32")))]
pub fn get_terminal_provider() -> Option<TerminalConfig> {
    use helix_stdx::env::{binary_exists, env_var_is_set};

    if env_var_is_set("TMUX") && binary_exists("tmux") {
        return Some(TerminalConfig {
            command: "tmux".to_string(),
            args: vec!["split-window".to_string()],
        });
    }

    if env_var_is_set("WEZTERM_UNIX_SOCKET") && binary_exists("wezterm") {
        return Some(TerminalConfig {
            command: "wezterm".to_string(),
            args: vec!["cli".to_string(), "split-pane".to_string()],
        });
    }

    None
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default, deny_unknown_fields)]
pub struct DiffConfig {
    /// Show diff in a side-by-side split view. Defaults to false.
    pub split_view: bool,
}

impl Default for DiffConfig {
    fn default() -> Self {
        Self { split_view: false }
    }
}

/// Overrides for the URL shapes `:copy-path url` builds from the repository's
/// git remote. Every field is optional; when unset the shape is picked from the
/// remote's host, falling back to the GitLab layout for unrecognized (typically
/// self-hosted) forges.
///
/// Templates interpolate `{base}` (`scheme://host/repo`), `{host}`, `{repo}`,
/// `{commit}`, `{short-commit}`, `{path}`, `{line}` and `{end-line}`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default, deny_unknown_fields)]
pub struct GitRemoteConfig {
    /// Addresses the file at a commit, e.g. `{base}/-/blob/{commit}/{path}`.
    pub url_template: Option<String>,
    /// Appended when the selection covers a single line, e.g. `#L{line}`.
    pub line_template: Option<String>,
    /// Appended when the selection spans lines, e.g. `#L{line}-{end-line}`.
    pub line_range_template: Option<String>,
}

impl GitRemoteConfig {
    /// The templates to use for `host`: the configured overrides where given,
    /// the host's own shape everywhere else.
    pub fn template_for_host(&self, host: &str) -> helix_vcs::web_url::WebUrlTemplate {
        let mut template = helix_vcs::web_url::template_for_host(host);
        if let Some(file) = &self.url_template {
            template.file = file.clone();
        }
        if let Some(line) = &self.line_template {
            template.line = line.clone();
        }
        if let Some(line_range) = &self.line_range_template {
            template.line_range = line_range.clone();
        }
        template
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct LspConfig {
    /// Enables LSP
    pub enable: bool,
    /// Display LSP messagess from $/progress below statusline
    pub display_progress_messages: bool,
    /// Display LSP messages from window/showMessage below statusline
    pub display_messages: bool,
    /// Enable automatic pop up of signature help (parameter hints)
    pub auto_signature_help: bool,
    /// Display docs under signature help popup
    pub display_signature_help_docs: bool,
    /// Display inlay hints
    pub display_inlay_hints: bool,
    /// Maximum displayed length of inlay hints (excluding the added trailing `…`).
    /// If it's `None`, there's no limit
    pub inlay_hints_length_limit: Option<NonZeroU8>,
    /// Display document color swatches
    pub display_color_swatches: bool,
    /// Whether to enable snippet support
    pub snippets: bool,
    /// Whether to include declaration in the goto reference query
    pub goto_reference_include_declaration: bool,
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            enable: true,
            display_progress_messages: false,
            display_messages: true,
            auto_signature_help: true,
            display_signature_help_docs: true,
            display_inlay_hints: false,
            inlay_hints_length_limit: None,
            snippets: true,
            goto_reference_include_declaration: true,
            display_color_swatches: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default, deny_unknown_fields)]
pub struct SearchConfig {
    /// Smart case: Case insensitive searching unless pattern contains upper case characters. Defaults to true.
    pub smart_case: bool,
    /// Whether the search should wrap after depleting the matches. Default to true.
    pub wrap_around: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default, deny_unknown_fields)]
pub struct StatusLineConfig {
    #[serde(deserialize_with = "deserialize_statusline_elements")]
    pub left: Vec<StatusLineElement>,
    #[serde(deserialize_with = "deserialize_statusline_elements")]
    pub center: Vec<StatusLineElement>,
    #[serde(deserialize_with = "deserialize_statusline_elements")]
    pub right: Vec<StatusLineElement>,
    pub separator: String,
    pub mode: ModeConfig,
    pub diagnostics: Vec<Severity>,
    pub workspace_diagnostics: Vec<Severity>,
}

impl Default for StatusLineConfig {
    fn default() -> Self {
        use StatusLineElement as E;

        Self {
            left: vec![
                E::Mode,
                E::DebugSession,
                E::Spinner,
                E::FileName,
                E::ReadOnlyIndicator,
                E::FileModificationIndicator,
            ],
            center: vec![],
            right: vec![
                E::Diagnostics,
                E::Selections,
                E::Register,
                E::Position,
                E::FileEncoding,
            ],
            separator: String::from("│"),
            mode: ModeConfig::default(),
            diagnostics: vec![Severity::Warning, Severity::Error],
            workspace_diagnostics: vec![Severity::Warning, Severity::Error],
        }
    }
}

fn deserialize_statusline_elements<'de, D>(
    deserializer: D,
) -> Result<Vec<StatusLineElement>, D::Error>
where
    D: Deserializer<'de>,
{
    let values = Vec::<String>::deserialize(deserializer)?;
    let mut elements = Vec::with_capacity(values.len());

    for value in values {
        match parse_statusline_element(&value) {
            Some(element) => elements.push(element),
            None => log::warn!("Ignoring unknown statusline element `{value}`"),
        }
    }

    Ok(elements)
}

fn parse_statusline_element(value: &str) -> Option<StatusLineElement> {
    use StatusLineElement as E;

    Some(match value {
        "mode" => E::Mode,
        "spinner" => E::Spinner,
        "file-base-name" => E::FileBaseName,
        "file-name" => E::FileName,
        "file-absolute-path" => E::FileAbsolutePath,
        "file-modification-indicator" => E::FileModificationIndicator,
        "read-only-indicator" => E::ReadOnlyIndicator,
        "file-encoding" => E::FileEncoding,
        "file-line-ending" => E::FileLineEnding,
        "file-indent-style" => E::FileIndentStyle,
        "file-type" => E::FileType,
        "diagnostics" => E::Diagnostics,
        "workspace-diagnostics" => E::WorkspaceDiagnostics,
        "selections" => E::Selections,
        "primary-selection-length" => E::PrimarySelectionLength,
        "position" => E::Position,
        "separator" => E::Separator,
        "position-percentage" => E::PositionPercentage,
        "total-line-numbers" => E::TotalLineNumbers,
        "spacer" => E::Spacer,
        "version-control" => E::VersionControl,
        "register" => E::Register,
        "current-working-directory" => E::CurrentWorkingDirectory,
        "completion-suggestions" => E::CompletionSuggestions,
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default, deny_unknown_fields)]
pub struct ModeConfig {
    pub normal: String,
    pub insert: String,
    pub select: String,
}

impl Default for ModeConfig {
    fn default() -> Self {
        Self {
            normal: String::from("NOR"),
            insert: String::from("INS"),
            select: String::from("SEL"),
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StatusLineElement {
    /// The name of the active review conversation
    ReviewSession,
    /// The editor mode (Normal, Insert, Visual/Selection)
    Mode,

    /// While a debug session runs: what it debugs, and whether it is stopped
    DebugSession,

    /// The LSP activity spinner
    Spinner,

    /// The file basename (the leaf of the open file's path)
    FileBaseName,

    /// The relative file path
    FileName,

    /// The file absolute path
    FileAbsolutePath,

    // The file modification indicator
    FileModificationIndicator,

    /// An indicator that shows `"[readonly]"` when a file cannot be written
    ReadOnlyIndicator,

    /// The file encoding
    FileEncoding,

    /// The file line endings (CRLF or LF)
    FileLineEnding,

    /// The file indentation style
    FileIndentStyle,

    /// The file type (language ID or "text")
    FileType,

    /// A summary of the number of errors and warnings
    Diagnostics,

    /// A summary of the number of errors and warnings on file and workspace
    WorkspaceDiagnostics,

    /// The number of selections (cursors)
    Selections,

    /// The number of characters currently in primary selection
    PrimarySelectionLength,

    /// The cursor position
    Position,

    /// The separator string
    Separator,

    /// The cursor position as a percent of the total file
    PositionPercentage,

    /// The total line numbers of the current file
    TotalLineNumbers,

    /// A single space
    Spacer,

    /// Current version control information
    VersionControl,

    /// Indicator for selected register
    Register,

    /// The base of current working directory
    CurrentWorkingDirectory,

    /// Horizontal list of the top in-flight completion suggestions
    /// (only rendered in insert mode when a completion popup is active).
    CompletionSuggestions,
}

// Cursor shape is read and used on every rendered frame and so needs
// to be fast. Therefore we avoid a hashmap and use an enum indexed array.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShapeConfig([CursorKind; 3]);

impl CursorShapeConfig {
    pub fn from_mode(&self, mode: Mode) -> CursorKind {
        self.get(mode as usize).copied().unwrap_or_default()
    }
}

impl<'de> Deserialize<'de> for CursorShapeConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let m = HashMap::<Mode, CursorKind>::deserialize(deserializer)?;
        let into_cursor = |mode: Mode| m.get(&mode).copied().unwrap_or_default();
        Ok(CursorShapeConfig([
            into_cursor(Mode::Normal),
            into_cursor(Mode::Select),
            into_cursor(Mode::Insert),
        ]))
    }
}

impl Serialize for CursorShapeConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut map = serializer.serialize_map(Some(self.len()))?;
        let modes = [Mode::Normal, Mode::Select, Mode::Insert];
        for mode in modes {
            map.serialize_entry(&mode, &self.from_mode(mode))?;
        }
        map.end()
    }
}

impl std::ops::Deref for CursorShapeConfig {
    type Target = [CursorKind; 3];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Default for CursorShapeConfig {
    fn default() -> Self {
        Self([CursorKind::Block; 3])
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorlineConfig([bool; 3]);

impl CursorlineConfig {
    pub fn from_mode(&self, mode: Mode) -> bool {
        self.get(mode as usize).copied().unwrap_or(false)
    }
}

impl<'de> Deserialize<'de> for CursorlineConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::{IgnoredAny, MapAccess, Visitor};

        struct CursorlineVisitor;

        impl<'de> Visitor<'de> for CursorlineVisitor {
            type Value = CursorlineConfig;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a boolean or a table with normal/insert/select keys")
            }

            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(CursorlineConfig([v; 3]))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut result = [false; 3];
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "normal" => result[Mode::Normal as usize] = map.next_value::<bool>()?,
                        "insert" => result[Mode::Insert as usize] = map.next_value::<bool>()?,
                        "select" => result[Mode::Select as usize] = map.next_value::<bool>()?,
                        // Unknown mode names are silently ignored so typos don't
                        // abort the entire config load.
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(CursorlineConfig(result))
            }
        }

        deserializer.deserialize_any(CursorlineVisitor)
    }
}

impl Serialize for CursorlineConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut map = serializer.serialize_map(Some(self.len()))?;
        let modes = [Mode::Normal, Mode::Select, Mode::Insert];
        for mode in modes {
            map.serialize_entry(&mode, &self.from_mode(mode))?;
        }
        map.end()
    }
}

impl std::ops::Deref for CursorlineConfig {
    type Target = [bool; 3];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Default for CursorlineConfig {
    fn default() -> Self {
        Self([false; 3])
    }
}

#[cfg(test)]
mod tests {
    use super::Config;
    use crate::document::Mode;

    fn parse_editor_config(toml: &str) -> Config {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn cursorline_true_enables_all_modes() {
        let config = parse_editor_config("cursorline = true");

        assert!(config.cursorline.from_mode(Mode::Normal));
        assert!(config.cursorline.from_mode(Mode::Insert));
        assert!(config.cursorline.from_mode(Mode::Select));
    }

    #[test]
    fn cursorline_false_disables_all_modes() {
        let config = parse_editor_config("cursorline = false");

        assert!(!config.cursorline.from_mode(Mode::Normal));
        assert!(!config.cursorline.from_mode(Mode::Insert));
        assert!(!config.cursorline.from_mode(Mode::Select));
    }

    #[test]
    fn cursorline_partial_table_defaults_unspecified_modes_to_false() {
        let config = parse_editor_config(
            r#"
            [cursorline]
            normal = true
        "#,
        );

        assert!(config.cursorline.from_mode(Mode::Normal));
        assert!(!config.cursorline.from_mode(Mode::Insert));
        assert!(!config.cursorline.from_mode(Mode::Select));
    }

    #[test]
    fn cursorline_ignores_unknown_keys_without_affecting_valid_modes() {
        let config = parse_editor_config(
            r#"
            [cursorline]
            normal = true
            typo = "x"
        "#,
        );

        assert!(config.cursorline.from_mode(Mode::Normal));
        assert!(!config.cursorline.from_mode(Mode::Insert));
        assert!(!config.cursorline.from_mode(Mode::Select));
    }
}

pub use helix_core::syntax::config::CompletionDisplay;

/// bufferline render modes
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BufferLine {
    /// Don't render bufferline
    #[default]
    Never,
    /// Always render
    Always,
    /// Only if multiple buffers are open
    Multiple,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LineNumber {
    /// Show absolute line number
    Absolute,

    /// If focused and in normal/select mode, show relative line number to the primary cursor.
    /// If unfocused or in insert mode, show absolute line number.
    Relative,
}

impl std::str::FromStr for LineNumber {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "absolute" | "abs" => Ok(Self::Absolute),
            "relative" | "rel" => Ok(Self::Relative),
            _ => anyhow::bail!("Line number can only be `absolute` or `relative`."),
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GutterType {
    /// Show diagnostics and other features like breakpoints
    Diagnostics,
    /// Show line numbers
    LineNumbers,
    /// Show one blank space
    Spacer,
    /// Highlight local changes
    Diff,
    /// Mark the lines whose block below is folded
    Folds,
}

impl std::str::FromStr for GutterType {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "diagnostics" => Ok(Self::Diagnostics),
            "spacer" => Ok(Self::Spacer),
            "line-numbers" => Ok(Self::LineNumbers),
            "diff" => Ok(Self::Diff),
            "folds" => Ok(Self::Folds),
            _ => anyhow::bail!(
                "Gutter type can only be `diagnostics`, `spacer`, `line-numbers`, `diff` or `folds`."
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WhitespaceConfig {
    pub render: WhitespaceRender,
    pub characters: WhitespaceCharacters,
}

impl Default for WhitespaceConfig {
    fn default() -> Self {
        Self {
            render: WhitespaceRender::Basic(WhitespaceRenderValue::None),
            characters: WhitespaceCharacters::default(),
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, rename_all = "kebab-case")]
pub enum WhitespaceRender {
    Basic(WhitespaceRenderValue),
    Specific {
        default: Option<WhitespaceRenderValue>,
        space: Option<WhitespaceRenderValue>,
        nbsp: Option<WhitespaceRenderValue>,
        nnbsp: Option<WhitespaceRenderValue>,
        tab: Option<WhitespaceRenderValue>,
        newline: Option<WhitespaceRenderValue>,
    },
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WhitespaceRenderValue {
    None,
    // TODO
    // Selection,
    All,
}

impl WhitespaceRender {
    pub fn space(&self) -> WhitespaceRenderValue {
        match *self {
            Self::Basic(val) => val,
            Self::Specific { default, space, .. } => {
                space.or(default).unwrap_or(WhitespaceRenderValue::None)
            }
        }
    }
    pub fn nbsp(&self) -> WhitespaceRenderValue {
        match *self {
            Self::Basic(val) => val,
            Self::Specific { default, nbsp, .. } => {
                nbsp.or(default).unwrap_or(WhitespaceRenderValue::None)
            }
        }
    }
    pub fn nnbsp(&self) -> WhitespaceRenderValue {
        match *self {
            Self::Basic(val) => val,
            Self::Specific { default, nnbsp, .. } => {
                nnbsp.or(default).unwrap_or(WhitespaceRenderValue::None)
            }
        }
    }
    pub fn tab(&self) -> WhitespaceRenderValue {
        match *self {
            Self::Basic(val) => val,
            Self::Specific { default, tab, .. } => {
                tab.or(default).unwrap_or(WhitespaceRenderValue::None)
            }
        }
    }
    pub fn newline(&self) -> WhitespaceRenderValue {
        match *self {
            Self::Basic(val) => val,
            Self::Specific {
                default, newline, ..
            } => newline.or(default).unwrap_or(WhitespaceRenderValue::None),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct AutoSave {
    /// Auto save after a delay in milliseconds. Defaults to disabled.
    #[serde(default)]
    pub after_delay: AutoSaveAfterDelay,
    /// Auto save on focus lost. Defaults to false.
    #[serde(default)]
    pub focus_lost: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AutoSaveAfterDelay {
    #[serde(default)]
    /// Enable auto save after delay. Defaults to false.
    pub enable: bool,
    #[serde(default = "default_auto_save_delay")]
    /// Time delay in milliseconds. Defaults to [DEFAULT_AUTO_SAVE_DELAY].
    pub timeout: u64,
}

impl Default for AutoSaveAfterDelay {
    fn default() -> Self {
        Self {
            enable: false,
            timeout: DEFAULT_AUTO_SAVE_DELAY,
        }
    }
}

fn default_auto_save_delay() -> u64 {
    DEFAULT_AUTO_SAVE_DELAY
}

fn deserialize_auto_save<'de, D>(deserializer: D) -> Result<AutoSave, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize, Serialize)]
    #[serde(untagged, deny_unknown_fields, rename_all = "kebab-case")]
    enum AutoSaveToml {
        EnableFocusLost(bool),
        AutoSave(AutoSave),
    }

    match AutoSaveToml::deserialize(deserializer)? {
        AutoSaveToml::EnableFocusLost(focus_lost) => Ok(AutoSave {
            focus_lost,
            ..Default::default()
        }),
        AutoSaveToml::AutoSave(auto_save) => Ok(auto_save),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WhitespaceCharacters {
    pub space: char,
    pub nbsp: char,
    pub nnbsp: char,
    pub tab: char,
    pub tabpad: char,
    pub newline: char,
}

impl Default for WhitespaceCharacters {
    fn default() -> Self {
        Self {
            space: '·',   // U+00B7
            nbsp: '⍽',    // U+237D
            nnbsp: '␣',   // U+2423
            tab: '→',     // U+2192
            newline: '⏎', // U+23CE
            tabpad: ' ',
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct IndentGuidesConfig {
    pub render: bool,
    pub character: char,
    pub skip_levels: u8,
}

impl Default for IndentGuidesConfig {
    fn default() -> Self {
        Self {
            skip_levels: 0,
            render: false,
            character: '│',
        }
    }
}

/// Line ending configuration.
#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LineEndingConfig {
    /// The platform's native line ending.
    ///
    /// `crlf` on Windows, otherwise `lf`.
    #[default]
    Native,
    /// Line feed.
    LF,
    /// Carriage return followed by line feed.
    Crlf,
    /// Form feed.
    #[cfg(feature = "unicode-lines")]
    FF,
    /// Carriage return.
    #[cfg(feature = "unicode-lines")]
    CR,
    /// Next line.
    #[cfg(feature = "unicode-lines")]
    Nel,
}

impl From<LineEndingConfig> for LineEnding {
    fn from(line_ending: LineEndingConfig) -> Self {
        match line_ending {
            LineEndingConfig::Native => NATIVE_LINE_ENDING,
            LineEndingConfig::LF => LineEnding::LF,
            LineEndingConfig::Crlf => LineEnding::Crlf,
            #[cfg(feature = "unicode-lines")]
            LineEndingConfig::FF => LineEnding::FF,
            #[cfg(feature = "unicode-lines")]
            LineEndingConfig::CR => LineEnding::CR,
            #[cfg(feature = "unicode-lines")]
            LineEndingConfig::Nel => LineEnding::Nel,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PopupBorderConfig {
    None,
    All,
    Popup,
    Menu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct WordCompletion {
    pub enable: bool,
    pub trigger_length: NonZeroU8,
}

impl Default for WordCompletion {
    fn default() -> Self {
        Self {
            enable: true,
            trigger_length: NonZeroU8::new(7).unwrap(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            scrolloff: 5,
            scroll_lines: 3,
            mouse: true,
            shell: if cfg!(windows) {
                vec!["cmd".to_owned(), "/C".to_owned()]
            } else {
                vec!["sh".to_owned(), "-c".to_owned()]
            },
            line_number: LineNumber::Absolute,
            cursorline: CursorlineConfig::default(),
            cursorcolumn: false,
            gutters: GutterConfig::default(),
            middle_click_paste: true,
            auto_pairs: AutoPairConfig::default(),
            auto_completion: true,
            path_completion: true,
            word_completion: WordCompletion::default(),
            auto_format: true,
            auto_reload: false,
            default_yank_register: '"',
            auto_save: AutoSave::default(),
            idle_timeout: Duration::from_millis(250),
            completion_timeout: Duration::from_millis(250),
            preview_completion_insert: true,
            completion_trigger_len: 2,
            auto_info: true,
            file_picker: FilePickerConfig::default(),
            file_explorer: FileExplorerConfig::default(),
            statusline: StatusLineConfig::default(),
            cursor_shape: CursorShapeConfig::default(),
            true_color: false,
            undercurl: false,
            search: SearchConfig::default(),
            lsp: LspConfig::default(),
            diff: DiffConfig::default(),
            review_agent: crate::review::agent::ReviewAgentKind::default(),
            git_remote: GitRemoteConfig::default(),
            terminal: get_terminal_provider(),
            rulers: Vec::new(),
            whitespace: WhitespaceConfig::default(),
            bufferline: BufferLine::default(),
            indent_guides: IndentGuidesConfig::default(),
            color_modes: false,
            soft_wrap: SoftWrap {
                enable: Some(false),
                ..SoftWrap::default()
            },
            text_width: 80,
            completion_replace: false,
            completion_display: CompletionDisplay::default(),
            completion_mouse_append_whitespace: false,
            continue_comments: true,
            workspace_lsp_roots: Vec::new(),
            default_line_ending: LineEndingConfig::default(),
            insert_final_newline: true,
            atomic_save: true,
            trim_final_newlines: false,
            trim_trailing_whitespace: false,
            smart_tab: Some(SmartTabConfig::default()),
            popup_border: PopupBorderConfig::None,
            indent_heuristic: IndentationHeuristic::default(),
            jump_label_alphabet: ('a'..='z').collect(),
            inline_diagnostics: InlineDiagnosticsConfig::default(),
            end_of_line_diagnostics: DiagnosticFilter::Enable(Severity::Hint),
            clipboard_provider: ClipboardProvider::default(),
            editor_config: true,
            rainbow_brackets: false,
            kitty_keyboard_protocol: Default::default(),
        }
    }
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            wrap_around: true,
            smart_case: true,
        }
    }
}

enum PreparedGitRevision {
    Existing(DocumentId),
    New(Box<Document>),
}

/// Represents a diff range between two git references.
#[derive(Debug, Clone)]
pub struct DiffRange {
    pub base_ref: String,
    pub target_ref: Option<String>,
}

impl DiffRange {
    /// Parse a diff range string.
    /// - `"a..b"` → base `a`, target `Some(b)`
    /// - `"a!"` → base `a^`, target `Some(a)` (changes introduced by commit a)
    /// - `"a"` → base `a`, target `None` (a vs working tree)
    pub fn parse(range_str: &str) -> anyhow::Result<Self> {
        if let Some((base, target)) = range_str.split_once("..") {
            anyhow::ensure!(
                !base.is_empty() && !target.is_empty() && !target.starts_with('.'),
                "invalid range: both sides must be non-empty"
            );
            Ok(Self {
                base_ref: base.to_string(),
                target_ref: Some(target.to_string()),
            })
        } else if let Some(base) = range_str
            .strip_suffix("^!")
            .or_else(|| range_str.strip_suffix('!'))
        {
            anyhow::ensure!(
                !base.is_empty(),
                "invalid range: '!' must follow a reference"
            );
            Ok(Self {
                base_ref: format!("{}^", base),
                target_ref: Some(base.to_string()),
            })
        } else {
            anyhow::ensure!(!range_str.is_empty(), "invalid range: cannot be empty");
            Ok(Self {
                base_ref: range_str.to_string(),
                target_ref: None,
            })
        }
    }

    /// Resolve range syntax that needs repository information, then validate
    /// both endpoints before changing the editor's active range.
    pub fn resolve(cwd: &Path, input: &str) -> anyhow::Result<Self> {
        #[cfg(feature = "git")]
        {
            let range = if let Some((base, target)) = input.split_once("...") {
                anyhow::ensure!(
                    !base.is_empty() && !target.is_empty(),
                    "both range endpoints are required"
                );
                Self {
                    base_ref: helix_vcs::git::merge_base(cwd, base, target)?,
                    target_ref: Some(target.to_string()),
                }
            } else {
                Self::parse(input)?
            };
            range.validate(cwd)?;
            Ok(range)
        }
        #[cfg(not(feature = "git"))]
        {
            let _ = (cwd, input);
            anyhow::bail!("git support not compiled in")
        }
    }

    pub fn validate(&self, cwd: &Path) -> anyhow::Result<()> {
        #[cfg(feature = "git")]
        {
            helix_vcs::git::validate_diff_range(cwd, &self.base_ref, self.target_ref.as_deref())
        }
        #[cfg(not(feature = "git"))]
        {
            let _ = cwd;
            anyhow::bail!("git support not compiled in")
        }
    }

    pub fn display(&self) -> String {
        match &self.target_ref {
            Some(t) => format!("{}..{}", self.base_ref, t),
            None => self.base_ref.clone(),
        }
    }
}

#[cfg(test)]
mod diff_range_tests {
    use super::DiffRange;

    #[test]
    fn parses_single_ref_ranges() {
        let range = DiffRange::parse("HEAD").unwrap();
        assert_eq!(range.base_ref, "HEAD");
        assert_eq!(range.target_ref, None);
        assert_eq!(range.display(), "HEAD");
    }

    #[test]
    fn parses_bang_ranges() {
        let range = DiffRange::parse("abc1234!").unwrap();
        assert_eq!(range.base_ref, "abc1234^");
        assert_eq!(range.target_ref.as_deref(), Some("abc1234"));
        assert_eq!(range.display(), "abc1234^..abc1234");
        let git_style = DiffRange::parse("HEAD^!").unwrap();
        assert_eq!(git_style.base_ref, "HEAD^");
        assert_eq!(git_style.target_ref.as_deref(), Some("HEAD"));
    }

    #[test]
    fn parses_explicit_commit_ranges() {
        let range = DiffRange::parse("main..feature").unwrap();
        assert_eq!(range.base_ref, "main");
        assert_eq!(range.target_ref.as_deref(), Some("feature"));
        assert_eq!(range.display(), "main..feature");
    }

    #[test]
    fn rejects_invalid_ranges() {
        for invalid in ["", "!", "..HEAD", "HEAD.."] {
            assert!(
                DiffRange::parse(invalid).is_err(),
                "expected '{invalid}' to be rejected"
            );
        }
    }
}

/// An editable result with side snapshots and an optional base reference.
#[derive(Debug, Clone)]
pub struct MergeViewState {
    pub marker_size: usize,
    pub base_doc_id: Option<DocumentId>,
    pub base_view_id: Option<ViewId>,
    pub ours_doc_id: DocumentId,
    pub theirs_doc_id: DocumentId,
    pub result_doc_id: DocumentId,
    pub ours_view_id: ViewId,
    pub theirs_view_id: ViewId,
    pub result_view_id: ViewId,
    /// Canonical path of the conflicted file when `:merge` opened.
    pub result_path: PathBuf,
    pub sync_scroll: bool,
    pub fingerprint: String,
    pub stale: bool,
    pub finished: bool,
    pub ours_label: String,
    pub theirs_label: String,
    pub ours_diff: helix_vcs::DiffHandle,
    pub theirs_diff: helix_vcs::DiffHandle,
    pub base_diff: Option<helix_vcs::DiffHandle>,
    pub whole_file: bool,
    pub ours_deleted: bool,
    pub theirs_deleted: bool,
    pub delete_result: bool,
    /// `Document::version()` when deletion was accepted, so undoing or editing
    /// the result buffer clears the pending deletion state immediately.
    pub delete_doc_version: Option<i32>,
    pub result_on_disk: Option<Arc<[u8]>>,
    pub review_range: Option<DiffRange>,
    /// Tracks the last accept so a follow-up accept (e.g. ours → theirs)
    /// replaces the inserted text instead of searching for markers that
    /// no longer exist. Cleared on conflict navigation.
    pub last_resolution: Option<crate::merge_view::LastResolution>,
}

impl MergeViewState {
    pub fn doc_in_view(&self, id: ViewId) -> DocumentId {
        if id == self.ours_view_id {
            self.ours_doc_id
        } else if id == self.theirs_view_id {
            self.theirs_doc_id
        } else if Some(id) == self.base_view_id {
            self.base_doc_id.unwrap()
        } else {
            self.result_doc_id
        }
    }
    pub fn contains_view(&self, id: ViewId) -> bool {
        id == self.ours_view_id
            || id == self.theirs_view_id
            || id == self.result_view_id
            || self.base_view_id == Some(id)
    }

    pub fn is_delete_pending(&self, doc: &Document) -> bool {
        self.delete_result
            && self.delete_doc_version == Some(doc.version())
            && doc.text().len_chars() == 0
    }
}

#[derive(Debug, Clone, Default)]
pub struct Breakpoint {
    pub id: Option<usize>,
    pub verified: bool,
    pub message: Option<String>,

    pub line: usize,
    pub column: Option<usize>,
    pub condition: Option<String>,
    pub hit_condition: Option<String>,
    pub log_message: Option<String>,
}

/// A DAP "evaluate expression" result, complete rather than trimmed to what the
/// status line can show.
#[derive(Debug, Clone)]
pub struct DapEvalResult {
    /// The expression that produced the value, used to head the entry when the
    /// result is written out to a buffer.
    pub expression: String,
    /// The full, untrimmed value.
    pub value: String,
    /// Where the value was written in the debug console, if it was: the console
    /// document at the time, and where the entry starts.
    pub console_entry: Option<(DocumentId, usize)>,
}

use futures_util::stream::{Flatten, Once};

type Diagnostics = BTreeMap<Uri, Vec<(lsp::Diagnostic, DiagnosticProvider)>>;

pub struct Editor {
    /// Current editing mode.
    pub mode: Mode,
    pub tree: Tree,
    pub next_document_id: DocumentId,
    pub documents: BTreeMap<DocumentId, Document>,

    // We Flatten<> to resolve the inner DocumentSavedEventFuture. For that we need a stream of streams, hence the Once<>.
    // https://stackoverflow.com/a/66875668
    pub saves: HashMap<DocumentId, UnboundedSender<Once<DocumentSavedEventFuture>>>,
    pub save_queue: SelectAll<Flatten<UnboundedReceiverStream<Once<DocumentSavedEventFuture>>>>,
    pub write_count: usize,

    pub count: Option<std::num::NonZeroUsize>,
    pub selected_register: Option<char>,
    pub registers: Registers,
    /// Passphrases that opened an encrypted file this session.
    pub pgp_passphrases: crate::pgp::Passphrases,
    pub macro_recording: Option<(char, Vec<KeyEvent>)>,
    pub macro_replaying: Vec<char>,
    pub language_servers: helix_lsp::Registry,
    pub diagnostics: Diagnostics,
    pub diff_providers: DiffProviderRegistry,
    /// All diff/merge runtime state (range, active views, merge sessions, etc.).
    pub diff: crate::diff_view::DiffSession,

    pub debug_adapters: dap::registry::Registry,
    pub breakpoints: HashMap<PathBuf, Vec<Breakpoint>>,

    pub syn_loader: Arc<ArcSwap<syntax::Loader>>,
    pub theme_loader: Arc<theme::Loader>,
    /// last_theme is used for theme previews. We store the current theme here,
    /// and if previewing is cancelled, we can return to it.
    pub last_theme: Option<Theme>,
    /// The currently applied editor theme. While previewing a theme, the previewed theme
    /// is set here.
    pub theme: Theme,

    /// The primary Selection prior to starting a goto_line_number preview. This is
    /// restored when the preview is aborted, or added to the jumplist when it is
    /// confirmed.
    pub last_selection: Option<Selection>,

    pub status_msg: Option<(Cow<'static, str>, Severity)>,
    /// The most recent DAP "evaluate expression" result, kept independently of
    /// `status_msg` so a double-click can still retrieve it after the first click of
    /// the double-click clears the status line. Cleared on use or on a new/failed eval.
    pub dap_eval_result: Option<DapEvalResult>,
    /// The debug console: the buffer evaluate results, program output and stops are
    /// written to, and whose last line takes console input.
    pub dap_console: crate::handlers::dap_console::DapConsole,
    /// The line (0-based) `peek_file_line` last showed in another view, marked
    /// there until that view's cursor leaves it.
    pub peek: Option<(ViewId, DocumentId, usize)>,
    pub autoinfo: Option<Info>,

    pub config: Arc<dyn DynAccess<Config>>,
    pub auto_pairs: Option<AutoPairs>,

    pub idle_timer: Pin<Box<Sleep>>,
    redraw_timer: Pin<Box<Sleep>>,
    last_motion: Option<Motion>,
    pub last_completion: Option<CompleteAction>,
    last_cwd: Option<PathBuf>,

    pub exit_code: i32,

    pub config_events: (UnboundedSender<ConfigEvent>, UnboundedReceiver<ConfigEvent>),
    pub needs_redraw: bool,
    /// Cached position of the cursor calculated during rendering.
    /// The content of `cursor_cache` is returned by `Editor::cursor` if
    /// set to `Some(_)`. The value will be cleared after it's used.
    /// If `cursor_cache` is `None` then the `Editor::cursor` function will
    /// calculate the cursor position.
    ///
    /// `Some(None)` represents a cursor position outside of the visible area.
    /// This will just cause `Editor::cursor` to return `None`.
    ///
    /// This cache is only a performance optimization to
    /// avoid calculating the cursor position multiple
    /// times during rendering and should not be set by other functions.
    pub handlers: Handlers,

    pub mouse_down_range: Option<Range>,
    pub cursor_cache: CursorCache,
}

pub type Motion = Box<dyn Fn(&mut Editor)>;

#[derive(Debug)]
pub enum EditorEvent {
    DocumentSaved(DocumentSavedEventResult),
    ConfigEvent(ConfigEvent),
    LanguageServerMessage((LanguageServerId, Call)),
    DebuggerEvent((DebugAdapterId, dap::Payload)),
    IdleTimer,
    Redraw,
}

#[derive(Debug, Clone)]
pub enum ConfigEvent {
    Refresh,
    Update(Box<Config>),
}

enum ThemeAction {
    Set,
    Preview,
}

#[derive(Debug, Clone)]
pub enum CompleteAction {
    Triggered,
    /// A savepoint of the currently selected completion. The savepoint
    /// MUST be restored before sending any event to the LSP
    Selected {
        savepoint: Arc<SavePoint>,
    },
    Applied {
        trigger_offset: usize,
        changes: Vec<Change>,
        placeholder: bool,
    },
}

#[derive(Debug, Copy, Clone)]
pub enum Action {
    Load,
    Replace,
    HorizontalSplit,
    VerticalSplit,
}

impl Action {
    /// Whether to align the view to the cursor after executing this action
    pub fn align_view(&self, view: &View, new_doc: DocumentId) -> bool {
        !matches!((self, view.doc == new_doc), (Action::Load, false))
    }
}

/// Error thrown on failed document closed
pub enum CloseError {
    /// Document doesn't exist
    DoesNotExist,
    /// Buffer is modified
    BufferModified(String),
    /// Document failed to save
    SaveError(anyhow::Error),
}

impl Editor {
    pub fn new(
        mut area: Rect,
        theme_loader: Arc<theme::Loader>,
        syn_loader: Arc<ArcSwap<syntax::Loader>>,
        config: Arc<dyn DynAccess<Config>>,
        handlers: Handlers,
    ) -> Self {
        let language_servers = helix_lsp::Registry::new(syn_loader.clone());
        let conf = config.load();
        let auto_pairs = (&conf.auto_pairs).into();

        // HAXX: offset the render area height by 1 to account for prompt/commandline
        area.height -= 1;

        let mut editor = Self {
            mode: Mode::Normal,
            tree: Tree::new(area),
            next_document_id: DocumentId::default(),
            documents: BTreeMap::new(),
            saves: HashMap::new(),
            save_queue: SelectAll::new(),
            write_count: 0,
            count: None,
            selected_register: None,
            macro_recording: None,
            macro_replaying: Vec::new(),
            theme: theme_loader.default(),
            language_servers,
            diagnostics: Diagnostics::new(),
            diff_providers: DiffProviderRegistry::default(),
            diff: crate::diff_view::DiffSession::default(),
            debug_adapters: dap::registry::Registry::new(),
            breakpoints: HashMap::new(),
            syn_loader,
            theme_loader,
            last_theme: None,
            last_selection: None,
            pgp_passphrases: crate::pgp::Passphrases::default(),
            registers: Registers::new(Box::new(arc_swap::access::Map::new(
                Arc::clone(&config),
                |config: &Config| &config.clipboard_provider,
            ))),
            status_msg: None,
            dap_eval_result: None,
            dap_console: Default::default(),
            peek: None,
            autoinfo: None,
            idle_timer: Box::pin(sleep(conf.idle_timeout)),
            redraw_timer: Box::pin(sleep(Duration::MAX)),
            last_motion: None,
            last_completion: None,
            last_cwd: None,
            config,
            auto_pairs,
            exit_code: 0,
            config_events: unbounded_channel(),
            needs_redraw: false,
            handlers,
            mouse_down_range: None,
            cursor_cache: CursorCache::default(),
        };
        editor.set_review_agent(conf.review_agent);
        editor
    }

    pub fn popup_border(&self) -> bool {
        self.config().popup_border == PopupBorderConfig::All
            || self.config().popup_border == PopupBorderConfig::Popup
    }

    pub fn menu_border(&self) -> bool {
        self.config().popup_border == PopupBorderConfig::All
            || self.config().popup_border == PopupBorderConfig::Menu
    }

    pub fn apply_motion<F: Fn(&mut Self) + 'static>(&mut self, motion: F) {
        motion(self);
        self.last_motion = Some(Box::new(motion));
    }

    pub fn repeat_last_motion(&mut self, count: usize) {
        if let Some(motion) = self.last_motion.take() {
            for _ in 0..count {
                motion(self);
            }
            self.last_motion = Some(motion);
        }
    }
    /// Current editing mode for the [`Editor`].
    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn config(&self) -> DynGuard<Config> {
        self.config.load()
    }

    /// Call if the config has changed to let the editor update all
    /// relevant members.
    pub fn refresh_config(&mut self, old_config: &Config) {
        let config = self.config();
        // Preserve a :review-session override through unrelated config updates.
        if config.review_agent != old_config.review_agent {
            self.set_review_agent(config.review_agent);
        }
        self.auto_pairs = (&config.auto_pairs).into();
        self.reset_idle_timer();
        self._refresh();
        helix_event::dispatch(crate::events::ConfigDidChange {
            editor: self,
            old: old_config,
            new: &config,
        })
    }

    pub fn clear_idle_timer(&mut self) {
        // equivalent to internal Instant::far_future() (30 years)
        self.idle_timer
            .as_mut()
            .reset(Instant::now() + Duration::from_secs(86400 * 365 * 30));
    }

    pub fn reset_idle_timer(&mut self) {
        let config = self.config();
        self.idle_timer
            .as_mut()
            .reset(Instant::now() + config.idle_timeout);
    }

    pub fn clear_status(&mut self) {
        self.status_msg = None;
    }

    #[inline]
    pub fn set_status<T: Into<Cow<'static, str>>>(&mut self, status: T) {
        let status = status.into();
        log::debug!("editor status: {}", status);
        self.status_msg = Some((status, Severity::Info));
    }

    #[inline]
    pub fn set_error<T: Into<Cow<'static, str>>>(&mut self, error: T) {
        let error = error.into();
        log::debug!("editor error: {}", error);
        self.status_msg = Some((error, Severity::Error));
    }

    #[inline]
    pub fn set_warning<T: Into<Cow<'static, str>>>(&mut self, warning: T) {
        let warning = warning.into();
        log::warn!("editor warning: {}", warning);
        self.status_msg = Some((warning, Severity::Warning));
    }

    #[inline]
    pub fn get_status(&self) -> Option<(&Cow<'static, str>, &Severity)> {
        self.status_msg.as_ref().map(|(status, sev)| (status, sev))
    }

    /// Returns true if the current status is an error
    #[inline]
    pub fn is_err(&self) -> bool {
        self.status_msg
            .as_ref()
            .map(|(_, sev)| *sev == Severity::Error)
            .unwrap_or(false)
    }

    pub fn unset_theme_preview(&mut self) {
        if let Some(last_theme) = self.last_theme.take() {
            self.set_theme(last_theme);
        }
        // None likely occurs when the user types ":theme" and then exits before previewing
    }

    pub fn set_theme_preview(&mut self, theme: Theme) {
        self.set_theme_impl(theme, ThemeAction::Preview);
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.set_theme_impl(theme, ThemeAction::Set);
    }

    fn set_theme_impl(&mut self, theme: Theme, preview: ThemeAction) {
        // `ui.selection` is the only scope required to be able to render a theme.
        if theme.find_highlight_exact("ui.selection").is_none() {
            self.set_error("Invalid theme: `ui.selection` required");
            return;
        }

        let scopes = theme.scopes();
        (*self.syn_loader).load().set_scopes(scopes.to_vec());

        match preview {
            ThemeAction::Preview => {
                let last_theme = std::mem::replace(&mut self.theme, theme);
                // only insert on first preview: this will be the last theme the user has saved
                self.last_theme.get_or_insert(last_theme);
            }
            ThemeAction::Set => {
                self.last_theme = None;
                self.theme = theme;
            }
        }

        self._refresh();
    }

    #[inline]
    pub fn language_server_by_id(
        &self,
        language_server_id: LanguageServerId,
    ) -> Option<&helix_lsp::Client> {
        self.language_servers
            .get_by_id(language_server_id)
            .map(|client| &**client)
    }

    /// Refreshes the language server for a given document
    pub fn refresh_language_servers(&mut self, doc_id: DocumentId) {
        self.launch_language_servers(doc_id)
    }

    /// moves/renames a path, invoking any event handlers (currently only lsp)
    /// and calling `set_doc_path` if the file is open in the editor
    pub fn move_path(&mut self, old_path: &Path, new_path: &Path) -> io::Result<()> {
        let new_path = canonicalize(new_path);
        // sanity check
        if old_path == new_path {
            return Ok(());
        }
        let is_dir = old_path.is_dir();
        let language_servers: Vec<_> = self
            .language_servers
            .iter_clients()
            .filter(|client| client.is_initialized())
            .cloned()
            .collect();
        for language_server in language_servers {
            let Some(request) = language_server.will_rename(old_path, &new_path, is_dir) else {
                continue;
            };
            let edit = match helix_lsp::block_on(request) {
                Ok(edit) => edit.unwrap_or_default(),
                Err(err) => {
                    log::error!("invalid willRename response: {err:?}");
                    continue;
                }
            };
            if let Err(err) = self.apply_workspace_edit(language_server.offset_encoding(), &edit) {
                log::error!("failed to apply workspace edit: {err:?}")
            }
        }

        if old_path.exists() {
            fs::rename(old_path, &new_path)?;
        }

        if let Some(doc) = self.document_by_path(old_path) {
            self.set_doc_path(doc.id(), &new_path);
        }
        let is_dir = new_path.is_dir();
        for ls in self.language_servers.iter_clients() {
            // A new language server might have been started in `set_doc_path` and won't
            // be initialized yet. Skip the `did_rename` notification for this server.
            if !ls.is_initialized() {
                continue;
            }
            ls.did_rename(old_path, &new_path, is_dir);
        }
        self.language_servers
            .file_event_handler
            .file_changed(old_path.to_owned());
        self.language_servers
            .file_event_handler
            .file_changed(new_path);
        Ok(())
    }

    pub fn set_doc_path(&mut self, doc_id: DocumentId, path: &Path) {
        let doc = doc_mut!(self, &doc_id);
        let old_path = doc.path();

        if let Some(old_path) = old_path {
            // sanity check, should not occur but some callers (like an LSP) may
            // create bogus calls
            if old_path == path {
                return;
            }
            // if we are open in LSPs send did_close notification
            for language_server in doc.language_servers() {
                language_server.text_document_did_close(doc.identifier());
            }
        }
        // Sync and detach review anchors tied to the previous path so future
        // edits on the new path do not overwrite the old file's thread lines.
        self.sync_reviews_from_doc(doc_id);
        let doc = doc_mut!(self, &doc_id);
        doc.review_anchors.clear();
        // we need to clear the list of language servers here so that
        // refresh_doc_language/refresh_language_servers doesn't resend
        // text_document_did_close. Since we called `text_document_did_close`
        // we have fully unregistered this document from its LS
        doc.language_servers.clear();
        doc.set_path(Some(path));
        doc.detect_editor_config();
        self.refresh_doc_language(doc_id);
        self.seed_review_anchors(doc_id);
    }

    pub fn refresh_doc_language(&mut self, doc_id: DocumentId) {
        let loader = self.syn_loader.load();
        let doc = doc_mut!(self, &doc_id);
        doc.detect_language(&loader);
        doc.detect_editor_config();
        doc.detect_indent_and_line_ending();
        self.refresh_language_servers(doc_id);
        let doc = doc_mut!(self, &doc_id);
        let diagnostics = Editor::doc_diagnostics(&self.language_servers, &self.diagnostics, doc);
        doc.replace_diagnostics(diagnostics, &[], None);
        doc.reset_all_inlay_hints();
    }

    /// Launch a language server for a given document
    fn launch_language_servers(&mut self, doc_id: DocumentId) {
        if !self.config().lsp.enable {
            return;
        }
        // if doc doesn't have a URL it's a scratch buffer, ignore it
        let Some(doc) = self.documents.get_mut(&doc_id) else {
            return;
        };
        let Some(doc_url) = doc.url() else {
            return;
        };
        // A language server would get the decrypted text.
        if doc.is_encrypted() {
            return;
        }
        // Git revision snapshots use a cache-file URI so they don't collide
        // with the working-tree file; workspace discovery still uses the real path.
        let workspace_path = doc
            .git_revision
            .as_ref()
            .map(|revision| revision.path.clone())
            .or_else(|| doc.path().cloned());
        let (lang, path) = (doc.language.clone(), workspace_path);
        let config = doc.config.load();
        let root_dirs = &config.workspace_lsp_roots;

        // store only successfully started language servers
        let language_servers = lang.as_ref().map_or_else(HashMap::default, |language| {
            self.language_servers
                .get(language, path.as_ref(), root_dirs, config.lsp.snippets)
                .filter_map(|(lang, client)| match client {
                    Ok(client) => Some((lang, client)),
                    Err(err) => {
                        if let helix_lsp::Error::ExecutableNotFound(err) = err {
                            // Silence by default since some language servers might just not be installed
                            log::debug!(
                                "Language server not found for `{}` {} {}", language.scope, lang, err,
                            );
                        } else {
                            log::error!(
                                "Failed to initialize the language servers for `{}` - `{}` {{ {} }}",
                                language.scope,
                                lang,
                                err
                            );
                        }
                        None
                    }
                })
                .collect::<HashMap<_, _>>()
        });

        if language_servers.is_empty() && doc.language_servers.is_empty() {
            return;
        }

        let language_id = doc.language_id().map(ToOwned::to_owned).unwrap_or_default();

        // only spawn new language servers if the servers aren't the same
        let doc_language_servers_not_in_registry =
            doc.language_servers.iter().filter(|(name, doc_ls)| {
                language_servers
                    .get(*name)
                    .is_none_or(|ls| ls.id() != doc_ls.id())
            });

        for (_, language_server) in doc_language_servers_not_in_registry {
            language_server.text_document_did_close(doc.identifier());
        }

        let language_servers_not_in_doc = language_servers.iter().filter(|(name, ls)| {
            doc.language_servers
                .get(*name)
                .is_none_or(|doc_ls| ls.id() != doc_ls.id())
        });

        for (_, language_server) in language_servers_not_in_doc {
            // TODO: this now races with on_init code if the init happens too quickly
            language_server.text_document_did_open(
                doc_url.clone(),
                doc.version(),
                doc.text(),
                language_id.clone(),
            );
        }

        doc.language_servers = language_servers;
    }

    fn _refresh(&mut self) {
        let config = self.config();

        // Reset the inlay hints annotations *before* updating the views, that way we ensure they
        // will disappear during the `.sync_change(doc)` call below.
        //
        // We can't simply check this config when rendering because inlay hints are only parts of
        // the possible annotations, and others could still be active, so we need to selectively
        // drop the inlay hints.
        if !config.lsp.display_inlay_hints {
            for doc in self.documents_mut() {
                doc.reset_all_inlay_hints();
            }
        }

        self.refresh_diff_virtual_rows();

        for (view, _) in self.tree.views_mut() {
            let doc = doc_mut!(self, &view.doc);
            view.sync_changes(doc);
            view.gutters = config.gutters.clone();
            let offset = doc.view_offset(view.id);
            if view
                .review_row_at_visual_offset(doc, offset.vertical_offset)
                .is_none()
            {
                view.ensure_cursor_in_view(doc, config.scrolloff);
            }
        }
    }

    pub(crate) fn replace_document_in_view(&mut self, current_view: ViewId, doc_id: DocumentId) {
        // Every way of putting another buffer in a view comes through here, so
        // none can leave the view registered as a diff pane it no longer
        // shows. `switch` parks the diff first so it stays in the pair list;
        // the rest (closing a buffer, the debugger showing a frame) detach it.
        if self.leaves_diff(current_view, doc_id) {
            self.detach_diff_view(current_view);
        }
        let scrolloff = self.config().scrolloff;
        let view = self.tree.get_mut(current_view);

        view.doc = doc_id;
        let doc = doc_mut!(self, &doc_id);

        doc.ensure_view_init(view.id);
        view.sync_changes(doc);
        doc.mark_as_focused();

        view.ensure_cursor_in_view(doc, scrolloff);
    }

    pub fn switch(&mut self, id: DocumentId, action: Action) {
        use crate::tree::Layout;

        if !self.documents.contains_key(&id) {
            log::error!("cannot switch to document that does not exist (anymore)");
            return;
        }

        if !matches!(action, Action::Load) {
            self.enter_normal_mode();
        }

        let focust_lost = match action {
            Action::Replace => {
                let (view_id, remove_empty_scratch, leaving_diff, leaving_merge) = {
                    let (view, doc) = current_ref!(self);
                    let view_id = view.id;
                    let current_doc_id = doc.id;
                    // Pathless unmodified buffers are scratch — except virtual git
                    // revisions, which omit their path so they don't collide with
                    // the working-tree file, and the debug console transcript,
                    // which has no path and is never modified but is not empty.
                    let remove_empty_scratch = !doc.is_modified()
                        && doc.path().is_none()
                        && !doc.is_virtual_base
                        && !doc.is_transcript
                        && !self.diff_document_is_referenced(current_doc_id)
                        && id != current_doc_id
                        && !self
                            .tree
                            .traverse()
                            .any(|(_, v)| v.doc == current_doc_id && v.id != view_id);
                    let leaving_diff = self.leaves_diff(view_id, id);
                    let leaving_merge = self.leaves_merge(view_id, id);
                    (view_id, remove_empty_scratch, leaving_diff, leaving_merge)
                };

                let (view, doc) = current!(self);
                debug_assert_eq!(view.id, view_id);

                // Append any outstanding changes to history in the old document.
                doc.append_changes_to_history(view);

                if remove_empty_scratch {
                    // Copy `doc.id` into a variable before calling `self.documents.remove`, which requires a mutable
                    // borrow, invalidating direct access to `doc.id`.
                    let id = doc.id;
                    self.documents.remove(&id);

                    // Remove the scratch buffer from any jumplists
                    for (view, _) in self.tree.views_mut() {
                        view.remove_document(&id);
                    }
                } else {
                    let jump = (view.doc, doc.selection(view.id).clone());
                    view.jumps.push(jump);
                    // Set last accessed doc if it is a different document
                    if doc.id != id {
                        view.add_to_history(view.doc);
                        // Set last modified doc if modified and last modified doc is different
                        if std::mem::take(&mut doc.modified_since_accessed)
                            && view.last_modified_docs[0] != Some(view.doc)
                        {
                            view.last_modified_docs = [Some(view.doc), view.last_modified_docs[0]];
                        }
                    }
                }

                // Park the active diff pair so it stays in the session pair
                // list and collapse its partner pane symmetrically so the
                // target buffer opens full-width.
                if leaving_diff {
                    self.park_diff_view(view_id);
                }

                self.replace_document_in_view(view_id, id);

                if leaving_merge {
                    self.close_merge_session_leaving_view(view_id, &[id]);
                }

                dispatch(DocumentFocusLost {
                    editor: self,
                    doc: id,
                });
                return;
            }
            Action::Load => {
                let view_id = view!(self).id;
                let doc = doc_mut!(self, &id);
                doc.ensure_view_init(view_id);
                doc.mark_as_focused();
                return;
            }
            Action::HorizontalSplit | Action::VerticalSplit => {
                let focus_lost = self.tree.try_get(self.tree.focus).map(|view| view.doc);
                // copy the current view, unless there is no view yet
                let view = self
                    .tree
                    .try_get(self.tree.focus)
                    .filter(|v| id == v.doc) // Different Document
                    .cloned()
                    .unwrap_or_else(|| View::new(id, self.config().gutters.clone()));
                let view_id = self.tree.split(
                    view,
                    match action {
                        Action::HorizontalSplit => Layout::Horizontal,
                        Action::VerticalSplit => Layout::Vertical,
                        _ => unreachable!(),
                    },
                );
                // initialize selection for view
                let doc = doc_mut!(self, &id);
                doc.ensure_view_init(view_id);
                doc.mark_as_focused();
                focus_lost
            }
        };

        self._refresh();
        if let Some(focus_lost) = focust_lost {
            dispatch(DocumentFocusLost {
                editor: self,
                doc: focus_lost,
            });
        }
    }

    /// Generate an id for a new document and register it.
    pub(crate) fn new_document(&mut self, mut doc: Document) -> DocumentId {
        let id = self.next_document_id;
        // Safety: adding 1 from 1 is fine, probably impossible to reach usize max
        self.next_document_id =
            DocumentId(unsafe { NonZeroUsize::new_unchecked(self.next_document_id.0.get() + 1) });
        doc.id = id;
        self.documents.insert(id, doc);

        let (save_sender, save_receiver) = tokio::sync::mpsc::unbounded_channel();
        self.saves.insert(id, save_sender);

        let stream = UnboundedReceiverStream::new(save_receiver).flatten();
        self.save_queue.push(stream);

        id
    }

    fn new_file_from_document(&mut self, action: Action, doc: Document) -> DocumentId {
        let id = self.new_document(doc);
        self.switch(id, action);
        id
    }

    pub fn new_file(&mut self, action: Action) -> DocumentId {
        self.new_file_from_document(
            action,
            Document::default(self.config.clone(), self.syn_loader.clone()),
        )
    }

    pub fn new_file_from_stdin(&mut self, action: Action) -> Result<DocumentId, Error> {
        let (stdin, encoding, has_bom) = crate::document::read_to_string(&mut stdin(), None)?;
        let doc = Document::from(
            helix_core::Rope::default(),
            Some((encoding, has_bom)),
            self.config.clone(),
            self.syn_loader.clone(),
        );
        let doc_id = self.new_file_from_document(action, doc);
        let doc = doc_mut!(self, &doc_id);
        let view = view_mut!(self);
        doc.ensure_view_init(view.id);
        let transaction =
            helix_core::Transaction::insert(doc.text(), doc.selection(view.id), stdin.into())
                .with_selection(Selection::point(0));
        doc.apply(&transaction, view.id);
        doc.append_changes_to_history(view);
        Ok(doc_id)
    }

    /// Points `registers.source` at the focused document when it is encrypted,
    /// so that whatever is copied out of it is cleared when it closes. Called
    /// before every event and command.
    pub fn sync_register_source(&mut self) {
        self.registers.source = self
            .tree
            .try_get(self.tree.focus)
            .and_then(|view| self.documents.get(&view.doc))
            .filter(|doc| doc.is_encrypted())
            .map(|doc| doc.id());
    }

    /// Clears what open encrypted files left in the clipboard, and the
    /// remembered passphrases. Called when the editor exits; the clipboard
    /// outlives it.
    pub fn wipe_pgp_on_exit(&mut self) {
        let encrypted: Vec<DocumentId> = self
            .documents
            .values()
            .filter(|doc| doc.is_encrypted())
            .map(|doc| doc.id())
            .collect();
        for doc_id in encrypted {
            self.registers.wipe_from(doc_id);
        }
        self.pgp_passphrases.forget();
    }

    pub fn document_id_by_path(&self, path: &Path) -> Option<DocumentId> {
        self.document_by_path(path).map(|doc| doc.id)
    }

    // ??? possible use for integration tests
    pub fn open(&mut self, path: &Path, action: Action) -> Result<DocumentId, DocumentOpenError> {
        let path = helix_stdx::path::canonicalize(path);
        let id = self.document_id_by_path(&path);

        let id = if let Some(id) = id {
            id
        } else {
            let mut doc = Document::open(
                &path,
                None,
                true,
                self.config.clone(),
                self.syn_loader.clone(),
            )?;

            let diagnostics =
                Editor::doc_diagnostics(&self.language_servers, &self.diagnostics, &doc);
            doc.replace_diagnostics(diagnostics, &[], None);

            if !doc.is_encrypted() {
                if let Some(diff_base) = self.diff_providers.get_diff_base(&path) {
                    doc.set_diff_base(diff_base);
                }
                doc.set_version_control_head(self.diff_providers.get_current_head_name(&path));
            }

            let id = self.new_document(doc);
            self.launch_language_servers(id);

            helix_event::dispatch(DocumentDidOpen {
                editor: self,
                doc: id,
            });

            id
        };

        self.switch(id, action);

        Ok(id)
    }

    pub fn close(&mut self, id: ViewId) {
        if !self.tree.contains(id) {
            return;
        }
        let views_before = self.tree.views().count();
        let mut closed_session = false;
        // Clean up any diff/merge session that owns this view.
        if self.diff.views.contains_key(&id) {
            closed_session |= self.close_diff_view(id);
        }
        if self.diff.merge_views.contains_key(&id) {
            closed_session |= self.close_merge_view(id);
        }
        // Session teardown may already have removed this view (e.g. closing the
        // virtual base/OURS/THEIRS pane closes the document, which closes the view).
        if !self.tree.contains(id) {
            self._refresh();
            return;
        }
        // Closing one pane of a split diff or merge closes its partner panes
        // too. When that leaves only this view, keep it rather than empty the
        // tree: that would quit, and `:q` or `C-w q` only check for unsaved
        // buffers when a single view is open to begin with.
        if closed_session && views_before > 1 && self.tree.views().count() == 1 {
            self._refresh();
            return;
        }
        // Remove selections for the closed view on all documents.
        for doc in self.documents_mut() {
            doc.remove_view(id);
        }
        self.tree.remove(id);
        self._refresh();
    }

    pub fn close_document(&mut self, doc_id: DocumentId, force: bool) -> Result<(), CloseError> {
        let doc = match self.documents.get(&doc_id) {
            Some(doc) => doc,
            None => return Err(CloseError::DoesNotExist),
        };
        if !force && doc.is_modified() {
            return Err(CloseError::BufferModified(doc.display_name().into_owned()));
        }

        // This will also disallow any follow-up writes
        self.saves.remove(&doc_id);

        // A diff whose buffer goes is over, whether a view shows that buffer
        // or not (the base of a single-pane diff never is). Otherwise the view
        // the buffer falls back to below stays registered as a diff pane. The
        // teardown may close this same buffer; see below.
        let diff_views: Vec<ViewId> = self
            .diff
            .views
            .iter()
            .filter(|(_, state)| state.base_doc_id == doc_id || state.working_doc_id == doc_id)
            .map(|(&view_id, _)| view_id)
            .collect();
        for view_id in diff_views {
            self.close_diff_view(view_id);
        }
        // Any parked buffer-diff pair referencing this closed document can no
        // longer be restored.
        self.diff.pairs.retain(|pair| {
            !(pair.state.source == crate::diff_view::DiffViewSource::Buffers
                && pair.contains_doc(doc_id))
        });

        // Tear down merges before deciding whether to close or replace their
        // views. `close` deliberately keeps a merge's last view alive; doing
        // that after this decision would leave it pointing at the removed
        // result document when it has no previous buffer.
        let merge_views: Vec<ViewId> = self
            .diff
            .merge_views
            .iter()
            .filter(|(_, state)| {
                state.result_doc_id == doc_id
                    || state.ours_doc_id == doc_id
                    || state.theirs_doc_id == doc_id
                    || state.base_doc_id == Some(doc_id)
            })
            .map(|(&view_id, _)| view_id)
            .collect();
        for view_id in merge_views {
            self.close_merge_view(view_id);
        }

        enum Action {
            Close(ViewId),
            ReplaceDoc(ViewId, DocumentId),
        }

        let actions: Vec<Action> = self
            .tree
            .views_mut()
            .filter_map(|(view, _focus)| {
                view.remove_document(&doc_id);

                if view.doc == doc_id {
                    // something was previously open in the view, switch to previous doc
                    if let Some(prev_doc) = view.docs_access_history.pop() {
                        Some(Action::ReplaceDoc(view.id, prev_doc))
                    } else {
                        // only the document that is being closed was in the view, close it
                        Some(Action::Close(view.id))
                    }
                } else {
                    None
                }
            })
            .collect();

        for action in actions {
            match action {
                Action::Close(view_id) => {
                    self.close(view_id);
                }
                Action::ReplaceDoc(view_id, doc_id) => {
                    if self.tree.contains(view_id) {
                        self.replace_document_in_view(view_id, doc_id);
                    }
                }
            }
        }

        // Anchors die with the document; write remapped/orphaned lines back
        // first so a later save or reopen does not reseed at the old place.
        // An inner close may already have removed this document; that close
        // synced before removing it, and a second sync is a no-op.
        self.sync_reviews_from_doc(doc_id);

        // Closing a view can tear down the diff/merge session it belonged to,
        // and that teardown closes this same document (`:bc` in a merge
        // OURS/THEIRS pane or a range-diff pane). The inner close already did
        // the rest of the work below.
        let Some(doc) = self.documents.remove(&doc_id) else {
            return Ok(());
        };
        // Its text goes with it; the zero-on-free allocator wipes the copies.
        // Clear what it left in registers and the clipboard too.
        if doc.is_encrypted() {
            self.registers.wipe_from(doc_id);
            self.sync_register_source();
        }
        if doc.is_virtual_base {
            if let Some(path) = doc.path() {
                let _ = std::fs::remove_file(path);
                if let Some(parent) = path.parent() {
                    let _ = std::fs::remove_dir(parent);
                }
            }
        }

        // If the document we removed was visible in all views, we will have no more views. We don't
        // want to close the editor just for a simple buffer close, so we need to create a new view
        // containing either an existing document, or a brand new document.
        if self.tree.views().next().is_none() {
            let doc_id = self
                .documents
                .iter()
                .map(|(&doc_id, _)| doc_id)
                .next()
                .unwrap_or_else(|| {
                    self.new_document(Document::default(
                        self.config.clone(),
                        self.syn_loader.clone(),
                    ))
                });
            let view = View::new(doc_id, self.config().gutters.clone());
            let view_id = self.tree.insert(view);
            let doc = doc_mut!(self, &doc_id);
            doc.ensure_view_init(view_id);
            doc.mark_as_focused();
        }

        self._refresh();

        helix_event::dispatch(DocumentDidClose { editor: self, doc });

        Ok(())
    }

    pub fn save<P: Into<PathBuf>>(
        &mut self,
        doc_id: DocumentId,
        path: Option<P>,
        force: bool,
    ) -> anyhow::Result<()> {
        // convert a channel of futures to pipe into main queue one by one
        // via stream.then() ? then push into main future

        let path = path.map(|path| path.into());
        let doc = doc_mut!(self, &doc_id);
        let doc_save_future = doc.save(path, force)?;

        // When a file is written to, notify the file event handler.
        // Note: This can be removed once proper file watching is implemented.
        let handler = self.language_servers.file_event_handler.clone();
        let future = async move {
            let res = doc_save_future.await;
            if let Ok(event) = &res {
                handler.file_changed(event.path.clone());
            }
            res
        };

        use futures_util::stream;

        self.saves
            .get(&doc_id)
            .ok_or_else(|| anyhow::format_err!("saves are closed for this document!"))?
            .send(stream::once(Box::pin(future)))
            .map_err(|err| anyhow!("failed to send save event: {}", err))?;

        self.write_count += 1;

        Ok(())
    }

    pub fn resize(&mut self, area: Rect) {
        if self.tree.resize(area) {
            self._refresh();
        };
    }

    pub fn focus(&mut self, view_id: ViewId) {
        if self.tree.focus == view_id {
            return;
        }

        // The other pane's cursor may still be where it was before several
        // pages of synchronized scrolling. Map the active cursor before
        // ensuring visibility, or focusing it scrolls both panes backwards.
        if let Some(state) = self.diff.views.get(&self.tree.focus).cloned() {
            if state.sync_scroll && state.paired_view(self.tree.focus) == Some(view_id) {
                let source_id = self.tree.get(self.tree.focus).doc;
                let target_id = self.tree.get(view_id).doc;
                let source = &self.documents[&source_id];
                let cursor = source
                    .selection(self.tree.focus)
                    .primary()
                    .cursor(source.text().slice(..));
                if let Some(pos) = self.map_position_between_documents(
                    self.tree.focus,
                    source_id,
                    target_id,
                    cursor,
                ) {
                    self.documents
                        .get_mut(&target_id)
                        .unwrap()
                        .set_selection(view_id, Selection::point(pos));
                }
            }
        }

        // Reset mode to normal and ensure any pending changes are committed in the old document.
        self.enter_normal_mode();
        let (view, doc) = current!(self);
        doc.append_changes_to_history(view);
        self.ensure_cursor_in_view(view_id);
        // Update jumplist selections with new document changes.
        for (view, _focused) in self.tree.views_mut() {
            let doc = doc_mut!(self, &view.doc);
            view.sync_changes(doc);
        }

        let prev_id = std::mem::replace(&mut self.tree.focus, view_id);
        doc_mut!(self).mark_as_focused();

        let focus_lost = self.tree.get(prev_id).doc;
        dispatch(DocumentFocusLost {
            editor: self,
            doc: focus_lost,
        });
    }

    pub fn focus_next(&mut self) {
        self.focus(self.tree.next());
    }

    pub fn focus_prev(&mut self) {
        self.focus(self.tree.prev());
    }

    pub fn focus_direction(&mut self, direction: tree::Direction) {
        let current_view = self.tree.focus;
        if let Some(id) = self.tree.find_split_in_direction(current_view, direction) {
            self.focus(id)
        }
    }

    pub fn swap_split_in_direction(&mut self, direction: tree::Direction) {
        self.tree.swap_split_in_direction(direction);
    }

    pub fn transpose_view(&mut self) {
        self.tree.transpose();
    }

    pub fn should_close(&self) -> bool {
        self.tree.is_empty()
    }

    pub fn ensure_cursor_in_view(&mut self, id: ViewId) {
        let config = self.config();
        let view = self.tree.get(id);
        let doc = doc_mut!(self, &view.doc);
        let offset = doc.view_offset(id);
        if view
            .review_row_at_visual_offset(doc, offset.vertical_offset)
            .is_none()
        {
            view.ensure_cursor_in_view(doc, config.scrolloff);
        }
        self.sync_scroll_to_linked_views(id);
    }

    #[inline]
    pub fn document(&self, id: DocumentId) -> Option<&Document> {
        self.documents.get(&id)
    }

    #[inline]
    pub fn document_mut(&mut self, id: DocumentId) -> Option<&mut Document> {
        self.documents.get_mut(&id)
    }

    #[inline]
    pub fn documents(&self) -> impl Iterator<Item = &Document> {
        self.documents.values()
    }

    #[inline]
    pub fn documents_mut(&mut self) -> impl Iterator<Item = &mut Document> {
        self.documents.values_mut()
    }

    pub fn document_by_path<P: AsRef<Path>>(&self, path: P) -> Option<&Document> {
        self.documents()
            .find(|doc| doc.path().map(|p| p == path.as_ref()).unwrap_or(false))
    }

    pub fn document_by_path_mut<P: AsRef<Path>>(&mut self, path: P) -> Option<&mut Document> {
        self.documents_mut()
            .find(|doc| doc.path().map(|p| p == path.as_ref()).unwrap_or(false))
    }

    /// Returns all supported diagnostics for the document
    pub fn doc_diagnostics<'a>(
        language_servers: &'a helix_lsp::Registry,
        diagnostics: &'a Diagnostics,
        document: &Document,
    ) -> impl Iterator<Item = helix_core::Diagnostic> + 'a {
        Editor::doc_diagnostics_with_filter(language_servers, diagnostics, document, |_, _| true)
    }

    /// Returns all supported diagnostics for the document
    /// filtered by `filter` which is invocated with the raw `lsp::Diagnostic` and the language server id it came from
    pub fn doc_diagnostics_with_filter<'a>(
        language_servers: &'a helix_lsp::Registry,
        diagnostics: &'a Diagnostics,
        document: &Document,
        filter: impl Fn(&lsp::Diagnostic, &DiagnosticProvider) -> bool + 'a,
    ) -> impl Iterator<Item = helix_core::Diagnostic> + 'a {
        let text = document.text().clone();
        let language_config = document.language.clone();
        document
            .uri()
            .and_then(|uri| diagnostics.get(&uri))
            .map(|diags| {
                diags.iter().filter_map(move |(diagnostic, provider)| {
                    let server_id = provider.language_server_id()?;
                    let ls = language_servers.get_by_id(server_id)?;
                    language_config
                        .as_ref()
                        .and_then(|c| {
                            c.language_servers.iter().find(|features| {
                                features.name == ls.name()
                                    && features.has_feature(LanguageServerFeature::Diagnostics)
                            })
                        })
                        .and_then(|_| {
                            if filter(diagnostic, provider) {
                                Document::lsp_diagnostic_to_diagnostic(
                                    &text,
                                    language_config.as_deref(),
                                    diagnostic,
                                    provider.clone(),
                                    ls.offset_encoding(),
                                )
                            } else {
                                None
                            }
                        })
                })
            })
            .into_iter()
            .flatten()
    }

    /// Gets the primary cursor position in screen coordinates,
    /// or `None` if the primary cursor is not visible on screen.
    pub fn cursor(&self) -> (Option<Position>, CursorKind) {
        let config = self.config();
        let (view, doc) = current_ref!(self);
        if let Some(mut pos) = self.cursor_cache.get(view, doc) {
            let inner = view.inner_area(doc);
            pos.col += inner.x as usize;
            pos.row += inner.y as usize;
            let cursorkind = config.cursor_shape.from_mode(self.mode);
            (Some(pos), cursorkind)
        } else {
            (None, CursorKind::default())
        }
    }

    /// Closes language servers with timeout. The default timeout is 10000 ms, use
    /// `timeout` parameter to override this.
    pub async fn close_language_servers(
        &self,
        timeout: Option<u64>,
    ) -> Result<(), tokio::time::error::Elapsed> {
        // Remove all language servers from the file event handler.
        // Note: this is non-blocking.
        for client in self.language_servers.iter_clients() {
            self.language_servers
                .file_event_handler
                .remove_client(client.id());
        }

        tokio::time::timeout(
            Duration::from_millis(timeout.unwrap_or(3000)),
            future::join_all(
                self.language_servers
                    .iter_clients()
                    .map(|client| client.force_shutdown()),
            ),
        )
        .await
        .map(|_| ())
    }

    pub async fn wait_event(&mut self) -> EditorEvent {
        // the loop only runs once or twice and would be better implemented with a recursion + const generic
        // however due to limitations with async functions that can not be implemented right now
        loop {
            tokio::select! {
                biased;

                Some(event) = self.save_queue.next() => {
                    self.write_count -= 1;
                    return EditorEvent::DocumentSaved(event)
                }
                Some(config_event) = self.config_events.1.recv() => {
                    return EditorEvent::ConfigEvent(config_event)
                }
                Some(message) = self.language_servers.incoming.next() => {
                    return EditorEvent::LanguageServerMessage(message)
                }
                Some(event) = self.debug_adapters.incoming.next() => {
                    return EditorEvent::DebuggerEvent(event)
                }

                _ = helix_event::redraw_requested() => {
                    if  !self.needs_redraw{
                        self.needs_redraw = true;
                        let timeout = Instant::now() + Duration::from_millis(33);
                        if timeout < self.idle_timer.deadline() && timeout < self.redraw_timer.deadline(){
                            self.redraw_timer.as_mut().reset(timeout)
                        }
                    }
                }

                _ = &mut self.redraw_timer  => {
                    self.redraw_timer.as_mut().reset(Instant::now() + Duration::from_secs(86400 * 365 * 30));
                    return EditorEvent::Redraw
                }
                _ = &mut self.idle_timer  => {
                    return EditorEvent::IdleTimer
                }
            }
        }
    }

    pub async fn flush_writes(&mut self) -> anyhow::Result<()> {
        while self.write_count > 0 {
            if let Some(save_event) = self.save_queue.next().await {
                self.write_count -= 1;

                let save_event = match save_event {
                    Ok(event) => event,
                    Err(err) => {
                        self.set_error(err.to_string());
                        bail!(err);
                    }
                };

                let doc = doc_mut!(self, &save_event.doc_id);
                doc.set_last_saved_revision(save_event.revision, save_event.save_time);
            }
        }

        Ok(())
    }

    /// Switches the editor into normal mode.
    pub fn enter_normal_mode(&mut self) {
        use helix_core::graphemes;

        if self.mode == Mode::Normal {
            return;
        }

        let was_select = self.mode == Mode::Select;
        self.mode = Mode::Normal;
        let (view, doc) = current!(self);

        if was_select {
            doc.save_previous_selection(view.id);
        }

        try_restore_indent(doc, view);

        // if leaving append mode, move cursor back by 1
        if doc.restore_cursor {
            let text = doc.text().slice(..);
            let selection = doc.selection(view.id).clone().transform(|range| {
                let mut head = range.to();
                if range.head > range.anchor {
                    head = graphemes::prev_grapheme_boundary(text, head);
                }

                Range::new(range.from(), head)
            });

            doc.set_selection(view.id, selection);
            doc.restore_cursor = false;
        }
    }

    pub fn current_stack_frame(&self) -> Option<&dap::StackFrame> {
        self.debug_adapters.current_stack_frame()
    }

    /// The line (0-based) execution is stopped on in the current frame, when `doc`
    /// is that frame's file.
    pub fn dap_frame_line(&self, doc: &Document) -> Option<usize> {
        let frame = self.current_stack_frame()?;
        let path = frame.source.as_ref()?.path.as_ref()?;
        // Documents are kept by canonical path; the adapter's may not be one.
        let in_doc = doc
            .path()
            .is_some_and(|doc_path| helix_stdx::path::canonicalize(path) == *doc_path);
        in_doc.then(|| frame.line.saturating_sub(1))
    }

    /// The line `peek_file_line` showed in `view`, while its cursor is still on it.
    pub fn peeked_line(&self, view: &View, doc: &Document) -> Option<usize> {
        let (view_id, doc_id, line) = self.peek?;
        if view_id != view.id || doc_id != doc.id() {
            return None;
        }
        let text = doc.text().slice(..);
        let cursor_line = doc.selection(view.id).primary().cursor_line(text);
        (cursor_line == line).then_some(line)
    }

    /// Returns the id of a view that this doc contains a selection for,
    /// making sure it is synced with the current changes
    /// if possible or there are no selections returns current_view
    /// otherwise uses an arbitrary view
    pub fn get_synced_view_id(&mut self, id: DocumentId) -> ViewId {
        let current_view = view_mut!(self);
        let doc = self.documents.get_mut(&id).unwrap();
        if doc.selections().contains_key(&current_view.id) {
            // only need to sync current view if this is not the current doc
            if current_view.doc != id {
                current_view.sync_changes(doc);
            }
            current_view.id
        } else if let Some(view_id) = doc.selections().keys().next() {
            let view_id = *view_id;
            let view = self.tree.get_mut(view_id);
            view.sync_changes(doc);
            view_id
        } else {
            doc.ensure_view_init(current_view.id);
            current_view.id
        }
    }

    pub fn set_cwd(&mut self, path: &Path) -> std::io::Result<()> {
        self.last_cwd = helix_stdx::env::set_current_working_dir(path)?;
        self.clear_doc_relative_paths();
        Ok(())
    }

    pub fn get_last_cwd(&mut self) -> Option<&Path> {
        self.last_cwd.as_deref()
    }

    // -------------------------------------------------------------------------
    // Hunk-aware scroll mapping and cross-pane sync
    // -------------------------------------------------------------------------

    fn map_line_before_to_after_with_hunk(
        source_line: usize,
        diff_handle: &helix_vcs::DiffHandle,
    ) -> (usize, Option<(usize, usize)>) {
        let diff = diff_handle.load();
        let source_line = source_line as i64;
        let mut cumulative_delta: i64 = 0;

        for hunk_idx in 0..diff.len() {
            let hunk = diff.nth_hunk(hunk_idx);
            let source_start = hunk.before.start as i64;
            let source_end = hunk.before.end as i64;
            let target_start = hunk.after.start as i64;
            let target_end = hunk.after.end as i64;
            let source_len = source_end.saturating_sub(source_start);
            let target_len = target_end.saturating_sub(target_start);

            if source_len == 0 && source_line == source_start {
                return (
                    target_start.saturating_add(target_len).max(0) as usize,
                    Some((source_start.max(0) as usize, target_start.max(0) as usize)),
                );
            }

            if source_line < source_start {
                return (
                    source_line.saturating_add(cumulative_delta).max(0) as usize,
                    None,
                );
            }

            if source_line < source_end {
                let offset_in_hunk = source_line.saturating_sub(source_start);
                let mapped_line = if target_len == 0 {
                    target_start
                } else {
                    target_start + offset_in_hunk.min(target_len - 1)
                };
                return (
                    mapped_line.max(0) as usize,
                    Some((source_start.max(0) as usize, target_start.max(0) as usize)),
                );
            }

            cumulative_delta += (target_end - target_start) - (source_end - source_start);
        }

        (
            source_line.saturating_add(cumulative_delta).max(0) as usize,
            None,
        )
    }

    fn map_line_before_to_after(source_line: usize, diff_handle: &helix_vcs::DiffHandle) -> usize {
        Self::map_line_before_to_after_with_hunk(source_line, diff_handle).0
    }

    fn map_view_offset_using_diff(
        source_doc: &Document,
        target_doc: &Document,
        source_offset: crate::view::ViewPosition,
        diff_handle: &helix_vcs::DiffHandle,
        source_is_after: bool,
    ) -> crate::view::ViewPosition {
        let source_anchor_line = source_doc.text().char_to_line(source_offset.anchor);

        let mapping_handle = if source_is_after {
            let mut inverted = diff_handle.clone();
            inverted.invert();
            inverted
        } else {
            diff_handle.clone()
        };

        // Handle top-of-file insertions/deletions where one side has leading
        // virtual spacer rows before line 0 so scrolling stays locked row-for-row.
        {
            let diff = mapping_handle.load();
            if diff.len() > 0 {
                let first = diff.nth_hunk(0);
                let src_start = first.before.start as usize;
                let src_end = first.before.end as usize;
                let dst_start = first.after.start as usize;
                let dst_end = first.after.end as usize;
                if src_start == 0 && dst_start == 0 {
                    if src_end > 0 && dst_end == 0 && target_doc.text().len_chars() > 0 {
                        if source_anchor_line < src_end {
                            return crate::view::ViewPosition {
                                anchor: 0,
                                vertical_offset: source_anchor_line
                                    .saturating_add(source_offset.vertical_offset),
                                horizontal_offset: source_offset.horizontal_offset,
                            };
                        } else if source_anchor_line == src_end {
                            return crate::view::ViewPosition {
                                anchor: 0,
                                vertical_offset: src_end
                                    .saturating_add(source_offset.vertical_offset),
                                horizontal_offset: source_offset.horizontal_offset,
                            };
                        }
                    } else if src_end == 0 && dst_end > 0 && source_doc.text().len_chars() > 0 {
                        if source_anchor_line == 0 {
                            if source_offset.vertical_offset < dst_end {
                                let target_line = source_offset
                                    .vertical_offset
                                    .min(target_doc.text().len_lines().saturating_sub(1));
                                return crate::view::ViewPosition {
                                    anchor: target_doc.text().line_to_char(target_line),
                                    vertical_offset: 0,
                                    horizontal_offset: source_offset.horizontal_offset,
                                };
                            } else {
                                let target_line = dst_end
                                    .min(target_doc.text().len_lines().saturating_sub(1));
                                return crate::view::ViewPosition {
                                    anchor: target_doc.text().line_to_char(target_line),
                                    vertical_offset: source_offset.vertical_offset - dst_end,
                                    horizontal_offset: source_offset.horizontal_offset,
                                };
                            }
                        }
                    }
                }
            }
        }

        let (mapped_line, hunk_starts) =
            Self::map_line_before_to_after_with_hunk(source_anchor_line, &mapping_handle);

        let target_line = if let Some((source_hunk_start, target_hunk_start)) = hunk_starts {
            let source_to_hunk = source_hunk_start as i64 - source_anchor_line as i64;
            (target_hunk_start as i64 - source_to_hunk).max(0) as usize
        } else {
            mapped_line
        }
        .min(target_doc.text().len_lines().saturating_sub(1));

        crate::view::ViewPosition {
            anchor: target_doc.text().line_to_char(target_line),
            vertical_offset: source_offset.vertical_offset,
            horizontal_offset: source_offset.horizontal_offset,
        }
    }

    fn map_view_offset_by_line(
        source_doc: &Document,
        target_doc: &Document,
        source_offset: crate::view::ViewPosition,
    ) -> crate::view::ViewPosition {
        let source_anchor_line = source_doc.text().char_to_line(source_offset.anchor);
        let target_line = source_anchor_line.min(target_doc.text().len_lines().saturating_sub(1));
        crate::view::ViewPosition {
            anchor: target_doc.text().line_to_char(target_line),
            vertical_offset: source_offset.vertical_offset,
            horizontal_offset: source_offset.horizontal_offset,
        }
    }

    pub fn map_line_between_documents(
        &self,
        source_view_id: ViewId,
        source_doc_id: DocumentId,
        target_doc_id: DocumentId,
        source_line: usize,
    ) -> usize {
        let Some(source_doc) = self.documents.get(&source_doc_id) else {
            return source_line;
        };
        let Some(target_doc) = self.documents.get(&target_doc_id) else {
            return source_line;
        };

        let mapped_line = if let Some(source_diff) = source_doc.diff_handle_for_view(source_view_id)
        {
            let mut inverted = source_diff.clone();
            inverted.invert();
            Self::map_line_before_to_after(source_line, &inverted)
        } else {
            source_line
        };

        mapped_line.min(target_doc.text().len_lines().saturating_sub(1))
    }

    pub fn sync_scroll_to_linked_views(&mut self, source_view_id: ViewId) {
        if let Some(state) = self.diff.merge_views.get(&source_view_id).cloned() {
            if !state.sync_scroll {
                return;
            }
            let sides = [
                Some((
                    state.ours_view_id,
                    state.ours_doc_id,
                    state.ours_diff.clone(),
                )),
                Some((
                    state.theirs_view_id,
                    state.theirs_doc_id,
                    state.theirs_diff.clone(),
                )),
                state
                    .base_view_id
                    .zip(state.base_doc_id)
                    .zip(state.base_diff.clone())
                    .map(|((view, doc), diff)| (view, doc, diff)),
            ];
            // BASE is a reference view. Reading it must not move the result
            // cursor away from the conflict selected for an accept command.
            if source_view_id != state.result_view_id && state.base_view_id != Some(source_view_id)
            {
                if let Some((side_view, side_doc, diff)) = sides
                    .iter()
                    .flatten()
                    .find(|(id, _, _)| *id == source_view_id)
                {
                    self.sync_merge_pair(
                        *side_view,
                        *side_doc,
                        state.result_view_id,
                        state.result_doc_id,
                        diff,
                        false,
                    );
                }
            }
            for (side_view, side_doc, diff) in sides.into_iter().flatten() {
                if side_view != source_view_id {
                    self.sync_merge_pair(
                        state.result_view_id,
                        state.result_doc_id,
                        side_view,
                        side_doc,
                        &diff,
                        true,
                    );
                }
            }
            return;
        }
        let Some(diff_state) = self.diff.views.get(&source_view_id).cloned() else {
            return;
        };
        if !diff_state.sync_scroll || !diff_state.is_split() {
            return;
        }

        let (target_view_id, target_doc_id, source_doc_id) =
            if source_view_id == diff_state.base_view_id {
                (
                    diff_state.working_view_id,
                    diff_state.working_doc_id,
                    diff_state.base_doc_id,
                )
            } else {
                (
                    diff_state.base_view_id,
                    diff_state.base_doc_id,
                    diff_state.working_doc_id,
                )
            };

        if !self.tree.contains(source_view_id) || !self.tree.contains(target_view_id) {
            return;
        }

        let Some(mut source_offset) =
            self.normalize_comparison_offset(source_view_id, source_doc_id)
        else {
            return;
        };

        let mapped_offset = {
            let Some(source_doc) = self.documents.get(&source_doc_id) else {
                return;
            };
            // A reply row in this pane is not a code row in its partner.
            // Keep the other pane at the corresponding code anchor while a
            // long comment scrolls through this one.
            if self
                .tree
                .get(source_view_id)
                .review_row_at_visual_offset(source_doc, source_offset.vertical_offset)
                .is_some()
            {
                source_offset.vertical_offset = 0;
            }
            let Some(target_doc) = self.documents.get(&target_doc_id) else {
                return;
            };

            if let Some(source_diff) = source_doc.diff_handle_for_view(source_view_id) {
                Self::map_view_offset_using_diff(
                    source_doc,
                    target_doc,
                    source_offset,
                    source_diff,
                    true,
                )
            } else if let Some(target_diff) = target_doc.diff_handle_for_view(target_view_id) {
                Self::map_view_offset_using_diff(
                    source_doc,
                    target_doc,
                    source_offset,
                    target_diff,
                    false,
                )
            } else {
                Self::map_view_offset_by_line(source_doc, target_doc, source_offset)
            }
        };

        if let Some(target_doc) = self.documents.get_mut(&target_doc_id) {
            target_doc.set_view_offset(target_view_id, mapped_offset);
        }
    }

    fn sync_merge_pair(
        &mut self,
        source_view: ViewId,
        source_doc: DocumentId,
        target_view: ViewId,
        target_doc: DocumentId,
        diff: &helix_vcs::DiffHandle,
        source_is_after: bool,
    ) {
        let Some(offset) = self.normalize_comparison_offset(source_view, source_doc) else {
            return;
        };
        let source = &self.documents[&source_doc];
        let target = &self.documents[&target_doc];
        let mapped =
            Self::map_view_offset_using_diff(source, target, offset, diff, source_is_after);
        let line = source
            .selection(source_view)
            .primary()
            .cursor_line(source.text().slice(..));
        let mut mapping = diff.clone();
        if source_is_after {
            mapping.invert();
        }
        let target_line = Self::map_line_before_to_after(line, &mapping)
            .min(target.text().len_lines().saturating_sub(1));
        let pos = target.text().line_to_char(target_line);
        let target = self.documents.get_mut(&target_doc).unwrap();
        target.set_selection(target_view, Selection::point(pos));
        target.set_view_offset(target_view, mapped);
    }

    fn normalize_comparison_offset(
        &mut self,
        view_id: ViewId,
        doc_id: DocumentId,
    ) -> Option<crate::view::ViewPosition> {
        let doc = self.documents.get(&doc_id)?;
        let view = self.tree.try_get(view_id)?;
        let mut offset = doc.get_view_offset(view_id)?;
        let format = doc.text_format(view.inner_width(doc), None);
        let annotations = view.text_annotations(doc, None);
        // A goto can leave anchor at line 1 with a large vertical offset.
        // Map the actual viewport line, including its wrapped-row offset.
        let (anchor, extra) = helix_core::view_offset_at_visual_offset(
            doc.text().slice(..),
            offset.anchor,
            offset.vertical_offset as isize,
            &format,
            &annotations,
            true,
        );
        if anchor == 0 {
            offset.anchor = 0;
            offset.vertical_offset = extra;
        } else {
            let (position, block_start) = helix_core::visual_offset_from_block(
                doc.text().slice(..),
                anchor,
                anchor,
                &format,
                &annotations,
            );
            offset.anchor = block_start;
            offset.vertical_offset = position.row.saturating_add(extra);
        }
        drop(annotations);
        self.documents
            .get_mut(&doc_id)?
            .set_view_offset(view_id, offset);
        Some(offset)
    }

    // -------------------------------------------------------------------------
    // Split diff view
    // -------------------------------------------------------------------------

    fn get_diff_content_or_empty(path: &Path, git_ref: &str) -> Result<(Vec<u8>, bool), Error> {
        #[cfg(feature = "git")]
        match helix_vcs::git::get_diff_base_from_ref(path, git_ref) {
            Ok(content) => Ok((content, true)),
            Err(err) => {
                let is_missing = err
                    .chain()
                    .any(|e| e.is::<helix_vcs::git::FileNotFoundInRevision>());
                if is_missing {
                    Ok((Vec::new(), false))
                } else {
                    Err(err.into())
                }
            }
        }
        #[cfg(not(feature = "git"))]
        {
            let _ = (path, git_ref);
            anyhow::bail!("git support not compiled in");
        }
    }

    fn non_virtual_document_id_by_path(&self, path: &Path) -> Option<DocumentId> {
        self.documents.iter().find_map(|(id, doc)| {
            (!doc.is_virtual_base && doc.path().is_some_and(|p| p == path)).then_some(*id)
        })
    }

    /// The snapshots of `path` taken at `git_ref`, and whether each was read
    /// from `commit`, the commit `git_ref` names now.
    fn virtual_documents_by_revision(
        &self,
        path: &Path,
        git_ref: &str,
        commit: Option<&str>,
    ) -> Vec<(DocumentId, bool)> {
        self.documents
            .iter()
            .filter_map(|(id, doc)| {
                let revision = doc.git_revision.as_ref()?;
                (revision.path == path && revision.git_ref == git_ref)
                    .then(|| (*id, revision.commit.as_deref() == commit))
            })
            .collect()
    }

    fn get_or_create_git_revision_doc(
        &mut self,
        path: &Path,
        git_ref: &str,
    ) -> Result<DocumentId, Error> {
        let prepared = self.prepare_git_revision_doc(path, git_ref)?;
        Ok(self.commit_git_revision_doc(prepared, None))
    }

    /// Fetch and decode a snapshot without changing buffers, views, or suspended diffs.
    fn prepare_git_revision_doc(
        &self,
        path: &Path,
        git_ref: &str,
    ) -> Result<PreparedGitRevision, Error> {
        // `HEAD` or a branch may have moved on since a snapshot of it was read.
        // Only one of the commit it names now will do. The snapshot keeps the
        // commit it was read from, so one already open is never wrong as such.
        let commit = self.diff_providers.resolve_commit_id(path, git_ref);
        let snapshots = self.virtual_documents_by_revision(path, git_ref, commit.as_deref());
        if let Some(&(id, _)) = snapshots.iter().find(|(_, current)| *current) {
            return Ok(PreparedGitRevision::Existing(id));
        }
        // Read from the commit just resolved, so the text is that commit's even
        // if the ref moves again in between.
        let (content, exists_in_revision) =
            Self::get_diff_content_or_empty(path, commit.as_deref().unwrap_or(git_ref))
                .map_err(|e| anyhow::anyhow!("Failed to fetch '{}': {}", git_ref, e))?;
        let mut doc = Document::from_git_revision(
            content,
            path,
            git_ref,
            commit,
            self.config.clone(),
            self.syn_loader.clone(),
        )?;
        if let Some(revision) = doc.git_revision.as_mut() {
            revision.exists_in_revision = exists_in_revision;
        }
        Ok(PreparedGitRevision::New(Box::new(doc)))
    }

    fn commit_git_revision_doc(
        &mut self,
        prepared: PreparedGitRevision,
        keep_document: Option<DocumentId>,
    ) -> DocumentId {
        let doc = match prepared {
            PreparedGitRevision::Existing(id) => return id,
            PreparedGitRevision::New(doc) => doc,
        };
        let revision = doc.git_revision.as_ref().unwrap();
        let snapshots = self.virtual_documents_by_revision(
            &revision.path,
            &revision.git_ref,
            revision.commit.as_deref(),
        );
        // Both sides may have prepared the same snapshot before either was published.
        if let Some(&(id, _)) = snapshots.iter().find(|(_, current)| *current) {
            return id;
        }
        for (id, _) in snapshots {
            let in_use = self.tree.views().any(|(view, _)| view.doc == id)
                || self
                    .diff
                    .views
                    .values()
                    .any(|state| state.base_doc_id == id || state.working_doc_id == id);
            if !in_use && Some(id) != keep_document {
                let _ = self.close_document(id, true);
            }
        }
        self.insert_git_revision_document(*doc)
    }

    fn insert_git_revision_document(&mut self, doc: Document) -> DocumentId {
        let id = self.new_document(doc);
        self.launch_language_servers(id);
        helix_event::dispatch(DocumentDidOpen {
            editor: self,
            doc: id,
        });
        id
    }

    /// Whether `path` is an encrypted file, open or not. Diff and merge
    /// views refuse those: git only has the ciphertext, and a diff against
    /// another buffer would copy the plaintext into it.
    fn is_encrypted_path(&self, path: &Path) -> bool {
        if let Some(doc) = self.document_by_path(path) {
            return doc.is_encrypted();
        }
        crate::pgp::is_pgp_path(path)
            && std::fs::read(path)
                .is_ok_and(|bytes| crate::pgp::inspect(&bytes) != crate::pgp::Contents::Plain)
    }

    /// Share one differ worker between a minus-side (base) doc and a plus-side
    /// (working/target) doc. Edits to either side then update both gutters.
    #[cfg(feature = "git")]
    fn link_shared_diff_handles(&mut self, base_doc_id: DocumentId, working_doc_id: DocumentId) {
        let is_encrypted = |id| self.documents.get(&id).is_some_and(Document::is_encrypted);
        if is_encrypted(base_doc_id) || is_encrypted(working_doc_id) {
            return;
        }
        let base_text = self
            .documents
            .get(&base_doc_id)
            .map(|doc| doc.text().clone())
            .unwrap();
        let working_text = self
            .documents
            .get(&working_doc_id)
            .map(|doc| doc.text().clone())
            .unwrap();
        let working_handle = helix_vcs::DiffHandle::new(base_text, working_text);
        let mut base_handle = working_handle.clone();
        base_handle.invert();

        if let Some(doc) = self.documents.get_mut(&working_doc_id) {
            doc.linked_diff_doc = Some(base_doc_id);
            doc.char_diff_enabled = true;
            doc.char_diff_minus_side = false;
            doc.set_diff_handle(working_handle);
        }
        if let Some(doc) = self.documents.get_mut(&base_doc_id) {
            doc.linked_diff_doc = Some(working_doc_id);
            doc.char_diff_enabled = true;
            doc.char_diff_minus_side = true;
            doc.set_diff_handle(base_handle);
        }
    }

    fn register_diff_view(&mut self, mut state: crate::diff_view::DiffViewState) {
        use crate::diff_view::{DiffPair, DiffSide};

        let existing_idx = state
            .pair_id
            .and_then(|id| self.diff.pairs.iter().position(|pair| pair.id == id))
            .or_else(|| {
                self.diff
                    .pairs
                    .iter()
                    .position(|pair| pair.matches_state(&state))
            });

        let now = std::time::Instant::now();
        let mut replaced_state = None;
        let pair_id = if let Some(idx) = existing_idx {
            let mut pair = self.diff.pairs.remove(idx);
            let id = pair.id;
            replaced_state = Some(pair.state.clone());
            state.pair_id = Some(id);
            pair.state = state.clone();
            pair.split = state.is_split();
            pair.last_used = now;
            self.diff.pairs.insert(0, pair);
            id
        } else {
            let id = self.diff.alloc_pair_id();
            state.pair_id = Some(id);
            self.diff.pairs.insert(
                0,
                DiffPair {
                    id,
                    state: state.clone(),
                    split: state.is_split(),
                    active_side: DiffSide::Working,
                    base_cursor: None,
                    working_cursor: None,
                    last_used: now,
                },
            );
            self.evict_excess_diff_pairs();
            id
        };
        state.pair_id = Some(pair_id);

        let base = self.documents[&state.base_doc_id].text().clone();
        let working = self.documents[&state.working_doc_id].text().clone();
        let working_handle = helix_vcs::DiffHandle::new(base, working);
        let mut base_handle = working_handle.clone();
        base_handle.invert();
        self.documents
            .get_mut(&state.base_doc_id)
            .unwrap()
            .set_view_diff(state.base_view_id, base_handle);
        self.documents
            .get_mut(&state.working_doc_id)
            .unwrap()
            .set_view_diff(state.working_view_id, working_handle);
        let new_base_doc_id = state.base_doc_id;
        let new_working_doc_id = state.working_doc_id;
        self.diff.views.insert(state.base_view_id, state.clone());
        self.diff.views.insert(state.working_view_id, state);
        if let Some(old_state) = replaced_state {
            if old_state.base_doc_id != new_base_doc_id
                && old_state.close_base_doc_on_close
                && !self.diff_document_is_referenced(old_state.base_doc_id)
            {
                let _ = self.close_document(old_state.base_doc_id, true);
            }
            if old_state.working_doc_id != new_working_doc_id
                && old_state.close_working_doc_on_close
                && !self.diff_document_is_referenced(old_state.working_doc_id)
            {
                let _ = self.close_document(old_state.working_doc_id, true);
            }
        }
        self.refresh_diff_virtual_rows();
    }

    fn evict_excess_diff_pairs(&mut self) {
        use crate::diff_view::DiffPair;

        while self.diff.pairs.len() > DiffPair::LIMIT {
            let Some(evict_idx) = self.diff.pairs.iter().rposition(|pair| {
                !self
                    .diff
                    .views
                    .values()
                    .any(|state| state.pair_id == Some(pair.id))
            }) else {
                break;
            };
            let evicted = self.diff.pairs.remove(evict_idx);
            self.cleanup_closed_diff_pair_docs(&evicted.state);
        }
    }

    fn cleanup_closed_diff_pair_docs(&mut self, state: &crate::diff_view::DiffViewState) {
        if state.close_base_doc_on_close && !self.diff_document_is_referenced(state.base_doc_id) {
            let _ = self.close_document(state.base_doc_id, true);
        }
        if state.close_working_doc_on_close
            && !self.diff_document_is_referenced(state.working_doc_id)
        {
            let _ = self.close_document(state.working_doc_id, true);
        }
    }

    /// Keep cached split-diff virtual row plans up to date after session
    /// changes or resizes when no review comments require markdown layout.
    pub fn refresh_diff_virtual_rows(&self) {
        if !self.diff.reviews.is_empty() || self.diff.reviews.composing.is_some() {
            return;
        }
        for (view, _) in self.tree.views() {
            let Some(doc) = self.documents.get(&view.doc) else {
                continue;
            };
            let plan = view.virtual_row_plan(
                doc,
                &self.diff.views,
                &self.documents,
                &self.tree,
                &self.diff.reviews,
                None,
                None,
            );
            *view.virtual_rows.borrow_mut() =
                plan.map(|plan| crate::view::CachedVirtualRows {
                    doc_id: doc.id(),
                    plan,
                });
        }
    }

    fn inherit_comparison_history(&mut self, previous: &View) {
        let view = self.tree.get_mut(self.tree.focus);
        view.jumps = previous.jumps.clone();
        view.docs_access_history = previous
            .docs_access_history
            .iter()
            .copied()
            .filter(|id| self.documents.contains_key(id))
            .collect();
        view.last_modified_docs = previous.last_modified_docs;
        if previous.doc != view.doc && self.documents.contains_key(&previous.doc) {
            view.add_to_history(previous.doc);
        }
    }

    pub fn open_diff_view(
        &mut self,
        path: &Path,
        git_ref: &str,
        split_view_override: Option<bool>,
    ) -> Result<(), Error> {
        self.open_diff_view_with_paths(path, path, git_ref, split_view_override)
    }

    pub fn open_diff_view_with_paths(
        &mut self,
        base_path: &Path,
        working_path: &Path,
        git_ref: &str,
        split_view_override: Option<bool>,
    ) -> Result<(), Error> {
        use crate::diff_view::DiffViewState;

        let base_path = helix_stdx::path::canonicalize(base_path);
        let working_path = helix_stdx::path::canonicalize(working_path);
        if self.is_encrypted_path(&base_path) || self.is_encrypted_path(&working_path) {
            anyhow::bail!("Diff views aren't available for encrypted files");
        }

        if working_path.exists() {
            let mut file = fs::File::open(&working_path)?;
            let mut header = [0; 8192];
            let size = io::Read::read(&mut file, &mut header)?;
            anyhow::ensure!(
                content_inspector::inspect(&header[..size])
                    != content_inspector::ContentType::BINARY,
                "Binary file {}; text comparison is unavailable",
                working_path.display()
            );
        }

        let base_revision = self.prepare_git_revision_doc(&base_path, git_ref)?;
        // A file deleted from the working tree has nothing to open: `open`
        // would make a new, writable buffer at the path, and `:w` would bring
        // the file back. Show it as an empty read-only pane instead.
        let mut working_is_virtual = false;
        let working_doc_id = if let Some(id) = self.non_virtual_document_id_by_path(&working_path) {
            id
        } else if !working_path.exists() {
            working_is_virtual = true;
            let mut working_doc = Document::from_git_revision(
                Vec::new(),
                &working_path,
                "deleted",
                None,
                self.config.clone(),
                self.syn_loader.clone(),
            )?;
            // Git-revision documents get a cache path so LSP can open them.
            // A deleted working file has to stay pathless, or `:w` recreates it.
            working_doc.set_path(None);
            if let Some(revision) = working_doc.git_revision.as_mut() {
                revision.exists_in_revision = false;
            }
            self.new_document(working_doc)
        } else {
            self.open(&working_path, Action::Load)?
        };

        let base_doc_id = self.commit_git_revision_doc(base_revision, Some(working_doc_id));

        let focused_view = self.tree.focus;
        let previous_view = self.tree.get(focused_view).clone();
        if self.diff.merge_views.contains_key(&focused_view) {
            self.close_merge_session_leaving_view(focused_view, &[base_doc_id, working_doc_id]);
        }
        if self.diff.views.contains_key(&focused_view) {
            self.park_diff_view(focused_view);
        }

        let split_view_override = split_view_override.or(self.diff.split_view_override);
        let split_view = split_view_override.unwrap_or_else(|| self.config().diff.split_view);
        let opened_branch = self
            .diff_providers
            .get_current_head_name(&working_path)
            .map(|head| head.load_full().to_string());
        if split_view {
            self.switch(base_doc_id, Action::Replace);
            let base_view_id = self.tree.focus;
            self.switch(working_doc_id, Action::VerticalSplit);
            let working_view_id = self.tree.focus;
            let mut diff_state = DiffViewState::new(
                base_doc_id,
                working_doc_id,
                base_view_id,
                working_view_id,
                git_ref.to_string(),
            )
            .with_reopen(
                base_path.clone(),
                working_path.clone(),
                git_ref.to_string(),
                None,
            )
            .close_base_doc_on_close();
            diff_state.opened_branch = opened_branch;
            diff_state.close_working_doc_on_close = working_is_virtual;
            self.register_diff_view(diff_state);
        } else {
            self.switch(working_doc_id, Action::Replace);
            let working_view_id = self.tree.focus;
            let mut diff_state = DiffViewState::new(
                base_doc_id,
                working_doc_id,
                working_view_id,
                working_view_id,
                git_ref.to_string(),
            )
            .with_reopen(
                base_path.clone(),
                working_path.clone(),
                git_ref.to_string(),
                None,
            )
            .close_base_doc_on_close();
            diff_state.opened_branch = opened_branch;
            diff_state.close_working_doc_on_close = working_is_virtual;
            self.register_diff_view(diff_state);
        }

        if split_view {
            self.inherit_comparison_history(&previous_view);
        }

        Ok(())
    }

    /// The review thread currently taking keys in the focused pane.
    pub fn focused_review_thread(&self) -> Option<&crate::review::Thread> {
        if self.diff.reviews.hidden || self.mode != Mode::Normal {
            return None;
        }
        let thread = self.diff.reviews.get(self.diff.reviews.focused?)?;
        let view = self.tree.try_get(self.tree.focus)?;
        let doc = self.documents.get(&view.doc)?;
        let (file, rev) = view.review_identity(doc, &self.diff.views)?;
        let line = doc
            .selection(view.id)
            .primary()
            .cursor_line(doc.text().slice(..));
        (thread.file == file
            && thread.rev == rev
            && thread.line_in(&doc.review_anchors, doc.text()) == line)
            .then_some(thread)
    }

    /// The worktree review conversations are kept for: the one Helix was
    /// started in, or `None` outside any repository.
    ///
    /// Worked out once and then fixed, so a `:cd` does not move the
    /// conversation. Comments on files anywhere else still work; they last for
    /// the session (see [`Self::review_keeps`]), and the agent answers them
    /// from here too.
    pub fn review_project(&mut self) -> Option<PathBuf> {
        if self.diff.project.is_none() {
            let cwd = helix_stdx::env::current_working_dir();
            self.diff.project = Some(self.diff_providers.get_workdir(&cwd));
        }
        self.diff.project.clone().flatten()
    }

    /// Whether a comment on `rev` of `file` is kept in the conversation shown,
    /// and saved with it, rather than lasting for this session only.
    ///
    /// Only comments on the project's working tree are kept. Those on a commit
    /// are exploratory, a file outside the project has no branch of the
    /// project's to be kept on, and with no conversation shown -- HEAD
    /// detached, say -- there is nothing to keep them in.
    pub fn review_keeps(&self, file: &Path, rev: &crate::review::ReviewRev) -> bool {
        if *rev != crate::review::ReviewRev::Worktree {
            return false;
        }
        let Some(shown) = self.shown_review_conversation() else {
            return false;
        };
        // By repository rather than by prefix, so a nested repository inside
        // the project is not taken for part of it.
        match self.diff_providers.get_workdir(file) {
            Some(workdir) => workdir == shown.worktree,
            None => false,
        }
    }

    /// The conversation on screen: claimed, or only shown.
    pub fn shown_review_conversation(&self) -> Option<&crate::review::session::ReviewSession> {
        self.diff
            .session
            .as_ref()
            .or(self.diff.peeked.as_ref().map(|peeked| &peeked.session))
    }

    /// The review conversation, claimed for this editor, if one is shown.
    ///
    /// Claims the conversation already on screen, so a comment joins the
    /// threads it is shown beside. Outside any repository, or while HEAD is
    /// detached, none is shown and there is nothing to claim: comments made
    /// then last for the session. Moving to another branch's conversation is
    /// left to [`Self::follow_review_branch`], which runs where a checkout
    /// shows up rather than part-way through a command that may already hold
    /// thread ids.
    pub fn review_session(&mut self) -> Option<&crate::review::session::ReviewSession> {
        if self.diff.session.is_none() {
            let shown = self.diff.peeked.as_ref()?.session.clone();
            let base = shown.branch.clone().unwrap_or_else(|| shown.name.clone());
            let session = crate::review::session::ReviewSession {
                branch: shown.branch.clone(),
                ..crate::review::session::claim(&shown.worktree, &base)
            };
            if let Some(peeked) = self.diff.peeked.take() {
                // Another editor claimed the one on screen meanwhile. Its
                // threads are not ours.
                if peeked.session.uuid != session.uuid {
                    self.remove_review_threads(&peeked.threads);
                    self.load_reviews(&session);
                }
            }
            self.diff.session = Some(session);
        }
        self.diff.session.as_ref()
    }

    /// Show the checked-out branch's saved conversation as a document opens,
    /// without claiming it.
    ///
    /// Waiting for the first comment to claim a session, as loading used to,
    /// left a restarted editor showing no threads at all, and edits made in
    /// the meantime were not tracked, so the threads landed on the wrong lines
    /// once they did appear. Claiming here instead would take the name for an
    /// editor that may only be browsing, and push the one that comments to a
    /// `#2` conversation. So the threads are loaded now and saved only once a
    /// comment claims the session.
    ///
    /// The first document loads the conversation. A later one may have been
    /// opened after a checkout, and holds the new branch's text, so the
    /// conversation on screen is checked against the branch each time.
    pub fn peek_reviews(&mut self, _doc_id: DocumentId) {
        self.follow_review_branch();
    }

    /// Load a conversation and show it without claiming it. Returns how many
    /// threads it brought.
    fn peek_conversation(&mut self, worktree: &Path, branch: &str) -> usize {
        let session = crate::review::session::ReviewSession {
            branch: Some(branch.to_string()),
            ..crate::review::session::predict(worktree, branch)
        };
        let threads = self.load_reviews(&session);
        let count = threads.len();
        self.diff.peeked = Some(crate::diff_view::PeekedReviews { session, threads });
        count
    }

    /// Show the conversation of the branch checked out in the project, when the
    /// one on screen belongs to another branch, or there is none yet.
    ///
    /// Each branch keeps its own conversation, and one left on screen after a
    /// checkout shows its threads on the other branch's code. Helix does not
    /// watch the repository, so this runs wherever a checkout shows up: the
    /// terminal regaining focus, a file being opened, a buffer being reloaded,
    /// a comment being started. On a reload it has to run before the text
    /// changes. Reloading moves the open threads through the diff onto the new
    /// branch's code, and the old branch's conversation would then be saved
    /// with lines it never had.
    ///
    /// The conversation left is saved first. The new one is shown as it is
    /// when a file opens: loaded, and claimed by the first comment kept in it.
    /// While HEAD is detached none is shown, and comments last for the session.
    /// Temporary threads are not part of any conversation and stay put.
    ///
    /// Nothing moves while a comment is being typed: its box writes back to a
    /// thread by id, and that id would then name a thread of the other branch.
    /// Nor for a conversation named with `:review-session`.
    pub fn follow_review_branch(&mut self) {
        if self.diff.reviews.composing.is_some() {
            return;
        }
        let shown = self.shown_review_conversation().cloned();
        if shown.as_ref().is_some_and(|shown| shown.branch.is_none()) {
            return;
        }
        let Some(project) = self.review_project() else {
            return;
        };
        let checked_out = self.diff_providers.get_checked_out_branch(&project);
        let shown_branch = shown.as_ref().and_then(|shown| shown.branch.clone());
        if checked_out == shown_branch {
            return;
        }

        let left = match (&shown, &checked_out) {
            (None, _) => 0,
            (Some(_), Some(branch)) => {
                self.leave_review_conversation(&format!("{branch} was checked out"))
            }
            (Some(_), None) => self.leave_review_conversation("HEAD was detached"),
        };
        let Some(branch) = checked_out else {
            self.set_status("HEAD is detached: review comments last for this session");
            return;
        };
        let count = self.peek_conversation(&project, &branch);
        // Say why the threads changed, unless this is the first conversation
        // shown or there were none either side. A failed load has already said
        // something more important.
        if shown.is_some() && left + count > 0 && !self.is_err() {
            self.set_status(match count {
                0 => format!("No review threads on {branch}"),
                1 => format!("1 review thread on {branch}"),
                n => format!("{n} review threads on {branch}"),
            });
        }
    }

    /// Put away the conversation on screen, saving it if it was claimed.
    /// Returns how many threads went with it.
    ///
    /// A reply still arriving answers a thread that is leaving. It is marked as
    /// cut short, saying `why`, so the saved conversation says why it has no
    /// answer, and the rest of that turn is ignored when it comes. Temporary
    /// threads stay, and so does the agent, which may be answering them.
    fn leave_review_conversation(&mut self, why: &str) -> usize {
        let leaving: Vec<crate::review::ThreadId> = self
            .diff
            .reviews
            .iter()
            .filter(|thread| !thread.temporary)
            .map(|thread| thread.id)
            .collect();
        self.diff.peeked = None;
        if self.diff.session.is_none() {
            // Only shown, never claimed: there is nothing to save.
            self.remove_review_threads(&leaving);
            self.diff.reviews.save_blocked = false;
            self.diff.reviews.load_error = None;
            return leaving.len();
        }

        let cut_short: Vec<crate::review::ThreadId> = leaving
            .iter()
            .copied()
            .filter(|id| self.diff.reviews.get(*id).is_some_and(|t| t.awaiting))
            .collect();
        for id in cut_short {
            self.diff
                .reviews
                .apply_agent_event(crate::review::agent::AgentEvent::Failed(
                    id,
                    format!("stopped waiting: {why} before this reply arrived"),
                ));
        }
        self.save_reviews();
        if let Some(session) = self.diff.session.take() {
            crate::review::session::release(&session);
        }
        self.remove_review_threads(&leaving);
        self.diff.reviews.save_blocked = false;
        self.diff.reviews.load_error = None;
        leaving.len()
    }

    /// Take threads out of the store and their anchors out of the documents.
    fn remove_review_threads(&mut self, ids: &[crate::review::ThreadId]) {
        for id in ids {
            self.diff.reviews.remove(*id);
        }
        let reviews = &self.diff.reviews;
        for doc in self.documents.values_mut() {
            doc.review_anchors
                .retain(|anchor| reviews.get(anchor.thread).is_some());
        }
        if self
            .diff
            .reviews
            .focused
            .is_some_and(|id| ids.contains(&id))
        {
            self.diff.reviews.focused = None;
        }
    }

    /// Switch to a differently named conversation for the project, or rename
    /// the current one. Releases the old claim so its name is reusable.
    ///
    /// Naming the branch checked out asks for that branch's own conversation,
    /// which follows checkouts like any other. A conversation given any other
    /// name stays put. `None` outside any repository.
    pub fn set_review_session(
        &mut self,
        name: &str,
    ) -> Option<&crate::review::session::ReviewSession> {
        if self
            .diff
            .session
            .as_ref()
            .is_some_and(|session| session.name == name)
        {
            return self.diff.session.as_ref();
        }
        let project = self.review_project()?;

        // The threads in memory belong to the conversation being left, and
        // load_reviews adds to them. Save them and take them out, so the new
        // one shows only its own.
        self.leave_review_conversation(&format!("the conversation was switched to {name}"));
        let branch = self
            .diff_providers
            .get_checked_out_branch(&project)
            .filter(|branch| branch == name);
        let session = crate::review::session::ReviewSession {
            branch,
            ..crate::review::session::claim(&project, name)
        };
        self.load_reviews(&session);
        self.diff.session = Some(session);
        self.diff.session.as_ref()
    }

    /// Stop the running review child, if any. The next send starts a fresh one.
    pub fn drop_review_agent(&mut self) {
        if let Some(mut agent) = self.diff.agent.take() {
            agent.shutdown();
        }
    }

    /// Which child will answer the next send.
    pub fn set_review_agent(&mut self, kind: crate::review::agent::ReviewAgentKind) {
        if self.diff.agent_kind != kind {
            self.drop_review_agent();
            self.diff.agent_kind = kind;
        }
    }

    /// Bring back the conversations belonging to `session`.
    ///
    /// Threads carry the line they were anchored at; the anchors that track
    /// edits are re-established as each document opens.
    fn load_reviews(
        &mut self,
        session: &crate::review::session::ReviewSession,
    ) -> Vec<crate::review::ThreadId> {
        let dir = crate::review::session::review_dir();
        self.adopt_worktree_conversation(&dir, session);
        // Merged into what is already in memory rather than replacing it, which
        // would discard whatever had been typed there. Skipping the load
        // instead would be worse: the session is set regardless, and its next
        // save would replace the saved conversation with what is in memory.
        let loaded = crate::review::ReviewStore::load_from(&dir, &session.uuid);
        let ids = self.diff.reviews.absorb(loaded);
        // A conversation that could not be read is worth saying out loud: the
        // reviewer would otherwise see an empty file list and assume the work
        // was never there.
        if let Some(message) = self.diff.reviews.load_error.take() {
            self.set_error(message);
        }
        let open: Vec<DocumentId> = self.documents.keys().copied().collect();
        for id in open {
            self.seed_review_anchors(id);
        }
        ids
    }

    /// Move the worktree's conversation into the branch's, once.
    ///
    /// For a while a worktree had one conversation, whatever was checked out.
    /// The first branch whose conversation is loaded since takes over its
    /// threads on the working tree, the closest guess at where they belong:
    /// which branch each was left on was not recorded. The worktree's file is
    /// then renamed out of the way, so this happens once. A conversation
    /// another editor holds is left for that editor to bring over.
    fn adopt_worktree_conversation(
        &mut self,
        dir: &Path,
        session: &crate::review::session::ReviewSession,
    ) {
        use crate::review::{session as review_session, ReviewStore};

        if session.branch.as_deref() != Some(session.name.as_str()) {
            return;
        }
        let old =
            review_session::derive_uuid(&session.worktree, review_session::LEGACY_WORKTREE_STORE);
        if !ReviewStore::exists_in(dir, &old) {
            return;
        }
        let mut worktree = ReviewStore::load_from(dir, &old);
        let mut branch = ReviewStore::load_from(dir, &session.uuid);
        // Either unreadable: leave both where they are rather than write a
        // conversation made of whatever could be read.
        if let Some(message) = worktree.load_error.take().or(branch.load_error.take()) {
            self.set_error(message);
            return;
        }
        let count = branch.take_over(worktree);
        let from = dir.join(format!("{old}.threads.json"));
        let result = branch
            .save_to(dir, &session.uuid)
            .and_then(|()| std::fs::rename(&from, from.with_extension("json.adopted")));
        match result {
            Ok(()) => log::info!(
                "{count} review threads of the worktree's conversation moved to {}",
                session.name
            ),
            Err(err) => log::warn!("could not move the worktree's review threads: {err}"),
        }
    }

    /// Give a document anchors for the threads that belong to it, so they track
    /// edits rather than staying frozen at the line they were saved on.
    ///
    /// Only threads about the revision the document shows: the same file at
    /// another commit, or on disk, is different text.
    pub fn seed_review_anchors(&mut self, doc_id: DocumentId) {
        let Some((path, rev)) = self.review_doc_identity(doc_id) else {
            return;
        };
        let Some(doc) = self.documents.get(&doc_id) else {
            return;
        };
        let text = doc.text().clone();
        let existing: Vec<crate::review::ThreadId> = doc
            .review_anchors
            .iter()
            .map(|anchor| anchor.thread)
            .collect();

        let anchors: Vec<crate::review::ReviewAnchor> = self
            .diff
            .reviews
            .for_snapshot(&path, &rev)
            .filter(|thread| !existing.contains(&thread.id))
            .map(|thread| {
                crate::review::ReviewAnchor::for_line(thread.id, &text, thread.line as usize)
            })
            .collect();
        if anchors.is_empty() {
            return;
        }
        // A file changed on disk since it was loaded, as a checkout changes
        // every file that differs between the branches, still shows text these
        // threads were not saved against. Anchored there they would sit on the
        // wrong lines, and reloading would then carry them along with that
        // text. They are anchored once the document is reloaded instead. A
        // commit's snapshot never changes, and its cache file is written after
        // it loads, so it would always look newer.
        if !doc.is_virtual_base && doc.has_newer_file_on_disk().unwrap_or(false) {
            return;
        }

        if let Some(doc) = self.documents.get_mut(&doc_id) {
            doc.review_anchors.extend(anchors);
        }
    }

    /// File and revision a document's review threads belong to. See
    /// [`crate::review::review_key`].
    fn review_doc_identity(
        &self,
        doc_id: DocumentId,
    ) -> Option<(PathBuf, crate::review::ReviewRev)> {
        let doc = self.documents.get(&doc_id)?;
        crate::review::review_key(doc, self.diff.views.values())
    }

    /// Store key for a document's review threads: its path, or a stable scratch
    /// identity so pathless buffers do not all collide under `PathBuf::new()`.
    fn document_review_path(doc: &Document) -> PathBuf {
        match doc.path() {
            Some(path) => helix_stdx::path::canonicalize(path),
            None => PathBuf::from(format!("[scratch {}]", doc.id())),
        }
    }

    /// Write the current conversations out, if a session owns them.
    pub fn save_reviews(&mut self) {
        // Anchors track edits in open documents; the store's line numbers are
        // only a snapshot. Write them back so a restart reseeds at the new
        // place rather than the line the comment was first left on.
        self.sync_reviews_from_open_docs();
        let Some(session) = &self.diff.session else {
            return;
        };
        let dir = crate::review::session::review_dir();
        if let Err(err) = self.diff.reviews.save_to(&dir, &session.uuid) {
            log::warn!("could not save review threads: {err}");
        }
    }

    fn sync_reviews_from_open_docs(&mut self) {
        let ids: Vec<DocumentId> = self.documents.keys().copied().collect();
        for id in ids {
            self.sync_reviews_from_doc(id);
        }
    }

    fn sync_reviews_from_doc(&mut self, doc_id: DocumentId) {
        let Some(doc) = self.documents.get(&doc_id) else {
            return;
        };
        if doc.review_anchors.is_empty() {
            return;
        }
        let anchors = doc.review_anchors.clone();
        let text = doc.text().clone();
        self.diff.reviews.sync_from_anchors(&anchors, &text);
    }

    pub fn open_diff_view_range(
        &mut self,
        path: &Path,
        base_ref: &str,
        target_ref: Option<&str>,
        split_view_override: Option<bool>,
    ) -> Result<(), Error> {
        self.open_diff_view_range_with_paths(path, path, base_ref, target_ref, split_view_override)
    }

    pub fn open_diff_view_range_with_paths(
        &mut self,
        base_path: &Path,
        target_path: &Path,
        base_ref: &str,
        target_ref: Option<&str>,
        split_view_override: Option<bool>,
    ) -> Result<(), Error> {
        use crate::diff_view::DiffViewState;

        let base_path = helix_stdx::path::canonicalize(base_path);
        let target_path = helix_stdx::path::canonicalize(target_path);
        if self.is_encrypted_path(&base_path) || self.is_encrypted_path(&target_path) {
            anyhow::bail!("Diff views aren't available for encrypted files");
        }

        let split_view_override = split_view_override.or(self.diff.split_view_override);

        match target_ref {
            None => self.open_diff_view_with_paths(
                &base_path,
                &target_path,
                base_ref,
                split_view_override,
            ),
            Some(target) => {
                let base = self.prepare_git_revision_doc(&base_path, base_ref)?;
                let target_revision = self.prepare_git_revision_doc(&target_path, target)?;
                let keep_target = match &target_revision {
                    PreparedGitRevision::Existing(id) => Some(*id),
                    PreparedGitRevision::New(_) => None,
                };
                let base_doc_id = self.commit_git_revision_doc(base, keep_target);
                let target_doc_id =
                    self.commit_git_revision_doc(target_revision, Some(base_doc_id));

                let focused_view = self.tree.focus;
                let previous_view = self.tree.get(focused_view).clone();
                if self.diff.merge_views.contains_key(&focused_view) {
                    self.close_merge_session_leaving_view(
                        focused_view,
                        &[base_doc_id, target_doc_id],
                    );
                }
                if self.diff.views.contains_key(&focused_view) {
                    self.park_diff_view(focused_view);
                }

                let split_view =
                    split_view_override.unwrap_or_else(|| self.config().diff.split_view);
                let display = format!("{}..{}", base_ref, target);
                if split_view {
                    self.switch(base_doc_id, Action::Replace);
                    let base_view_id = self.tree.focus;
                    self.switch(target_doc_id, Action::VerticalSplit);
                    let target_view_id = self.tree.focus;
                    let diff_state = DiffViewState::new(
                        base_doc_id,
                        target_doc_id,
                        base_view_id,
                        target_view_id,
                        display,
                    )
                    .with_reopen(
                        base_path.clone(),
                        target_path.clone(),
                        base_ref.to_string(),
                        Some(target.to_string()),
                    )
                    .close_base_doc_on_close()
                    .close_working_doc_on_close();
                    self.register_diff_view(diff_state);
                } else {
                    self.switch(target_doc_id, Action::Replace);
                    let target_view_id = self.tree.focus;
                    let diff_state = DiffViewState::new(
                        base_doc_id,
                        target_doc_id,
                        target_view_id,
                        target_view_id,
                        display,
                    )
                    .with_reopen(
                        base_path.clone(),
                        target_path.clone(),
                        base_ref.to_string(),
                        Some(target.to_string()),
                    )
                    .close_base_doc_on_close()
                    .close_working_doc_on_close();
                    self.register_diff_view(diff_state);
                }

                if split_view {
                    self.inherit_comparison_history(&previous_view);
                }

                Ok(())
            }
        }
    }

    pub fn open_buffer_diff_view(
        &mut self,
        base_doc_id: DocumentId,
        working_doc_id: DocumentId,
        split_view_override: Option<bool>,
    ) -> Result<(), Error> {
        use crate::diff_view::DiffViewState;

        if base_doc_id == working_doc_id {
            anyhow::bail!("Cannot diff a buffer against itself");
        }
        if !self.documents.contains_key(&base_doc_id) {
            anyhow::bail!("Base buffer no longer exists");
        }
        if !self.documents.contains_key(&working_doc_id) {
            anyhow::bail!("Working buffer no longer exists");
        }
        if [base_doc_id, working_doc_id]
            .iter()
            .any(|id| self.documents[id].is_encrypted())
        {
            anyhow::bail!("Diff views aren't available for encrypted files");
        }

        let focused_view = self.tree.focus;
        let previous_view = self.tree.get(focused_view).clone();
        if self.diff.merge_views.contains_key(&focused_view) {
            self.close_merge_session_leaving_view(focused_view, &[base_doc_id, working_doc_id]);
        }
        if self.diff.views.contains_key(&focused_view) {
            self.park_diff_view(focused_view);
        }
        if !self.documents.contains_key(&base_doc_id)
            || !self.documents.contains_key(&working_doc_id)
        {
            anyhow::bail!("A buffer to diff was closed with the previous diff");
        }

        let split_view_override = split_view_override.or(self.diff.split_view_override);
        let split_view = split_view_override.unwrap_or_else(|| self.config().diff.split_view);
        // Review threads are keyed by these paths. Leaving them empty stored
        // every buffer-diff comment under PathBuf::new(), so unrelated pairs
        // collided and the threads vanished once the diff closed.
        let base_path = Self::document_review_path(self.documents.get(&base_doc_id).unwrap());
        let working_path = Self::document_review_path(self.documents.get(&working_doc_id).unwrap());

        let display = format!(
            "{} vs {}",
            self.documents[&base_doc_id].display_name(),
            self.documents[&working_doc_id].display_name()
        );

        if split_view {
            self.enter_normal_mode();
            self.replace_document_in_view(self.tree.focus, base_doc_id);
            let base_view_id = self.tree.focus;
            self.switch(working_doc_id, Action::VerticalSplit);
            let working_view_id = self.tree.focus;
            let diff_state = DiffViewState::new(
                base_doc_id,
                working_doc_id,
                base_view_id,
                working_view_id,
                display,
            )
            .with_reopen(base_path, working_path, String::new(), None)
            .with_buffer_reopen();
            self.register_diff_view(diff_state);
        } else {
            self.switch(working_doc_id, Action::Replace);
            let working_view_id = self.tree.focus;
            let diff_state = DiffViewState::new(
                base_doc_id,
                working_doc_id,
                working_view_id,
                working_view_id,
                display,
            )
            .with_reopen(base_path, working_path, String::new(), None)
            .with_buffer_reopen();
            self.register_diff_view(diff_state);
        }

        if split_view {
            self.inherit_comparison_history(&previous_view);
        }
        Ok(())
    }

    /// Whether showing `doc_id` in `view_id` takes the view out of the diff it
    /// is part of. Only the buffer of the view's own side keeps it there: a
    /// base pane that jumps to the working buffer would show the same file as
    /// its partner while still drawn as the base.
    pub fn leaves_diff(&self, view_id: ViewId, doc_id: DocumentId) -> bool {
        self.diff
            .views
            .get(&view_id)
            .is_some_and(|state| doc_id != state.doc_in_view(view_id))
    }

    pub fn leaves_merge(&self, view_id: ViewId, doc_id: DocumentId) -> bool {
        self.diff
            .merge_views
            .get(&view_id)
            .is_some_and(|state| doc_id != state.doc_in_view(view_id))
    }

    /// Active and parked diff pairs both keep their buffers alive.
    fn diff_document_is_referenced(&self, doc_id: DocumentId) -> bool {
        self.diff
            .views
            .values()
            .chain(self.diff.pairs.iter().map(|pair| &pair.state))
            .any(|state| state.base_doc_id == doc_id || state.working_doc_id == doc_id)
    }

    /// Capture live cursor positions, active side, and split mode of `view_id`
    /// into its registered [`crate::diff_view::DiffPair`] and move that pair
    /// to the MRU front.
    pub fn snapshot_diff_pair(&mut self, view_id: ViewId) {
        use crate::diff_view::{DiffPair, DiffSide};

        let Some(state) = self.diff.views.get(&view_id).cloned() else {
            return;
        };
        let active_side = if state.is_split() && view_id == state.base_view_id {
            DiffSide::Base
        } else {
            DiffSide::Working
        };
        let base_cursor = if state.is_split() {
            self.document(state.base_doc_id).and_then(|doc| {
                doc.selections()
                    .get(&state.base_view_id)
                    .map(|sel| sel.primary().cursor(doc.text().slice(..)))
            })
        } else {
            None
        };
        let working_cursor = self.document(state.working_doc_id).and_then(|doc| {
            doc.selections()
                .get(&state.working_view_id)
                .map(|sel| sel.primary().cursor(doc.text().slice(..)))
        });

        let existing_idx = state
            .pair_id
            .and_then(|id| self.diff.pairs.iter().position(|pair| pair.id == id))
            .or_else(|| {
                self.diff
                    .pairs
                    .iter()
                    .position(|pair| pair.matches_state(&state))
            });

        let now = std::time::Instant::now();
        if let Some(idx) = existing_idx {
            let mut pair = self.diff.pairs.remove(idx);
            pair.state = state;
            pair.split = pair.state.is_split();
            pair.active_side = active_side;
            pair.last_used = now;
            if base_cursor.is_some() {
                pair.base_cursor = base_cursor;
            }
            if working_cursor.is_some() {
                pair.working_cursor = working_cursor;
            }
            self.diff.pairs.insert(0, pair);
        } else {
            let id = self.diff.alloc_pair_id();
            let mut saved_state = state;
            saved_state.pair_id = Some(id);
            self.diff.pairs.insert(
                0,
                DiffPair {
                    id,
                    split: saved_state.is_split(),
                    state: saved_state,
                    active_side,
                    base_cursor,
                    working_cursor,
                    last_used: now,
                },
            );
            self.evict_excess_diff_pairs();
        }
    }

    /// Take `view_id` out of its active diff because another buffer or another
    /// diff is replacing it. Preserves the diff pair in `self.diff.pairs` and
    /// symmetrically closes the partner pane so `view_id` remains full-width.
    pub fn park_diff_view(&mut self, view_id: ViewId) {
        if !self.diff.views.contains_key(&view_id) {
            return;
        }
        self.snapshot_diff_pair(view_id);
        self.detach_diff_view(view_id);
    }

    /// Drop any buffer-diff pairs whose documents have been closed.
    pub fn prune_dead_diff_pairs(&mut self) {
        use crate::diff_view::DiffViewSource;

        self.diff.pairs.retain(|pair| match pair.state.source {
            DiffViewSource::Buffers => {
                self.documents.contains_key(&pair.state.base_doc_id)
                    && self.documents.contains_key(&pair.state.working_doc_id)
                    && pair.state.base_doc_id != pair.state.working_doc_id
            }
            DiffViewSource::Git => true,
        });
    }

    /// The position in `target_doc_id` that matches `source_pos` in
    /// `source_doc_id`: the same column on the line the diff pairs with the
    /// source line.
    pub fn map_position_between_documents(
        &self,
        source_view_id: ViewId,
        source_doc_id: DocumentId,
        target_doc_id: DocumentId,
        source_pos: usize,
    ) -> Option<usize> {
        let source_doc = self.document(source_doc_id)?;
        let target_doc = self.document(target_doc_id)?;
        let source_text = source_doc.text();
        let target_text = target_doc.text();

        let source_pos = source_pos.min(source_text.len_chars());
        let source_line = source_text.char_to_line(source_pos);
        let source_line_start = source_text.line_to_char(source_line);
        let source_col = source_pos.saturating_sub(source_line_start);

        let target_line = self.map_line_between_documents(
            source_view_id,
            source_doc_id,
            target_doc_id,
            source_line,
        );
        let target_line_start = target_text.line_to_char(target_line);
        let target_line_end =
            target_text.line_to_char((target_line + 1).min(target_text.len_lines()));

        Some((target_line_start + source_col).min(target_line_end))
    }

    /// Swap the document shown in `view_id` without closing or recreating splits.
    fn swap_document_in_view_in_place(&mut self, view_id: ViewId, doc_id: DocumentId) {
        let scrolloff = self.config().scrolloff;
        let view = self.tree.get_mut(view_id);
        view.doc = doc_id;
        let doc = doc_mut!(self, &doc_id);
        doc.ensure_view_init(view.id);
        view.sync_changes(doc);
        doc.mark_as_focused();
        view.ensure_cursor_in_view(doc, scrolloff);
    }

    /// Open or switch to a registered [`crate::diff_view::DiffPair`].
    ///
    /// When already in a split diff and switching to another split diff, swaps
    /// both panes' documents in place without tearing down or rebuilding the
    /// split layout. Preserves cursor positions, active side, and split mode.
    pub fn open_diff_pair(&mut self, pair_id: crate::diff_view::DiffPairId) -> Result<(), Error> {
        use crate::diff_view::{DiffSide, DiffViewSource};

        let Some(pair) = self.diff.pair(pair_id).cloned() else {
            anyhow::bail!("Diff pair no longer exists");
        };

        let focused_view = self.tree.focus;
        if self.diff.active_pair_id(focused_view) == Some(pair_id) {
            self.snapshot_diff_pair(focused_view);
            return Ok(());
        }

        // Resolve/validate target documents before mutating any views.
        let (target_base_doc, target_working_doc) = match pair.state.source {
            DiffViewSource::Buffers => {
                if !self.documents.contains_key(&pair.state.base_doc_id)
                    || !self.documents.contains_key(&pair.state.working_doc_id)
                    || pair.state.base_doc_id == pair.state.working_doc_id
                {
                    self.diff.pairs.retain(|p| p.id != pair_id);
                    anyhow::bail!("A buffer in this diff pair was closed");
                }
                (pair.state.base_doc_id, pair.state.working_doc_id)
            }
            DiffViewSource::Git => {
                // Keep the exact snapshot that was originally opened rather than
                // silently swapping commits under the user; staleness is
                // indicated visually and refreshed explicitly via :diff-refresh.
                let base_doc = if self.documents.contains_key(&pair.state.base_doc_id) {
                    pair.state.base_doc_id
                } else {
                    self.get_or_create_git_revision_doc(&pair.state.base_path, &pair.state.base_ref)?
                };
                let working_doc = if self.documents.contains_key(&pair.state.working_doc_id) {
                    pair.state.working_doc_id
                } else if let Some(target_ref) = &pair.state.target_ref {
                    self.get_or_create_git_revision_doc(&pair.state.working_path, target_ref)?
                } else if pair.state.working_path.exists() {
                    self.open(&pair.state.working_path, Action::Load)?
                } else {
                    anyhow::bail!(
                        "Working file {} no longer exists",
                        pair.state.working_path.display()
                    );
                };
                if base_doc == working_doc {
                    anyhow::bail!("Cannot diff a buffer against itself");
                }
                (base_doc, working_doc)
            }
        };

        if self.diff.merge_views.contains_key(&focused_view) {
            self.close_merge_session_leaving_view(
                focused_view,
                &[target_base_doc, target_working_doc],
            );
        }

        let current_diff = self.diff.views.get(&focused_view).cloned();
        if current_diff.is_some() {
            self.snapshot_diff_pair(focused_view);
        }

        let mut new_state = pair.state.clone();
        new_state.pair_id = Some(pair_id);
        new_state.base_doc_id = target_base_doc;
        new_state.working_doc_id = target_working_doc;

        let (base_view_id, working_view_id) = if let Some(cur) = current_diff
            .as_ref()
            .filter(|c| c.is_split() && pair.split)
            .filter(|c| self.tree.contains(c.base_view_id) && self.tree.contains(c.working_view_id))
        {
            // Fast path: swap both panes in place inside the existing split.
            self.diff.views.remove(&cur.base_view_id);
            self.diff.views.remove(&cur.working_view_id);
            self.unlink_diff_documents(cur);
            self.enter_normal_mode();
            self.swap_document_in_view_in_place(cur.base_view_id, target_base_doc);
            self.swap_document_in_view_in_place(cur.working_view_id, target_working_doc);
            new_state.base_view_id = cur.base_view_id;
            new_state.working_view_id = cur.working_view_id;
            self.register_diff_view(new_state);
            (cur.base_view_id, cur.working_view_id)
        } else {
            if current_diff.is_some() {
                self.detach_diff_view(focused_view);
            }
            let surviving = self.tree.focus;
            let previous_view = self.tree.get(surviving).clone();
            self.enter_normal_mode();
            if pair.split {
                self.replace_document_in_view(surviving, target_base_doc);
                let base_view_id = self.tree.focus;
                self.switch(target_working_doc, Action::VerticalSplit);
                let working_view_id = self.tree.focus;
                new_state.base_view_id = base_view_id;
                new_state.working_view_id = working_view_id;
                self.register_diff_view(new_state);
                self.inherit_comparison_history(&previous_view);
                (base_view_id, working_view_id)
            } else {
                self.switch(target_working_doc, Action::Replace);
                let working_view_id = self.tree.focus;
                new_state.base_view_id = working_view_id;
                new_state.working_view_id = working_view_id;
                self.register_diff_view(new_state);
                (working_view_id, working_view_id)
            }
        };

        let target_focus = if pair.split && pair.active_side == DiffSide::Base {
            base_view_id
        } else {
            working_view_id
        };
        // Focus target pane BEFORE restoring saved selections so Editor::focus's
        // synchronized-cursor mapping doesn't overwrite the saved cursor.
        self.focus(target_focus);

        if pair.split && pair.state.sync_scroll {
            // In synchronized split mode, restore the active side's saved
            // cursor and map the inactive side to the matching line so
            // switching panes later doesn't yank scroll back to an old cursor.
            let (active_view, active_doc, active_pos, passive_view, passive_doc) =
                if target_focus == base_view_id {
                    (
                        base_view_id,
                        target_base_doc,
                        pair.base_cursor,
                        working_view_id,
                        target_working_doc,
                    )
                } else {
                    (
                        working_view_id,
                        target_working_doc,
                        pair.working_cursor,
                        base_view_id,
                        target_base_doc,
                    )
                };
            if let (Some(pos), Some(doc)) = (active_pos, self.document_mut(active_doc)) {
                let clamped = pos.min(doc.text().len_chars());
                doc.set_selection(active_view, Selection::point(clamped));
            }
            if let Some(pos) = self.document(active_doc).map(|doc| {
                doc.selection(active_view)
                    .primary()
                    .cursor(doc.text().slice(..))
            }) {
                if let Some(mapped) = self.map_position_between_documents(
                    active_view,
                    active_doc,
                    passive_doc,
                    pos,
                ) {
                    if let Some(doc) = self.document_mut(passive_doc) {
                        doc.set_selection(passive_view, Selection::point(mapped));
                    }
                }
            }
        } else {
            if pair.split {
                if let (Some(pos), Some(doc)) =
                    (pair.base_cursor, self.document_mut(target_base_doc))
                {
                    let clamped = pos.min(doc.text().len_chars());
                    doc.set_selection(base_view_id, Selection::point(clamped));
                }
            }
            if let (Some(pos), Some(doc)) =
                (pair.working_cursor, self.document_mut(target_working_doc))
            {
                let clamped = pos.min(doc.text().len_chars());
                doc.set_selection(working_view_id, Selection::point(clamped));
            }
        }

        self.ensure_cursor_in_view(target_focus);
        if pair.split {
            let other = if target_focus == base_view_id {
                working_view_id
            } else {
                base_view_id
            };
            self.ensure_cursor_in_view(other);
            self.sync_scroll_to_linked_views(target_focus);
        }

        if let Some(saved) = self.diff.pair_mut(pair_id) {
            saved.active_side = pair.active_side;
            saved.last_used = std::time::Instant::now();
        }
        self.refresh_comparison_state();
        Ok(())
    }

    /// Reload an unmodified working-tree document from disk so refreshing a
    /// stale comparison after a branch switch picks up the new working file
    /// without discarding unsaved edits.
    pub fn reload_unmodified_working_doc(&mut self, doc_id: DocumentId) {
        let should_reload = self.documents.get(&doc_id).is_some_and(|doc| {
            !doc.is_virtual_base
                && !doc.is_modified()
                && doc.path().is_some_and(|path| path.exists())
        });
        if !should_reload {
            return;
        }
        let view_id = self.tree.focus;
        if let Some(doc) = self.documents.get_mut(&doc_id) {
            doc.ensure_view_init(view_id);
        }
        let scrolloff = self.config().scrolloff;
        let view = self.tree.get_mut(view_id);
        if let Some(doc) = self.documents.get_mut(&doc_id) {
            view.sync_changes(doc);
            if doc.reload(view, &self.diff_providers).is_ok() {
                if view.doc == doc_id {
                    view.ensure_cursor_in_view(doc, scrolloff);
                }
                if let Some(path) = doc.path() {
                    self.language_servers
                        .file_event_handler
                        .file_changed(path.clone());
                }
            }
        }
    }

    /// Explicitly refresh a registered Git diff pair (whether active or parked):
    /// re-resolves moving Git refs, reloads an unmodified working file from
    /// disk if present, updates `opened_branch`, and clears `stale`.
    pub fn refresh_diff_pair(
        &mut self,
        pair_id: crate::diff_view::DiffPairId,
    ) -> Result<(), Error> {
        use crate::diff_view::DiffViewSource;

        let Some(pair) = self.diff.pair(pair_id).cloned() else {
            anyhow::bail!("Diff pair no longer exists");
        };
        anyhow::ensure!(
            pair.state.source == DiffViewSource::Git,
            "Buffer comparisons already update with edits"
        );

        let is_active_in_focus = self.diff.active_pair_id(self.tree.focus) == Some(pair_id);
        let active_view = if is_active_in_focus {
            Some(self.tree.focus)
        } else {
            self.diff
                .views
                .iter()
                .find(|(_, state)| state.pair_id == Some(pair_id))
                .map(|(&view_id, _)| view_id)
        };

        if pair.state.target_ref.is_none() && !pair.state.close_working_doc_on_close {
            self.reload_unmodified_working_doc(pair.state.working_doc_id);
        }

        if let Some(view_id) = active_view {
            let prev_focus = self.tree.focus;
            self.focus(view_id);
            let res = self.open_diff_view_range_with_paths(
                &pair.state.base_path,
                &pair.state.working_path,
                &pair.state.base_ref,
                pair.state.target_ref.as_deref(),
                Some(pair.split),
            );
            if prev_focus != view_id && self.tree.contains(prev_focus) {
                self.focus(prev_focus);
            }
            res?;
            self.refresh_comparison_state();
            return Ok(());
        }

        // Parked Git pair: refresh snapshots in place without switching views.
        let old_base_doc = pair.state.base_doc_id;
        let old_working_doc = pair.state.working_doc_id;
        let new_base_doc =
            self.get_or_create_git_revision_doc(&pair.state.base_path, &pair.state.base_ref)?;
        let (new_working_doc, working_is_virtual) = if let Some(target_ref) = &pair.state.target_ref
        {
            (
                self.get_or_create_git_revision_doc(&pair.state.working_path, target_ref)?,
                true,
            )
        } else if pair.state.working_path.exists() {
            let id = if let Some(id) = self.non_virtual_document_id_by_path(&pair.state.working_path)
            {
                id
            } else {
                self.open(&pair.state.working_path, Action::Load)?
            };
            (id, false)
        } else {
            let mut working_doc = Document::from_git_revision(
                Vec::new(),
                &pair.state.working_path,
                "deleted",
                None,
                self.config.clone(),
                self.syn_loader.clone(),
            )?;
            working_doc.set_path(None);
            if let Some(revision) = working_doc.git_revision.as_mut() {
                revision.exists_in_revision = false;
            }
            (self.new_document(working_doc), true)
        };
        let opened_branch = if pair.state.target_ref.is_none() {
            self.diff_providers
                .get_current_head_name(&pair.state.working_path)
                .map(|head| head.load_full().to_string())
        } else {
            None
        };

        if let Some(entry) = self.diff.pair_mut(pair_id) {
            entry.state.base_doc_id = new_base_doc;
            entry.state.working_doc_id = new_working_doc;
            entry.state.close_working_doc_on_close = working_is_virtual;
            entry.state.opened_branch = opened_branch;
            entry.state.stale = false;
        }

        if old_base_doc != new_base_doc
            && pair.state.close_base_doc_on_close
            && !self.diff_document_is_referenced(old_base_doc)
        {
            let _ = self.close_document(old_base_doc, true);
        }
        if old_working_doc != new_working_doc
            && pair.state.close_working_doc_on_close
            && !self.diff_document_is_referenced(old_working_doc)
        {
            let _ = self.close_document(old_working_doc, true);
        }
        self.refresh_comparison_state();
        Ok(())
    }

    /// Restore the most relevant parked diff pair for the current view:
    /// prefers the most recently used pair containing the current buffer,
    /// falling back to the most recent pair overall.
    pub fn restore_diff_pair_for_current_view(&mut self) -> Result<bool, Error> {
        self.prune_dead_diff_pairs();
        let current_doc = self.tree.get(self.tree.focus).doc;
        let pair_id = self
            .diff
            .pairs
            .iter()
            .find(|pair| pair.contains_doc(current_doc))
            .or_else(|| self.diff.pairs.first())
            .map(|pair| pair.id);
        let Some(pair_id) = pair_id else {
            return Ok(false);
        };
        self.open_diff_pair(pair_id)?;
        Ok(true)
    }

    /// Close and remove a registered diff pair whether it is active or parked.
    pub fn close_diff_pair(&mut self, pair_id: crate::diff_view::DiffPairId) -> bool {
        let active_views: Vec<ViewId> = self
            .diff
            .views
            .iter()
            .filter(|(_, state)| state.pair_id == Some(pair_id))
            .map(|(&view_id, _)| view_id)
            .collect();
        let mut closed = false;
        for view_id in active_views {
            if self.diff.views.contains_key(&view_id) {
                closed |= self.close_diff_view(view_id);
            }
        }
        if let Some(idx) = self.diff.pairs.iter().position(|pair| pair.id == pair_id) {
            let pair = self.diff.pairs.remove(idx);
            self.cleanup_closed_diff_pair_docs(&pair.state);
            closed = true;
        }
        closed
    }

    /// Close all active and parked diff pairs and release their virtual docs.
    pub fn close_all_diff_pairs(&mut self) {
        let active_views: Vec<ViewId> = self.diff.views.keys().copied().collect();
        for view_id in active_views {
            self.close_diff_view(view_id);
        }
        let parked = std::mem::take(&mut self.diff.pairs);
        for pair in parked {
            self.cleanup_closed_diff_pair_docs(&pair.state);
        }
    }

    /// Drop the active diff session from `view_id` without removing its pair
    /// from `self.diff.pairs` or closing revision buffers. Symmetrically
    /// closes the partner pane whether leaving from base or working side, so
    /// `view_id` survives full-width.
    fn detach_diff_view(&mut self, view_id: ViewId) {
        if let Some(diff_state) = self.diff.views.remove(&view_id) {
            self.diff.views.remove(&diff_state.base_view_id);
            self.diff.views.remove(&diff_state.working_view_id);
            self.unlink_diff_documents(&diff_state);
            self.refresh_diff_virtual_rows();
            if let Some(partner) = diff_state.paired_view(view_id).filter(|&p| p != view_id) {
                if self.tree.contains(partner) {
                    self.close(partner);
                }
            }
            if self.tree.contains(view_id) {
                self.focus(view_id);
            }
        }
    }

    /// Release only this comparison's handles; other views and the buffer's
    /// ordinary Git diff keep their own workers.
    fn unlink_diff_documents(&mut self, diff_state: &crate::diff_view::DiffViewState) {
        for (doc_id, view_id) in [
            (diff_state.base_doc_id, diff_state.base_view_id),
            (diff_state.working_doc_id, diff_state.working_view_id),
        ] {
            if let Some(doc) = self.documents.get_mut(&doc_id) {
                doc.clear_view_diff(view_id);
            }
        }
    }

    pub fn close_merge_session_leaving_view(
        &mut self,
        view_id: ViewId,
        keep_documents: &[DocumentId],
    ) {
        if let Some(state) = self.take_merge_state(view_id) {
            for id in [
                Some(state.ours_doc_id),
                Some(state.theirs_doc_id),
                state.base_doc_id,
            ]
            .into_iter()
            .flatten()
            {
                if !keep_documents.contains(&id) && !self.diff_document_is_referenced(id) {
                    let _ = self.close_document(id, true);
                } else if let Some(doc) = self.documents.get_mut(&id) {
                    doc.linked_diff_doc = None;
                    doc.clear_diff_handle();
                }
            }

            for other in [
                Some(state.ours_view_id),
                Some(state.theirs_view_id),
                Some(state.result_view_id),
                state.base_view_id,
            ]
            .into_iter()
            .flatten()
            {
                if other != view_id && self.tree.contains(other) {
                    self.close(other);
                }
            }
        }
    }

    pub fn close_diff_view(&mut self, view_id: ViewId) -> bool {
        if let Some(diff_state) = self.diff.views.remove(&view_id) {
            self.diff.views.remove(&diff_state.base_view_id);
            self.diff.views.remove(&diff_state.working_view_id);
            // Closing a diff removes its pair from the registry unless another
            // active view is still showing the same comparison.
            if let Some(pair_id) = diff_state.pair_id {
                let still_active = self
                    .diff
                    .views
                    .values()
                    .any(|other| other.pair_id == Some(pair_id));
                if !still_active {
                    self.diff.pairs.retain(|pair| pair.id != pair_id);
                }
            }
            self.unlink_diff_documents(&diff_state);
            self.refresh_diff_virtual_rows();

            self.cleanup_closed_diff_pair_docs(&diff_state);

            // Collapse the extra pane only while both panes still exist.
            // Range diffs close both virtual documents, which can already
            // remove one view; closing the leftover view empties the tree
            // (focus becomes the root container) and panics in switch().
            if diff_state.base_view_id != diff_state.working_view_id
                && self.tree.try_get(diff_state.base_view_id).is_some()
                && self.tree.try_get(diff_state.working_view_id).is_some()
            {
                self.close(diff_state.base_view_id);
            }

            true
        } else {
            false
        }
    }

    // -------------------------------------------------------------------------
    // 3-way merge view
    // -------------------------------------------------------------------------

    /// Open the index stages and editable result of a conflicted file.
    ///
    /// Layout (horizontal split):
    ///   top:          RESULT (editable file — source of truth)
    ///   bottom-left:  HEAD   (read-only index stage 2)
    ///   bottom-right: incoming (read-only index stage 3)
    pub fn open_merge_view(&mut self, path: &Path) -> Result<(), Error> {
        #[cfg(not(feature = "git"))]
        {
            let _ = path;
            anyhow::bail!("git support not compiled in");
        }

        #[cfg(feature = "git")]
        {
            let path = helix_stdx::path::canonicalize(path);
            if self.is_encrypted_path(&path) {
                anyhow::bail!("Merge views aren't available for encrypted files");
            }

            let inputs = helix_vcs::git::get_merge_inputs(&path)?;
            let existing = self.non_virtual_document_id_by_path(&path);
            // Prepare every input before changing the current session or layout.
            // Reopening a clean buffer picks up a merge started outside Helix;
            // unsaved result edits are always kept.
            let result = if existing.is_some_and(|id| self.documents[&id].is_modified()) {
                None
            } else {
                Some(Document::open(
                    &path,
                    None,
                    true,
                    self.config.clone(),
                    self.syn_loader.clone(),
                )?)
            };
            let text = result
                .as_ref()
                .map(Document::text)
                .unwrap_or_else(|| self.documents[&existing.unwrap()].text())
                .clone();
            let scan = crate::merge_view::scan_conflicts_with_size(&text, inputs.marker_size);
            let conflicts = scan.regions;
            let whole_file = scan.marker_lines == 0;
            let ours_deleted = inputs.ours.is_none();
            let theirs_deleted = inputs.theirs.is_none();
            // OURS is the file as HEAD has it, so it is that commit's snapshot.
            // THEIRS is an index stage and names no commit.
            let ours_doc = Document::from_git_revision(
                inputs.ours.unwrap_or_default(),
                &path,
                &inputs.ours_label,
                self.diff_providers.resolve_commit_id(&path, "HEAD"),
                self.config.clone(),
                self.syn_loader.clone(),
            )?;
            let theirs_doc = Document::from_git_revision(
                inputs.theirs.unwrap_or_default(),
                &path,
                &inputs.theirs_label,
                None,
                self.config.clone(),
                self.syn_loader.clone(),
            )?;
            let base_doc = inputs
                .base
                .map(|bytes| {
                    Document::from_git_revision(
                        bytes,
                        &path,
                        "BASE",
                        None,
                        self.config.clone(),
                        self.syn_loader.clone(),
                    )
                })
                .transpose()?;
            let result_on_disk = match std::fs::read(&path) {
                Ok(bytes) => Some(Arc::<[u8]>::from(bytes)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(err) => return Err(err.into()),
            };
            if let Some(bytes) = &result_on_disk {
                anyhow::ensure!(content_inspector::inspect(&bytes[..bytes.len().min(8192)]) != content_inspector::ContentType::BINARY,
                    "Binary conflict: resolve by choosing the file with Git, then refresh the changed-file picker");
            }
            let result_doc_id = match existing {
                Some(id) => id,
                None => self.open(&path, Action::Load)?,
            };
            let focused_view = self.tree.focus;
            self.close_merge_view(focused_view);
            if self.diff.views.contains_key(&self.tree.focus) {
                self.close_diff_view(self.tree.focus);
            }
            let ours_doc_id = self.insert_git_revision_document(ours_doc);
            let theirs_doc_id = self.insert_git_revision_document(theirs_doc);
            let base_doc_id = base_doc.map(|doc| self.insert_git_revision_document(doc));
            self.link_shared_diff_handles(ours_doc_id, theirs_doc_id);

            // Keep the user's other splits. The result stays in the original
            // pane, and removing only these new panes restores its space.
            self.switch(result_doc_id, Action::Replace);
            let result_view_id = self.tree.focus;
            if result.is_some() {
                let (view, doc) = current!(self);
                let tx = helix_core::diff::compare_ropes(doc.text(), &text);
                doc.apply(&tx, view.id);
                doc.append_changes_to_history(view);
                doc.reset_modified();
                doc.pickup_last_saved_time();
            }
            self.switch(ours_doc_id, Action::HorizontalSplit);
            let ours_view_id = self.tree.focus;
            self.switch(theirs_doc_id, Action::VerticalSplit);
            let theirs_view_id = self.tree.focus;
            let ours_diff = helix_vcs::DiffHandle::new(
                self.documents[&ours_doc_id].text().clone(),
                text.clone(),
            );
            let theirs_diff =
                helix_vcs::DiffHandle::new(self.documents[&theirs_doc_id].text().clone(), text);
            // These handles follow result edits even though its two side
            // comparisons use the side view ids as their distinct keys.
            let doc = self.documents.get_mut(&result_doc_id).unwrap();
            doc.set_view_diff(ours_view_id, ours_diff.clone());
            doc.set_view_diff(theirs_view_id, theirs_diff.clone());
            let state = MergeViewState {
                marker_size: inputs.marker_size,
                base_doc_id,
                base_view_id: None,
                ours_doc_id,
                theirs_doc_id,
                result_doc_id,
                ours_view_id,
                theirs_view_id,
                result_view_id,
                result_path: self.documents[&result_doc_id]
                    .path()
                    .cloned()
                    .unwrap_or_else(|| path.clone()),
                sync_scroll: true,
                fingerprint: inputs.fingerprint,
                stale: false,
                finished: false,
                ours_label: inputs.ours_label,
                theirs_label: inputs.theirs_label,
                ours_diff,
                theirs_diff,
                base_diff: None,
                whole_file,
                ours_deleted,
                theirs_deleted,
                delete_result: false,
                delete_doc_version: None,
                result_on_disk,
                review_range: None,
                last_resolution: None,
            };
            self.diff.merge_views.insert(ours_view_id, state.clone());
            self.diff.merge_views.insert(theirs_view_id, state.clone());
            self.diff.merge_views.insert(result_view_id, state);
            self.focus(result_view_id);
            if let Some(first) = conflicts.first() {
                let doc = self.documents.get_mut(&result_doc_id).unwrap();
                let pos = doc.text().line_to_char(first.start_line);
                doc.set_selection(result_view_id, Selection::point(pos));
                self.ensure_cursor_in_view(result_view_id);
                self.set_status(format!(
                    "Conflict 1/{} — space m: merge actions",
                    conflicts.len()
                ));
            } else {
                self.set_status(if ours_deleted && theirs_deleted { "Both sides deleted this path; inspect other rename-conflict paths, then choose a side or edit the result" }
                    else if ours_deleted { "Delete/modify conflict: HEAD deleted this file; o deletes, t keeps, f saves and stages" }
                    else if theirs_deleted { "Modify/delete conflict: incoming deleted this file; o keeps, t deletes, f saves and stages" }
                    else { "No markers: edit the result or accept a whole side; f saves and stages the resolved file" });
            }
            if scan.malformed {
                self.set_warning("Merge opened with malformed markers; repair them in RESULT before accepting or finishing");
            }
            self.sync_scroll_to_linked_views(result_view_id);
            Ok(())
        }
    }

    pub fn close_merge_view(&mut self, view_id: ViewId) -> bool {
        if let Some(state) = self.take_merge_state(view_id) {
            for id in [
                Some(state.ours_doc_id),
                Some(state.theirs_doc_id),
                state.base_doc_id,
            ]
            .into_iter()
            .flatten()
            {
                if !self.diff_document_is_referenced(id) {
                    let _ = self.close_document(id, true);
                } else if let Some(doc) = self.documents.get_mut(&id) {
                    doc.linked_diff_doc = None;
                    doc.clear_diff_handle();
                }
            }

            if self.tree.contains(state.ours_view_id) {
                self.close(state.ours_view_id);
            }
            if self.tree.contains(state.theirs_view_id) {
                self.close(state.theirs_view_id);
            }
            if let Some(base) = state.base_view_id.filter(|&id| self.tree.contains(id)) {
                self.close(base);
            }

            true
        } else {
            false
        }
    }

    fn take_merge_state(&mut self, view_id: ViewId) -> Option<MergeViewState> {
        let state = self.diff.merge_views.remove(&view_id)?;
        for id in [
            Some(state.ours_view_id),
            Some(state.theirs_view_id),
            Some(state.result_view_id),
            state.base_view_id,
        ]
        .into_iter()
        .flatten()
        {
            self.diff.merge_views.remove(&id);
        }
        if let Some(doc) = self.documents.get_mut(&state.result_doc_id) {
            doc.clear_view_diff(state.ours_view_id);
            doc.clear_view_diff(state.theirs_view_id);
            if let Some(base_view) = state.base_view_id {
                doc.clear_view_diff(base_view);
            }
        }
        Some(state)
    }

    pub fn show_merge_base(&mut self, view_id: ViewId) -> anyhow::Result<()> {
        self.ensure_merge_inputs_current(view_id)?;
        let state = self
            .diff
            .merge_views
            .get(&view_id)
            .cloned()
            .ok_or_else(|| anyhow!("Not in a merge view"))?;
        let base_doc = state
            .base_doc_id
            .ok_or_else(|| anyhow!("This add/add conflict has no base version"))?;
        if let Some(base_view) = state.base_view_id {
            self.focus(base_view);
        } else {
            self.focus(state.ours_view_id);
            self.switch(base_doc, Action::HorizontalSplit);
            let base_view = self.tree.focus;
            let diff = helix_vcs::DiffHandle::new(
                self.documents[&base_doc].text().clone(),
                self.documents[&state.result_doc_id].text().clone(),
            );
            self.documents
                .get_mut(&state.result_doc_id)
                .unwrap()
                .set_view_diff(base_view, diff.clone());
            let mut new_state = state.clone();
            new_state.base_view_id = Some(base_view);
            new_state.base_diff = Some(diff);
            for entry in self
                .diff
                .merge_views
                .values_mut()
                .filter(|entry| entry.result_view_id == state.result_view_id)
            {
                *entry = new_state.clone();
            }
            self.diff.merge_views.insert(base_view, new_state);
            self.sync_scroll_to_linked_views(state.result_view_id);
        }
        Ok(())
    }

    /// Look up the active merge session associated with `view_id`, including any
    /// duplicate pane displaying the session's `result_doc_id`.
    pub fn merge_state_for_view(&self, view_id: ViewId) -> Option<&MergeViewState> {
        if let Some(state) = self.diff.merge_views.get(&view_id) {
            return Some(state);
        }
        let doc_id = self.tree.try_get(view_id)?.doc;
        self.diff
            .merge_views
            .values()
            .find(|state| state.result_doc_id == doc_id)
    }

    /// Reject side operations once an external Git operation replaced the
    /// stages the user is looking at, or if the result view switched documents
    /// or was saved under another path. Result edits remain untouched.
    pub fn ensure_merge_inputs_current(&mut self, view_id: ViewId) -> anyhow::Result<()> {
        #[cfg(feature = "git")]
        if let Some(state) = self.merge_state_for_view(view_id).cloned() {
            if view_id == state.result_view_id
                && self
                    .tree
                    .try_get(view_id)
                    .is_some_and(|view| view.doc != state.result_doc_id)
            {
                self.close_merge_view(view_id);
                anyhow::bail!("Merge view is no longer showing the conflicted file");
            }
            anyhow::ensure!(
                !state.finished,
                "This conflict resolution is already staged"
            );
            let path = self.documents[&state.result_doc_id]
                .path()
                .ok_or_else(|| anyhow!("Merge result has no file path"))?;
            if path != &state.result_path {
                self.close_merge_view(state.result_view_id);
                anyhow::bail!(
                    "Merge result was saved to a different path; reopen :merge on the conflicted file"
                );
            }
            let current = helix_vcs::git::merge_fingerprint(&state.result_path)?;
            if current != state.fingerprint {
                for entry in self
                    .diff
                    .merge_views
                    .values_mut()
                    .filter(|entry| entry.result_view_id == state.result_view_id)
                {
                    entry.stale = true;
                }
                anyhow::bail!("Merge inputs changed outside Helix; save your result edits if needed, then use :diff-refresh");
            }
        }
        let _ = view_id;
        Ok(())
    }

    #[cfg(feature = "git")]
    fn diff_state_is_stale(&self, state: &crate::diff_view::DiffViewState) -> bool {
        if state.source != crate::diff_view::DiffViewSource::Git {
            return false;
        }
        let ref_moved = [state.base_doc_id, state.working_doc_id].iter().any(|id| {
            if *id == state.working_doc_id
                && state.target_ref.is_none()
                && state.close_working_doc_on_close
            {
                return false; // synthetic empty pane for a deleted file
            }
            self.documents
                .get(id)
                .and_then(|doc| doc.git_revision.as_ref())
                .is_some_and(|revision| {
                    self.diff_providers
                        .resolve_commit_id(&revision.path, &revision.git_ref)
                        != revision.commit
                })
        });
        if ref_moved {
            return true;
        }
        // Working-tree comparisons also go stale when switching branches or
        // when the working file changes/disappears on disk.
        if state.target_ref.is_none() && !state.working_path.as_os_str().is_empty() {
            if let Some(opened_branch) = &state.opened_branch {
                let current_branch = self
                    .diff_providers
                    .get_current_head_name(&state.working_path)
                    .map(|head| head.load_full().to_string());
                if current_branch.as_deref() != Some(opened_branch.as_str()) {
                    return true;
                }
            }
            if !state.close_working_doc_on_close {
                let base_existed = self
                    .documents
                    .get(&state.base_doc_id)
                    .and_then(|doc| doc.git_revision.as_ref())
                    .is_some_and(|rev| rev.exists_in_revision);
                if base_existed && !state.working_path.exists() {
                    return true;
                }
                if self
                    .documents
                    .get(&state.working_doc_id)
                    .is_some_and(Document::has_newer_disk_mtime)
                {
                    return true;
                }
            }
        }
        false
    }

    pub fn refresh_comparison_state(&mut self) {
        #[cfg(feature = "git")]
        {
            let diffs: Vec<_> = self
                .diff
                .views
                .iter()
                .filter(|(id, state)| **id == state.working_view_id)
                .map(|(_, state)| state.clone())
                .collect();
            for state in diffs {
                if state.source != crate::diff_view::DiffViewSource::Git {
                    continue;
                }
                let stale = self.diff_state_is_stale(&state);
                for id in [state.base_view_id, state.working_view_id] {
                    if let Some(entry) = self.diff.views.get_mut(&id) {
                        self.needs_redraw |= entry.stale != stale;
                        entry.stale = stale;
                    }
                }
                if let Some(pair_id) = state.pair_id {
                    if let Some(pair) = self.diff.pair_mut(pair_id) {
                        pair.state.stale = stale;
                    }
                }
            }
            let pair_states: Vec<_> = self
                .diff
                .pairs
                .iter()
                .map(|pair| (pair.id, self.diff_state_is_stale(&pair.state)))
                .collect();
            for (pair_id, stale) in pair_states {
                if let Some(pair) = self.diff.pair_mut(pair_id) {
                    self.needs_redraw |= pair.state.stale != stale;
                    pair.state.stale = stale;
                }
            }
            let merges: Vec<_> = self
                .diff
                .merge_views
                .iter()
                .filter(|(id, state)| **id == state.result_view_id)
                .map(|(_, state)| state.clone())
                .collect();
            for state in merges {
                if state.finished {
                    continue;
                }
                let stale = self
                    .documents
                    .get(&state.result_doc_id)
                    .and_then(Document::path)
                    .is_none_or(|path| {
                        helix_vcs::git::merge_fingerprint(path)
                            .map_or(true, |current| current != state.fingerprint)
                    });
                for entry in self
                    .diff
                    .merge_views
                    .values_mut()
                    .filter(|entry| entry.result_view_id == state.result_view_id)
                {
                    self.needs_redraw |= entry.stale != stale;
                    entry.stale = stale;
                }
            }
        }
    }

    pub fn comparison_label(&self, view_id: ViewId) -> String {
        if let Some(state) = self.diff.merge_views.get(&view_id) {
            let role = if view_id == state.result_view_id {
                "RESULT"
            } else if view_id == state.ours_view_id {
                &state.ours_label
            } else if view_id == state.theirs_view_id {
                &state.theirs_label
            } else {
                "BASE"
            };
            let scan = crate::merge_view::scan_conflicts_with_size(
                self.documents[&state.result_doc_id].text(),
                state.marker_size,
            );
            let progress = if state.finished {
                "staged".to_string()
            } else if scan.malformed {
                "malformed markers".to_string()
            } else if state.is_delete_pending(&self.documents[&state.result_doc_id]) {
                "delete pending".to_string()
            } else if state.whole_file {
                "file conflict".to_string()
            } else {
                format!("{} left", scan.regions.len())
            };
            return format!(
                "[{}{}; {}] ",
                if state.stale { "STALE " } else { "" },
                role,
                progress
            );
        }
        if let Some(state) = self.diff.views.get(&view_id) {
            let endpoint = |id: DocumentId, fallback: &str| {
                self.documents[&id]
                    .git_revision
                    .as_ref()
                    .map(|revision| {
                        let short = revision
                            .commit
                            .as_ref()
                            .map(|id| id.chars().take(8).collect::<String>());
                        match short {
                            Some(short) => format!("{}@{}", revision.git_ref, short),
                            None if id == state.base_doc_id => {
                                format!("{} (empty tree)", revision.git_ref)
                            }
                            None => revision.git_ref.clone(),
                        }
                    })
                    .unwrap_or_else(|| fallback.to_string())
            };
            let role = if state.source == crate::diff_view::DiffViewSource::Buffers {
                format!("DIFF {}", state.git_ref)
            } else if state.is_split() && view_id == state.base_view_id {
                format!("BASE {}", endpoint(state.base_doc_id, &state.base_ref))
            } else {
                format!(
                    "{} vs {}",
                    endpoint(state.working_doc_id, "WORKTREE"),
                    endpoint(state.base_doc_id, &state.base_ref)
                )
            };
            return format!("[{}{}] ", if state.stale { "STALE " } else { "" }, role);
        }
        String::new()
    }
}

fn try_restore_indent(doc: &mut Document, view: &mut View) {
    use helix_core::{
        chars::char_is_whitespace,
        line_ending::{line_end_char_index, str_is_line_ending},
        unicode::segmentation::UnicodeSegmentation,
        Operation, Transaction,
    };

    fn inserted_a_new_blank_line(changes: &[Operation], pos: usize, line_end_pos: usize) -> bool {
        if let [Operation::Retain(move_pos), Operation::Insert(ref inserted_str), Operation::Retain(_)] =
            changes
        {
            let mut graphemes = inserted_str.graphemes(true);
            move_pos + inserted_str.len() == pos
                && graphemes.next().is_some_and(str_is_line_ending)
                && graphemes.all(|g| g.chars().all(char_is_whitespace))
                && pos == line_end_pos // ensure no characters exists after current position
        } else {
            false
        }
    }

    let doc_changes = doc.changes().changes();
    let text = doc.text().slice(..);
    let range = doc.selection(view.id).primary();
    let pos = range.cursor(text);
    let line_end_pos = line_end_char_index(&text, range.cursor_line(text));

    if inserted_a_new_blank_line(doc_changes, pos, line_end_pos) {
        // Removes tailing whitespaces.
        let transaction =
            Transaction::change_by_selection(doc.text(), doc.selection(view.id), |range| {
                let line_start_pos = text.line_to_char(range.cursor_line(text));
                (line_start_pos, pos, None)
            });
        doc.apply(&transaction, view.id);
    }
}

#[derive(Default)]
pub struct CursorCache(Cell<Option<Option<Position>>>);

impl CursorCache {
    pub fn get(&self, view: &View, doc: &Document) -> Option<Position> {
        if let Some(pos) = self.0.get() {
            return pos;
        }

        let text = doc.text().slice(..);
        let cursor = doc.selection(view.id).primary().cursor(text);
        let res = view.screen_coords_at_pos(doc, text, cursor);
        self.set(res);
        res
    }

    pub fn set(&self, cursor_pos: Option<Position>) {
        self.0.set(Some(cursor_pos))
    }

    pub fn reset(&self) {
        self.0.set(None)
    }
}
