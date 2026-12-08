use crate::review::{
    agent::{ReviewAgent, ReviewAgentKind},
    session::ReviewSession,
    ReviewStore,
};
use crate::{
    editor::{DiffRange, MergeViewState},
    DocumentId, ViewId,
};
use helix_vcs::FileChange;
use std::{collections::HashMap, path::PathBuf, sync::Arc};

/// All diff/merge runtime state aggregated into one Editor field.
#[derive(Debug, Default)]
pub struct DiffSession {
    pub views: HashMap<ViewId, DiffViewState>,
    /// Registered diff pairs in MRU order (index 0 is most recent).
    /// Survives navigating away to plain buffers and switching between diff
    /// pairs; removed only when explicitly closed (`space m q` / picker
    /// delete), reset (`space m r`), or when a buffer-diff document is closed.
    pub pairs: Vec<DiffPair>,
    pub next_pair_id: u64,
    pub merge_views: HashMap<ViewId, MergeViewState>,
    pub range: Option<DiffRange>,
    pub split_view_override: Option<bool>,
    pub last_changed_file_selection: Option<PathBuf>,
    /// Last computed changed-file listing, kept so the changed-file picker
    /// (`space g`) can display instantly on reopen instead of re-scanning the
    /// repo every time. This is only a display seed: the picker always
    /// recomputes in the background and reconciles, so a stale cache can never
    /// produce a wrong result — only a brief out-of-date flash on a huge repo.
    pub changed_file_cache: Option<ChangedFileCache>,
    /// Incremented every time the changed-file picker opens. A background
    /// refresh captures the value at launch and only touches the picker if it
    /// still matches, so a slow refresh from an earlier invocation can't
    /// clobber a picker that was reopened in the meantime.
    pub changed_file_request: u64,
    /// Inline review threads. Lives here rather than per-document because a
    /// conversation outlives the buffer it is anchored in.
    pub reviews: ReviewStore,
    /// The worktree review conversations are kept for: the one Helix was
    /// started in. `None` until first asked for, `Some(None)` outside any
    /// repository. See [`crate::Editor::review_project`].
    pub project: Option<Option<PathBuf>>,
    /// The claimed review conversation, claimed by the first comment that is
    /// kept in it.
    pub session: Option<ReviewSession>,
    /// The checked-out branch's saved threads, loaded before any session was
    /// claimed, so that reopening Helix shows them straight away. Nothing is
    /// written back until a comment claims the session; if that claim lands on
    /// a different conversation, these threads are swapped out for its own.
    pub peeked: Option<PeekedReviews>,
    /// Whatever answers review comments. Spawned lazily on the first send, so
    /// merely commenting never starts a process.
    pub agent: Option<Box<dyn ReviewAgent>>,
    /// Which child to spawn. Starts from `editor.review-agent` (Claude by
    /// default); `:review-session [claude|grok|agy|codex]` overrides it. Changing
    /// it drops a running child so the next send starts the other one.
    pub agent_kind: ReviewAgentKind,
}

impl Drop for DiffSession {
    fn drop(&mut self) {
        // Give the name back on a clean exit, so the next editor on this branch
        // takes it rather than a `#2` suffix. A crash skips this, which is what
        // the liveness check in `claim` is for.
        if let Some(agent) = &mut self.agent {
            agent.shutdown();
        }
        if let Some(session) = &self.session {
            crate::review::session::release(session);
        }
    }
}

/// Which saved conversation [`DiffSession::peeked`] came from, and the ids its
/// threads were given in the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeekedReviews {
    /// The conversation a claim is expected to land on. Not claimed.
    pub session: ReviewSession,
    pub threads: Vec<crate::review::ThreadId>,
}

impl DiffSession {
    pub fn alloc_pair_id(&mut self) -> DiffPairId {
        self.next_pair_id += 1;
        DiffPairId(self.next_pair_id)
    }

    pub fn pair(&self, id: DiffPairId) -> Option<&DiffPair> {
        self.pairs.iter().find(|pair| pair.id == id)
    }

    pub fn pair_mut(&mut self, id: DiffPairId) -> Option<&mut DiffPair> {
        self.pairs.iter_mut().find(|pair| pair.id == id)
    }

    pub fn active_pair_id(&self, view_id: ViewId) -> Option<DiffPairId> {
        self.views.get(&view_id).and_then(|state| state.pair_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DiffPairId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffSide {
    Base,
    Working,
}

/// A first-class comparison pair tracked across plain-buffer jumps and
/// switches between multiple diff pairs in a single session.
#[derive(Debug, Clone)]
pub struct DiffPair {
    pub id: DiffPairId,
    pub state: DiffViewState,
    pub split: bool,
    pub active_side: DiffSide,
    pub base_cursor: Option<usize>,
    pub working_cursor: Option<usize>,
    pub last_used: std::time::Instant,
}

impl DiffPair {
    /// Maximum number of tracked diff pairs kept in the session registry.
    pub const LIMIT: usize = 32;

    /// Whether this pair represents the same logical comparison as `other`.
    pub fn matches_state(&self, other: &DiffViewState) -> bool {
        if self.state.source != other.source {
            return false;
        }
        match self.state.source {
            DiffViewSource::Buffers => {
                self.state.base_doc_id == other.base_doc_id
                    && self.state.working_doc_id == other.working_doc_id
            }
            DiffViewSource::Git => {
                self.state.base_path == other.base_path
                    && self.state.working_path == other.working_path
                    && self.state.base_ref == other.base_ref
                    && self.state.target_ref == other.target_ref
            }
        }
    }

    pub fn contains_doc(&self, doc_id: DocumentId) -> bool {
        self.state.base_doc_id == doc_id || self.state.working_doc_id == doc_id
    }
}

/// A changed-file listing cached together with the diff range it was computed
/// for, so the cache can be reused only when the range still matches.
#[derive(Debug)]
pub struct ChangedFileCache {
    pub cwd: PathBuf,
    pub base_ref: String,
    pub target_ref: Option<String>,
    /// Shared, not `Vec`: the listing is handed out as a picker seed (twice on
    /// the `:diff-files` path) and stored back on every refresh, so a plain
    /// `Vec` would deep-clone every `PathBuf` at each of those points.
    pub files: Arc<[FileChange]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffViewSource {
    Git,
    Buffers,
}

#[derive(Debug, Clone)]
pub struct DiffViewState {
    pub pair_id: Option<DiffPairId>,
    pub stale: bool,
    pub base_doc_id: DocumentId,
    pub working_doc_id: DocumentId,
    pub base_view_id: ViewId,
    pub working_view_id: ViewId,
    pub sync_scroll: bool,
    pub git_ref: String,
    pub source: DiffViewSource,
    /// Reopen recipe: paths and refs so :diff-toggle-split can rebuild the view.
    pub base_path: PathBuf,
    pub working_path: PathBuf,
    pub base_ref: String,
    pub target_ref: Option<String>,
    /// Branch/HEAD name when a working-tree Git comparison was opened, used to
    /// flag the comparison stale if the user switches branches.
    pub opened_branch: Option<String>,
    pub close_base_doc_on_close: bool,
    pub close_working_doc_on_close: bool,
}

impl DiffViewState {
    pub fn new(
        base_doc_id: DocumentId,
        working_doc_id: DocumentId,
        base_view_id: ViewId,
        working_view_id: ViewId,
        git_ref: String,
    ) -> Self {
        Self {
            pair_id: None,
            stale: false,
            base_doc_id,
            working_doc_id,
            base_view_id,
            working_view_id,
            sync_scroll: true,
            git_ref: git_ref.clone(),
            source: DiffViewSource::Git,
            base_path: PathBuf::new(),
            working_path: PathBuf::new(),
            base_ref: git_ref,
            target_ref: None,
            opened_branch: None,
            close_base_doc_on_close: false,
            close_working_doc_on_close: false,
        }
    }

    pub fn with_reopen(
        mut self,
        base_path: PathBuf,
        working_path: PathBuf,
        base_ref: String,
        target_ref: Option<String>,
    ) -> Self {
        self.base_path = base_path;
        self.working_path = working_path;
        self.base_ref = base_ref;
        self.target_ref = target_ref;
        self
    }

    pub fn with_buffer_reopen(mut self) -> Self {
        self.source = DiffViewSource::Buffers;
        self
    }

    pub fn close_base_doc_on_close(mut self) -> Self {
        self.close_base_doc_on_close = true;
        self
    }

    pub fn close_working_doc_on_close(mut self) -> Self {
        self.close_working_doc_on_close = true;
        self
    }

    pub fn contains_view(&self, view_id: ViewId) -> bool {
        self.base_view_id == view_id || self.working_view_id == view_id
    }

    pub fn paired_view(&self, view_id: ViewId) -> Option<ViewId> {
        if view_id == self.base_view_id {
            Some(self.working_view_id)
        } else if view_id == self.working_view_id {
            Some(self.base_view_id)
        } else {
            None
        }
    }

    pub fn is_base_view(&self, view_id: ViewId) -> bool {
        view_id == self.base_view_id
    }

    pub fn is_working_view(&self, view_id: ViewId) -> bool {
        view_id == self.working_view_id
    }

    /// The buffer `view_id` shows as its side of the diff: the base pane of a
    /// split shows the base, and the working pane, or the single pane, the
    /// working buffer.
    pub fn doc_in_view(&self, view_id: ViewId) -> DocumentId {
        if view_id == self.working_view_id {
            self.working_doc_id
        } else {
            self.base_doc_id
        }
    }

    /// True when this is a two-pane split. The default single-pane diff
    /// stores the same view id for both sides, so `is_base_view` would
    /// otherwise be true of the working document the user is reviewing.
    pub fn is_split(&self) -> bool {
        self.base_view_id != self.working_view_id
    }
}
