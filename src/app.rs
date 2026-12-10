use crate::blame_view::{BlameAction, BlameTab};
use crate::diff_view::{DiffAction, DiffSettings, DiffTab};
use crate::editor::{EditorAction, EditorTab};
use crate::git::{self, ChangedFile, Commit, DiffSpec, GrepHit, Repo, StatusEntry, WORKTREE};
use crate::review::{Comment, Review, Side};
use crate::util::{self, Palette};
use eframe::egui::{
    self, Align, FontId, Id, Key, KeyboardShortcut, Layout, Modifiers, RichText,
    ScrollArea, Ui, ViewportCommand,
};
use egui_extras::syntax_highlighting::CodeTheme;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

const LOG_LIMIT: usize = 1000;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum SideTab {
    Files,
    Changes,
    History,
    Compare,
    Search,
    Review,
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub recent: Vec<PathBuf>,
    pub dark: bool,
    pub split: bool,
    pub ignore_ws: bool,
    pub context: u32,
    pub font_size: f32,
    pub side: SideTab,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            recent: Vec::new(),
            dark: true,
            split: false,
            ignore_ws: false,
            context: 3,
            font_size: 13.0,
            side: SideTab::Changes,
        }
    }
}

enum Tab {
    Editor(EditorTab),
    Diff(DiffTab),
    Blame(BlameTab),
}

impl Tab {
    fn title(&self) -> String {
        match self {
            Tab::Editor(t) => t.title(),
            Tab::Diff(t) => t.title(),
            Tab::Blame(t) => t.title(),
        }
    }
    fn tooltip(&self) -> String {
        match self {
            Tab::Editor(t) => t.rel.clone(),
            Tab::Diff(t) => format!("{} ({})", t.spec.path(), t.spec.source_label()),
            Tab::Blame(t) => format!("blame {}", t.rel),
        }
    }
}

#[derive(Default)]
pub(crate) struct TreeNode {
    dirs: BTreeMap<String, TreeNode>,
    files: Vec<(String, String)>,
}

impl TreeNode {
    pub(crate) fn build(paths: &[String]) -> TreeNode {
        let mut root = TreeNode::default();
        for p in paths {
            let mut node = &mut root;
            let mut parts: Vec<&str> = p.split('/').collect();
            let name = parts.pop().unwrap_or_default();
            for d in parts {
                node = node.dirs.entry(d.to_string()).or_default();
            }
            node.files.push((name.to_string(), p.clone()));
        }
        root
    }
}

struct Composer {
    path: String,
    side: Side,
    line: u32,
    code: String,
    source: String,
    text: String,
    editing: Option<u64>,
    focus: bool,
}

enum Confirm {
    Discard { path: String, untracked: bool },
    CloseTab(usize),
    ClearReview,
    Quit,
}

/// Fuzzy matching for quick open and the file filter.
///
/// Paths are lowercased once per file list. Results are cached per query, and when the
/// query grows (the user typed another character) only the previous matches are re-scored.
#[derive(Default)]
pub(crate) struct FuzzyCache {
    generation: Option<u64>,
    lower: Vec<String>,
    name_start: Vec<usize>,
    last_query: Option<String>,
    candidates: Vec<usize>,
    hits: Vec<String>,
}

impl FuzzyCache {
    pub(crate) fn get(&mut self, files: &[String], generation: u64, query: &str, limit: usize) -> &[String] {
        if self.generation != Some(generation) || self.lower.len() != files.len() {
            self.lower = files.iter().map(|f| f.to_lowercase()).collect();
            self.name_start = self.lower.iter().map(|f| f.rfind('/').map(|i| i + 1).unwrap_or(0)).collect();
            self.generation = Some(generation);
            self.last_query = None;
        }
        let q: String = query.to_lowercase().chars().filter(|c| *c != ' ').collect();
        if self.last_query.as_deref() == Some(q.as_str()) {
            return &self.hits;
        }
        let narrowing = self.last_query.as_deref().is_some_and(|last| q.starts_with(last));
        let pool: Vec<usize> = if narrowing {
            std::mem::take(&mut self.candidates)
        } else {
            (0..files.len()).collect()
        };
        let mut scored: Vec<(i64, usize)> = pool
            .into_iter()
            .filter_map(|i| util::fuzzy_score_lower(&self.lower[i], self.name_start[i], &q).map(|s| (s, i)))
            .collect();
        self.candidates = scored.iter().map(|&(_, i)| i).collect();
        self.candidates.sort_unstable();
        if scored.len() > limit {
            scored.select_nth_unstable_by(limit, |a, b| b.0.cmp(&a.0));
            scored.truncate(limit);
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0));
        self.hits = scored.into_iter().map(|(_, i)| files[i].clone()).collect();
        self.last_query = Some(q);
        &self.hits
    }
}

struct QuickOpen {
    query: String,
    selected: usize,
    focus: bool,
}

/// Part of a background refresh. The file index is sent first so the tree and quick open
/// work immediately; git status (which can be slow on a cold cache) follows.
struct Snapshot {
    root: PathBuf,
    files: Option<(Vec<String>, TreeNode)>,
    status: Option<GitState>,
    done: bool,
}

struct GitState {
    branch: String,
    ahead_behind: Option<(u32, u32)>,
    status: Vec<StatusEntry>,
}

struct SelectedCommit {
    commit: Commit,
    details: String,
    files: Vec<ChangedFile>,
}

pub struct GlintApp {
    ctx: egui::Context,
    /// In-flight background refresh, and whether another one was requested meanwhile
    /// (`Some(true)` = full refresh including the file index).
    indexer: Option<mpsc::Receiver<Snapshot>>,
    index_queued: Option<bool>,
    /// Set when a folder was just opened: refresh git's stat cache before the first status.
    fresh_open: bool,
    search_rx: Option<mpsc::Receiver<Result<Vec<GrepHit>, String>>>,
    settings: Settings,
    root: Option<PathBuf>,
    repo: Option<Repo>,
    branch: String,
    ahead_behind: Option<(u32, u32)>,
    files: Vec<String>,
    /// Bumped whenever `files` is reloaded, to invalidate fuzzy caches.
    files_gen: u64,
    filter_cache: FuzzyCache,
    quick_cache: FuzzyCache,
    tree: TreeNode,
    file_filter: String,
    status: Vec<StatusEntry>,
    status_map: HashMap<String, char>,
    commits: Vec<Commit>,
    log_rev: String,
    log_file_only: bool,
    selected_commit: Option<SelectedCommit>,
    branches: Vec<String>,
    cmp_base: String,
    cmp_head: String,
    cmp_files: Vec<ChangedFile>,
    cmp_error: Option<String>,
    search_q: String,
    search_case: bool,
    search_results: Vec<GrepHit>,
    search_focus: bool,
    review: Review,
    viewed: HashSet<DiffSpec>,
    tabs: Vec<Tab>,
    active: usize,
    quick: Option<QuickOpen>,
    composer: Option<Composer>,
    confirm: Option<Confirm>,
    commit_msg: String,
    amend: bool,
    toast: Option<(String, f64, bool)>,
    was_focused: bool,
    title: String,
    allow_close: bool,
}

impl GlintApp {
    pub fn new(cc: &eframe::CreationContext<'_>, open: Option<PathBuf>) -> Self {
        let settings: Settings = cc
            .storage
            .and_then(|s| eframe::get_value(s, "glint-settings"))
            .unwrap_or_default();
        let mut app = GlintApp {
            ctx: cc.egui_ctx.clone(),
            indexer: None,
            index_queued: None,
            fresh_open: false,
            search_rx: None,
            settings,
            root: None,
            repo: None,
            branch: String::new(),
            ahead_behind: None,
            files: Vec::new(),
            files_gen: 0,
            filter_cache: FuzzyCache::default(),
            quick_cache: FuzzyCache::default(),
            tree: TreeNode::default(),
            file_filter: String::new(),
            status: Vec::new(),
            status_map: HashMap::new(),
            commits: Vec::new(),
            log_rev: "HEAD".into(),
            log_file_only: false,
            selected_commit: None,
            branches: Vec::new(),
            cmp_base: String::new(),
            cmp_head: "HEAD".into(),
            cmp_files: Vec::new(),
            cmp_error: None,
            search_q: String::new(),
            search_case: false,
            search_results: Vec::new(),
            search_focus: false,
            review: Review::default(),
            viewed: HashSet::new(),
            tabs: Vec::new(),
            active: 0,
            quick: None,
            composer: None,
            confirm: None,
            commit_msg: String::new(),
            amend: false,
            toast: None,
            was_focused: true,
            title: String::new(),
            allow_close: false,
        };
        if let Some(p) = open {
            app.open_folder(&p);
        }
        app
    }
}

// ---------------------------------------------------------------------------
// State changes
// ---------------------------------------------------------------------------
impl GlintApp {
    fn notify(&mut self, ctx: &egui::Context, msg: impl Into<String>, error: bool) {
        self.toast = Some((msg.into(), ctx.input(|i| i.time), error));
    }

    fn report<T>(&mut self, ctx: &egui::Context, r: Result<T, String>) -> Option<T> {
        match r {
            Ok(v) => Some(v),
            Err(e) => {
                self.notify(ctx, e, true);
                None
            }
        }
    }

    fn diff_settings(&self) -> DiffSettings {
        DiffSettings {
            split: self.settings.split,
            ignore_ws: self.settings.ignore_ws,
            context: self.settings.context,
        }
    }

    pub fn open_folder(&mut self, path: &Path) {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let path = if path.is_file() {
            path.parent().map(Path::to_path_buf).unwrap_or(path)
        } else {
            path
        };
        self.repo = Repo::discover(&path);
        let root = self.repo.as_ref().map(|r| r.root.clone()).unwrap_or(path);
        self.tabs.clear();
        self.active = 0;
        self.viewed.clear();
        // Drop any refresh still running for the previous folder.
        self.indexer = None;
        self.index_queued = None;
        self.fresh_open = true;
        self.search_rx = None;
        self.files.clear();
        self.tree = TreeNode::default();
        self.files_gen += 1;
        self.status.clear();
        self.status_map.clear();
        self.commits.clear();
        self.selected_commit = None;
        self.cmp_files.clear();
        self.search_results.clear();
        self.review = match &self.repo {
            Some(r) => Review::load(&r.root),
            None => Review::default(),
        };
        self.settings.recent.retain(|p| p != &root);
        self.settings.recent.insert(0, root.clone());
        self.settings.recent.truncate(12);
        self.root = Some(root);
        if let Some(r) = &self.repo {
            self.branches = r.branches();
            self.cmp_base = r.default_base();
            self.cmp_head = "HEAD".into();
            self.log_rev = "HEAD".into();
        }
        self.refresh_all();
    }

    fn refresh_all(&mut self) {
        self.request_refresh(true);
        self.refresh_log();
    }

    fn refresh_files(&mut self) {
        self.request_refresh(true);
    }

    fn refresh_status(&mut self) {
        self.request_refresh(false);
    }

    /// Refresh git state (and the file index if `full`) on a background thread so the UI
    /// never blocks, even on repositories with 100k files.
    fn request_refresh(&mut self, full: bool) {
        let Some(root) = self.root.clone() else { return };
        if self.indexer.is_some() {
            self.index_queued = Some(self.index_queued.unwrap_or(false) || full);
            return;
        }
        let repo = self.repo.clone();
        let ctx = self.ctx.clone();
        let fresh_open = std::mem::take(&mut self.fresh_open);
        let (tx, rx) = mpsc::channel();
        self.indexer = Some(rx);
        std::thread::spawn(move || {
            let send = |files, status, done| {
                let _ = tx.send(Snapshot { root: root.clone(), files, status, done });
                ctx.request_repaint();
            };
            if full {
                let files = match &repo {
                    Some(r) => r.list_files().unwrap_or_default(),
                    None => walk_dir(&root),
                };
                let tree = TreeNode::build(&files);
                send(Some((files, tree)), None, repo.is_none());
            }
            if let Some(r) = &repo {
                if fresh_open {
                    // Cheap when the cache is current; saves seconds when it isn't (fresh clones).
                    r.refresh_index();
                }
                let state = GitState {
                    branch: r.current_branch(),
                    ahead_behind: r.ahead_behind(),
                    status: r.status().unwrap_or_default(),
                };
                send(None, Some(state), true);
            } else if !full {
                send(None, None, true);
            }
        });
    }

    fn is_indexing(&self) -> bool {
        self.indexer.is_some()
    }

    fn poll_background(&mut self) {
        while let Some(rx) = &self.indexer {
            match rx.try_recv() {
                Ok(snap) => {
                    let done = snap.done;
                    if self.root.as_ref() == Some(&snap.root) {
                        self.apply_snapshot(snap);
                    }
                    if done {
                        self.indexer = None;
                        if let Some(full) = self.index_queued.take() {
                            self.request_refresh(full);
                        }
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => self.indexer = None,
            }
        }
        if let Some(rx) = &self.search_rx {
            match rx.try_recv() {
                Ok(r) => {
                    self.search_rx = None;
                    let ctx = self.ctx.clone();
                    if let Some(v) = self.report(&ctx, r) {
                        self.search_results = v;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.search_rx = None,
            }
        }
    }

    fn apply_snapshot(&mut self, snap: Snapshot) {
        if let Some((files, tree)) = snap.files {
            self.files = files;
            self.tree = tree;
            self.files_gen += 1;
        }
        let Some(repo) = self.repo.clone() else { return };
        let Some(state) = snap.status else { return };
        self.branch = state.branch;
        self.ahead_behind = state.ahead_behind;
        self.status = state.status;
        self.status_map = self
            .status
            .iter()
            .map(|s| {
                let c = if s.is_untracked() {
                    '?'
                } else if s.is_conflicted() {
                    'U'
                } else if s.y != ' ' {
                    s.y
                } else {
                    s.x
                };
                (s.path.clone(), c)
            })
            .collect();

        // Keep open tabs in sync with the working tree.
        let ignore_ws = self.settings.ignore_ws;
        let context = self.settings.context;
        for tab in &mut self.tabs {
            match tab {
                Tab::Editor(e) if e.rev.is_none() => {
                    e.reload_if_changed();
                    e.markers = repo.line_markers(&e.rel).into_iter().collect();
                }
                Tab::Diff(d) => {
                    let live = matches!(
                        &d.spec,
                        DiffSpec::Unstaged { .. } | DiffSpec::Staged { .. } | DiffSpec::Untracked { .. }
                    ) || matches!(&d.spec, DiffSpec::Range { head, .. } if head == WORKTREE);
                    if live {
                        if let Ok(nd) = repo.diff(&d.spec, ignore_ws, context) {
                            if !same_diff(&nd, &d.diff) {
                                d.set_result(Ok(nd));
                                d.set_sources(repo.file_versions(&d.spec));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn refresh_log(&mut self) {
        let Some(repo) = &self.repo else { return };
        let path = if self.log_file_only { self.active_path() } else { None };
        self.commits = repo.log(&self.log_rev, path.as_deref(), LOG_LIMIT).unwrap_or_default();
    }

    fn active_path(&self) -> Option<String> {
        self.tabs.get(self.active).map(|t| match t {
            Tab::Editor(e) => e.rel.clone(),
            Tab::Diff(d) => d.spec.path().to_string(),
            Tab::Blame(b) => b.rel.clone(),
        })
    }

    fn push_tab(&mut self, tab: Tab) {
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
    }

    fn open_file(&mut self, ctx: &egui::Context, rel: &str, line: Option<usize>) {
        if let Some(i) = self
            .tabs
            .iter()
            .position(|t| matches!(t, Tab::Editor(e) if e.rel == rel && e.rev.is_none()))
        {
            self.active = i;
            if let Tab::Editor(e) = &mut self.tabs[i] {
                e.goto_line = line;
            }
            return;
        }
        let Some(root) = &self.root else { return };
        let abs = root.join(rel);
        match std::fs::read(&abs) {
            Ok(bytes) => {
                if bytes.iter().take(8000).any(|&b| b == 0) {
                    self.notify(ctx, format!("{rel} looks like a binary file"), true);
                    return;
                }
                let text = String::from_utf8_lossy(&bytes).into_owned();
                let mut tab = EditorTab::new(abs, rel.to_string(), text, None);
                if let Some(r) = &self.repo {
                    tab.markers = r.line_markers(rel).into_iter().collect();
                }
                tab.goto_line = line;
                self.push_tab(Tab::Editor(tab));
            }
            Err(e) => self.notify(ctx, format!("{rel}: {e}"), true),
        }
    }

    fn open_file_at_rev(&mut self, ctx: &egui::Context, rel: &str, rev: &str, line: Option<usize>) {
        if let Some(i) = self.tabs.iter().position(
            |t| matches!(t, Tab::Editor(e) if e.rel == rel && e.rev.as_deref() == Some(rev)),
        ) {
            self.active = i;
            return;
        }
        let Some(repo) = self.repo.clone() else { return };
        if let Some(text) = self.report(ctx, repo.show_file(rev, rel)) {
            let mut tab = EditorTab::new(repo.root.join(rel), rel.to_string(), text, Some(rev.to_string()));
            tab.goto_line = line;
            self.push_tab(Tab::Editor(tab));
        }
    }

    fn open_blame(&mut self, rel: &str, rev: Option<String>, line: Option<usize>) {
        let Some(repo) = self.repo.clone() else { return };
        let rev = rev.filter(|r| r != ":0");
        let mut tab = BlameTab::new(rel.to_string(), rev.clone(), repo.blame(rel, rev.as_deref()));
        tab.goto_line = line;
        if let Some(i) = self
            .tabs
            .iter()
            .position(|t| matches!(t, Tab::Blame(b) if b.rel == rel && b.rev == rev))
        {
            self.tabs[i] = Tab::Blame(tab);
            self.active = i;
        } else {
            self.push_tab(Tab::Blame(tab));
        }
    }

    /// Open a diff. Diffs opened from lists reuse the current "preview" tab so that
    /// stepping through a big change set doesn't leave dozens of tabs behind.
    fn open_diff(&mut self, spec: DiffSpec, nav: Vec<DiffSpec>) {
        let Some(repo) = self.repo.clone() else { return };
        let nav_idx = nav.iter().position(|s| s == &spec).unwrap_or(0);
        if let Some(i) = self
            .tabs
            .iter()
            .position(|t| matches!(t, Tab::Diff(d) if d.spec == spec))
        {
            self.active = i;
            if let Tab::Diff(d) = &mut self.tabs[i] {
                if !nav.is_empty() {
                    d.nav = nav;
                    d.nav_idx = nav_idx;
                }
            }
            return;
        }
        let result = repo.diff(&spec, self.settings.ignore_ws, self.settings.context);
        let sources = repo.file_versions(&spec);
        let mut tab = DiffTab::new(spec, result);
        tab.set_sources(sources);
        tab.nav = nav;
        tab.nav_idx = nav_idx;
        let preview = self
            .tabs
            .iter()
            .position(|t| matches!(t, Tab::Diff(d) if d.preview));
        match preview {
            Some(i) => {
                self.tabs[i] = Tab::Diff(tab);
                self.active = i;
            }
            None => self.push_tab(Tab::Diff(tab)),
        }
    }

    fn reload_active_diff(&mut self) {
        let Some(repo) = self.repo.clone() else { return };
        let (ws, ctxl) = (self.settings.ignore_ws, self.settings.context);
        if let Some(Tab::Diff(d)) = self.tabs.get_mut(self.active) {
            d.set_result(repo.diff(&d.spec, ws, ctxl));
            d.set_sources(repo.file_versions(&d.spec));
        }
    }

    fn nav_diff(&mut self, delta: isize) {
        let Some(Tab::Diff(d)) = self.tabs.get(self.active) else { return };
        let idx = d.nav_idx as isize + delta;
        if idx < 0 || idx as usize >= d.nav.len() {
            return;
        }
        let nav = d.nav.clone();
        let spec = nav[idx as usize].clone();
        let Some(repo) = self.repo.clone() else { return };
        // Navigation always happens in place, in the current tab.
        if let Some(Tab::Diff(d)) = self.tabs.get_mut(self.active) {
            d.spec = spec.clone();
            d.nav_idx = idx as usize;
            d.set_result(repo.diff(&spec, self.settings.ignore_ws, self.settings.context));
            d.set_sources(repo.file_versions(&spec));
            let _ = nav;
        }
    }

    fn toggle_viewed(&mut self) {
        let Some(Tab::Diff(d)) = self.tabs.get(self.active) else { return };
        let spec = d.spec.clone();
        if self.viewed.remove(&spec) {
            return;
        }
        self.viewed.insert(spec);
        // Jump to the next unviewed file, like a code review tool would.
        let Some(Tab::Diff(d)) = self.tabs.get(self.active) else { return };
        let next = (d.nav_idx + 1..d.nav.len()).find(|&i| !self.viewed.contains(&d.nav[i]));
        if let Some(n) = next {
            self.nav_diff(n as isize - d.nav_idx as isize);
        }
    }

    fn close_tab(&mut self, i: usize, force: bool) {
        if i >= self.tabs.len() {
            return;
        }
        if !force && matches!(&self.tabs[i], Tab::Editor(e) if e.dirty) {
            self.confirm = Some(Confirm::CloseTab(i));
            return;
        }
        self.tabs.remove(i);
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len().saturating_sub(1);
        } else if self.active > i {
            self.active -= 1;
        }
    }

    fn save_active(&mut self, ctx: &egui::Context) {
        let repo = self.repo.clone();
        let Some(Tab::Editor(e)) = self.tabs.get_mut(self.active) else { return };
        if e.readonly() {
            return;
        }
        let r = e.save();
        let rel = e.rel.clone();
        if let Some(repo) = &repo {
            e.markers = repo.line_markers(&rel).into_iter().collect();
        }
        if self.report(ctx, r).is_some() {
            self.notify(ctx, format!("Saved {rel}"), false);
            self.refresh_status();
        }
    }

    fn show_commit(&mut self, ctx: &egui::Context, sha: &str) {
        let Some(repo) = self.repo.clone() else { return };
        let commit = self
            .commits
            .iter()
            .find(|c| c.sha == sha)
            .cloned()
            .or_else(|| repo.log(sha, None, 1).ok().and_then(|mut v| v.pop()));
        let Some(commit) = commit else {
            self.notify(ctx, format!("commit {sha} not found"), true);
            return;
        };
        let details = repo.commit_details(&commit.sha).unwrap_or_default();
        let files = repo.commit_files(&commit.sha).unwrap_or_default();
        self.selected_commit = Some(SelectedCommit { commit, details, files });
        self.settings.side = SideTab::History;
    }

    fn run_compare(&mut self) {
        let Some(repo) = self.repo.clone() else { return };
        match repo.range_files(self.cmp_base.trim(), self.cmp_head.trim()) {
            Ok(f) => {
                self.cmp_files = f;
                self.cmp_error = None;
            }
            Err(e) => {
                self.cmp_files.clear();
                self.cmp_error = Some(e);
            }
        }
    }

    fn run_search(&mut self, ctx: &egui::Context) {
        let Some(repo) = self.repo.clone() else {
            self.notify(ctx, "Search needs a git repository", true);
            return;
        };
        if self.search_q.is_empty() {
            self.search_results.clear();
            return;
        }
        let (q, ignore_case, ctx2) = (self.search_q.clone(), !self.search_case, ctx.clone());
        let (tx, rx) = mpsc::channel();
        self.search_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(repo.grep(&q, ignore_case));
            ctx2.request_repaint();
        });
    }

    fn git_action(&mut self, ctx: &egui::Context, r: Result<(), String>) {
        self.report(ctx, r);
        self.refresh_status();
    }

    fn do_commit(&mut self, ctx: &egui::Context) {
        let Some(repo) = self.repo.clone() else { return };
        if self.commit_msg.trim().is_empty() {
            self.notify(ctx, "Write a commit message first", true);
            return;
        }
        let r = repo.commit(&self.commit_msg, self.amend);
        if let Some(summary) = self.report(ctx, r) {
            self.notify(ctx, summary, false);
            self.commit_msg.clear();
            self.amend = false;
            self.refresh_all();
        }
    }

    fn start_comment(&mut self, path: String, side: Side, line: u32, code: String, source: String) {
        let existing = self.review.for_line(&path, &side, line).next().cloned();
        self.composer = Some(Composer {
            text: existing.as_ref().map(|c| c.body.clone()).unwrap_or_default(),
            editing: existing.map(|c| c.id),
            path,
            side,
            line,
            code,
            source,
            focus: true,
        });
    }
}

fn same_diff(a: &git::FileDiff, b: &git::FileDiff) -> bool {
    a.hunks.len() == b.hunks.len()
        && a.hunks.iter().zip(&b.hunks).all(|(x, y)| {
            x.header == y.header
                && x.lines.len() == y.lines.len()
                && x.lines.iter().zip(&y.lines).all(|(l, m)| {
                    l.kind == m.kind && util::expand_tabs(&l.text) == m.text
                })
        })
}

/// File listing for folders that aren't git repositories.
pub(crate) fn walk_dir(root: &Path) -> Vec<String> {
    const SKIP: &[&str] = &["node_modules", "target", ".git", "dist", "build", "__pycache__", ".venv"];
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') && name != ".github" {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if !SKIP.contains(&name.as_str()) {
                    stack.push(e.path());
                }
            } else if ft.is_file() {
                if let Ok(rel) = e.path().strip_prefix(root) {
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
            if out.len() > 50_000 {
                return out;
            }
        }
    }
    out.sort();
    out
}

// ---------------------------------------------------------------------------
// UI
// ---------------------------------------------------------------------------

/// A row in a file list: colored status letter, path, optional action buttons on the right.
/// Returns (row clicked, index of action button clicked).
fn file_row(
    ui: &mut Ui,
    pal: &Palette,
    status: char,
    path: &str,
    old_path: Option<&str>,
    viewed: bool,
    selected: bool,
    buttons: &[(&str, &str)],
) -> (bool, Option<usize>) {
    let mut clicked_btn = None;
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(RichText::new(status.to_string()).monospace().strong().color(pal.status_color(status)));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            for (i, (icon, tip)) in buttons.iter().enumerate().rev() {
                if ui.small_button(*icon).on_hover_text(*tip).clicked() {
                    clicked_btn = Some(i);
                }
            }
            if viewed {
                ui.label(RichText::new("✔").color(pal.added_strong)).on_hover_text("Viewed");
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                let name = util::file_name(path);
                let dir = &path[..path.len() - name.len()];
                let mut job = egui::text::LayoutJob::default();
                let base = ui.visuals().text_color();
                let weak = ui.visuals().weak_text_color();
                let font = egui::TextStyle::Body.resolve(ui.style());
                job.append(name, 0.0, egui::TextFormat::simple(font.clone(), if viewed { weak } else { base }));
                if !dir.is_empty() {
                    job.append(&format!("  {}", dir.trim_end_matches('/')), 0.0, egui::TextFormat::simple(FontId::proportional(font.size * 0.85), weak));
                }
                let mut resp = ui
                    .add(egui::Button::selectable(selected, job).truncate())
                    .on_hover_text(match old_path {
                        Some(o) => format!("{o} → {path}"),
                        None => path.to_string(),
                    });
                resp = resp.interact(egui::Sense::click());
                if resp.clicked() {
                    clicked = true;
                }
            });
        });
    });
    (clicked, clicked_btn)
}

impl GlintApp {
    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let sc = |m: Modifiers, k: Key| KeyboardShortcut::new(m, k);
        let cmd = Modifiers::COMMAND;
        let cmd_shift = Modifiers::COMMAND | Modifiers::SHIFT;
        let consume = |s: KeyboardShortcut| ctx.input_mut(|i| i.consume_shortcut(&s));

        if consume(sc(cmd_shift, Key::F)) {
            self.settings.side = SideTab::Search;
            self.search_focus = true;
        }
        if consume(sc(cmd, Key::F)) {
            if let Some(Tab::Editor(e)) = self.tabs.get_mut(self.active) {
                e.open_find();
            }
        }
        if consume(sc(cmd, Key::P)) && !self.files.is_empty() {
            self.quick = Some(QuickOpen { query: String::new(), selected: 0, focus: true });
        }
        if consume(sc(cmd, Key::O)) {
            self.pick_folder();
        }
        if consume(sc(cmd, Key::S)) {
            self.save_active(ctx);
        }
        if consume(sc(cmd, Key::W)) {
            self.close_tab(self.active, false);
        }
        if consume(sc(cmd_shift, Key::Tab)) && !self.tabs.is_empty() {
            self.active = (self.active + self.tabs.len() - 1) % self.tabs.len();
        }
        if consume(sc(cmd, Key::Tab)) && !self.tabs.is_empty() {
            self.active = (self.active + 1) % self.tabs.len();
        }
        if consume(sc(Modifiers::NONE, Key::F5)) {
            self.refresh_all();
            self.notify(ctx, "Refreshed", false);
        }
        if matches!(self.tabs.get(self.active), Some(Tab::Diff(_))) {
            if consume(sc(Modifiers::ALT, Key::ArrowDown)) {
                self.nav_diff(1);
            }
            if consume(sc(Modifiers::ALT, Key::ArrowUp)) {
                self.nav_diff(-1);
            }
            if consume(sc(Modifiers::ALT, Key::V)) {
                self.toggle_viewed();
            }
            let row_h = ctx.fonts_mut(|f| f.row_height(&self.code_font())).ceil() + 2.0;
            let split = self.settings.split;
            if consume(sc(Modifiers::ALT, Key::N)) {
                if let Some(Tab::Diff(d)) = self.tabs.get_mut(self.active) {
                    d.jump_hunk(true, split, row_h);
                }
            }
            if consume(sc(Modifiers::ALT, Key::P)) {
                if let Some(Tab::Diff(d)) = self.tabs.get_mut(self.active) {
                    d.jump_hunk(false, split, row_h);
                }
            }
        }
    }

    fn code_font(&self) -> FontId {
        FontId::monospace(self.settings.font_size)
    }

    fn pick_folder(&mut self) {
        let mut dlg = rfd::FileDialog::new().set_title("Open folder");
        if let Some(r) = &self.root {
            dlg = dlg.set_directory(r);
        }
        if let Some(p) = dlg.pick_folder() {
            self.open_folder(&p);
        }
    }

    fn menu_bar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.button("Open folder…  (Ctrl+O)").clicked() {
                    ui.close();
                    self.pick_folder();
                }
                ui.menu_button("Open recent", |ui| {
                    let recent = self.settings.recent.clone();
                    if recent.is_empty() {
                        ui.label("Nothing yet");
                    }
                    for p in recent {
                        if ui.button(p.display().to_string()).clicked() {
                            ui.close();
                            self.open_folder(&p);
                        }
                    }
                });
                if ui.button("Quick open…  (Ctrl+P)").clicked() {
                    ui.close();
                    self.quick = Some(QuickOpen { query: String::new(), selected: 0, focus: true });
                }
                ui.separator();
                if ui.button("Save  (Ctrl+S)").clicked() {
                    ui.close();
                    self.save_active(&ctx);
                }
                if ui.button("Close tab  (Ctrl+W)").clicked() {
                    ui.close();
                    self.close_tab(self.active, false);
                }
                ui.separator();
                if ui.button("Quit").clicked() {
                    ui.close();
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            });
            ui.menu_button("View", |ui| {
                if ui.checkbox(&mut self.settings.dark, "Dark theme").clicked() {
                    ui.close();
                }
                ui.checkbox(&mut self.settings.split, "Side-by-side diffs");
                if ui.checkbox(&mut self.settings.ignore_ws, "Ignore whitespace in diffs").changed() {
                    self.reload_active_diff();
                }
                ui.horizontal(|ui| {
                    ui.label("Code font size");
                    ui.add(egui::Slider::new(&mut self.settings.font_size, 9.0..=24.0).step_by(1.0));
                });
                ui.label(RichText::new("Ctrl +/- zooms the whole UI").weak());
            });
            ui.menu_button("Git", |ui| {
                let has_repo = self.repo.is_some();
                if ui.add_enabled(has_repo, egui::Button::new("Refresh  (F5)")).clicked() {
                    ui.close();
                    self.refresh_all();
                }
                if ui.add_enabled(has_repo, egui::Button::new("Review my branch")).on_hover_text("Compare the default branch with the working tree").clicked() {
                    ui.close();
                    if let Some(r) = &self.repo {
                        self.cmp_base = r.default_base();
                    }
                    self.cmp_head = WORKTREE.into();
                    self.settings.side = SideTab::Compare;
                    self.run_compare();
                }
                if ui.add_enabled(has_repo, egui::Button::new("Clear 'viewed' marks")).clicked() {
                    ui.close();
                    self.viewed.clear();
                }
            });
            ui.menu_button("Help", |ui| {
                ui.label(RichText::new("Keyboard shortcuts").strong());
                egui::Grid::new("keys").striped(true).show(ui, |ui| {
                    for (k, d) in [
                        ("Ctrl+P", "Quick open file"),
                        ("Ctrl+O", "Open folder"),
                        ("Ctrl+S", "Save"),
                        ("Ctrl+W", "Close tab"),
                        ("Ctrl+Tab", "Next tab"),
                        ("Ctrl+F", "Find in file"),
                        ("Ctrl+Shift+F", "Search in repository"),
                        ("F5", "Refresh git state"),
                        ("Alt+↓ / Alt+↑", "Next / previous file in diff"),
                        ("Alt+N / Alt+P", "Next / previous hunk"),
                        ("Alt+V", "Mark viewed, go to next file"),
                        ("Click line number", "Comment on a diff line"),
                        ("Double-click line", "Open file at that line"),
                    ] {
                        ui.label(RichText::new(k).monospace());
                        ui.label(d);
                        ui.end_row();
                    }
                });
            });
        });
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        let pal = Palette::new(self.settings.dark);
        ui.horizontal(|ui| {
            if let Some(root) = &self.root {
                ui.label(RichText::new(root.display().to_string()).weak());
            }
            if self.is_indexing() {
                ui.spinner();
                ui.label(RichText::new("Indexing…").weak());
            } else if self.root.is_some() {
                ui.label(RichText::new(format!("{} files", self.files.len())).weak());
            }
            if self.repo.is_some() {
                ui.separator();
                ui.label(format!("{} {}", egui::special_emojis::GIT, self.branch));
                if let Some((a, b)) = self.ahead_behind {
                    if a + b > 0 {
                        ui.label(RichText::new(format!("↑{a} ↓{b}")).weak());
                    }
                }
                let changes = self.status.len();
                if changes > 0 {
                    ui.label(RichText::new(format!("{changes} changed")).color(pal.modified));
                }
                let open = self.review.comments.iter().filter(|c| !c.resolved).count();
                if open > 0 {
                    ui.label(RichText::new(format!("💬 {open}")).color(pal.comment));
                }
            }
            if let Some((msg, t, err)) = &self.toast {
                let now = ui.input(|i| i.time);
                if now - t < 5.0 {
                    ui.separator();
                    let c = if *err { pal.removed_strong } else { pal.added_strong };
                    ui.label(RichText::new(msg).color(c));
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
                }
            }
        });
    }

    fn sidebar(&mut self, ui: &mut Ui) {
        let pal = Palette::new(self.settings.dark);
        ui.horizontal_wrapped(|ui| {
            let has_repo = self.repo.is_some();
            let n_changes = self.status.len();
            let n_comments = self.review.comments.len();
            for (tab, label, needs_repo) in [
                (SideTab::Files, "Files".to_string(), false),
                (SideTab::Changes, if n_changes > 0 { format!("Changes {n_changes}") } else { "Changes".into() }, true),
                (SideTab::History, "History".into(), true),
                (SideTab::Compare, "Compare".into(), true),
                (SideTab::Search, "Search".into(), true),
                (SideTab::Review, if n_comments > 0 { format!("Review {n_comments}") } else { "Review".into() }, true),
            ] {
                if needs_repo && !has_repo {
                    continue;
                }
                ui.selectable_value(&mut self.settings.side, tab, label);
            }
        });
        ui.separator();
        match self.settings.side {
            SideTab::Files => self.files_panel(ui, &pal),
            SideTab::Changes => self.changes_panel(ui, &pal),
            SideTab::History => self.history_panel(ui, &pal),
            SideTab::Compare => self.compare_panel(ui, &pal),
            SideTab::Search => self.search_panel(ui, &pal),
            SideTab::Review => self.review_panel(ui, &pal),
        }
    }

    fn files_panel(&mut self, ui: &mut Ui, pal: &Palette) {
        ui.add(egui::TextEdit::singleline(&mut self.file_filter).hint_text("Filter files…").desired_width(f32::INFINITY));
        if self.files.is_empty() && self.is_indexing() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Indexing files…");
            });
        }
        let mut open: Option<String> = None;
        ScrollArea::both().auto_shrink(false).show(ui, |ui| {
            if self.file_filter.trim().is_empty() {
                fn node_ui(ui: &mut Ui, node: &TreeNode, prefix: &str, status: &HashMap<String, char>, pal: &Palette, open: &mut Option<String>) {
                    for (name, child) in &node.dirs {
                        let path = format!("{prefix}{name}/");
                        let dirty = status.keys().any(|k| k.starts_with(&path));
                        let title = if dirty { RichText::new(format!("📁 {name}")).color(pal.modified) } else { RichText::new(format!("📁 {name}")) };
                        egui::CollapsingHeader::new(title).id_salt(&path).show(ui, |ui| {
                            node_ui(ui, child, &path, status, pal, open);
                        });
                    }
                    for (name, full) in &node.files {
                        let text = match status.get(full) {
                            Some(c) => RichText::new(format!("{name}  {c}")).color(pal.status_color(*c)),
                            None => RichText::new(name),
                        };
                        if ui.add(egui::Button::selectable(false, text)).clicked() {
                            *open = Some(full.clone());
                        }
                    }
                }
                node_ui(ui, &self.tree, "", &self.status_map, pal, &mut open);
            } else {
                let q = self.file_filter.trim().to_string();
                let hits = self.filter_cache.get(&self.files, self.files_gen, &q, 300);
                for f in hits {
                    if ui.add(egui::Button::selectable(false, RichText::new(f.as_str()).monospace())).clicked() {
                        open = Some(f.clone());
                    }
                }
            }
        });
        if let Some(f) = open {
            let ctx = ui.ctx().clone();
            self.open_file(&ctx, &f, None);
        }
    }

    fn changes_panel(&mut self, ui: &mut Ui, pal: &Palette) {
        let ctx = ui.ctx().clone();
        let Some(repo) = self.repo.clone() else { return };
        let staged: Vec<StatusEntry> = self.status.iter().filter(|s| s.has_staged()).cloned().collect();
        let unstaged: Vec<StatusEntry> = self.status.iter().filter(|s| s.has_unstaged()).cloned().collect();
        let untracked: Vec<StatusEntry> = self.status.iter().filter(|s| s.is_untracked()).cloned().collect();
        let active_spec = match self.tabs.get(self.active) {
            Some(Tab::Diff(d)) => Some(d.spec.clone()),
            _ => None,
        };

        // Commit box at the bottom.
        egui::Panel::bottom("commit-box").resizable(false).show(ui, |ui| {
            ui.add_space(4.0);
            ui.add(
                egui::TextEdit::multiline(&mut self.commit_msg)
                    .hint_text("Commit message")
                    .desired_rows(3)
                    .desired_width(f32::INFINITY),
            );
            ui.horizontal(|ui| {
                if ui.checkbox(&mut self.amend, "Amend").changed() && self.amend && self.commit_msg.is_empty() {
                    self.commit_msg = repo.last_commit_message();
                }
                let can = !staged.is_empty() || self.amend;
                let label = if self.amend { "Amend commit" } else { "Commit" };
                if ui
                    .add_enabled(can, egui::Button::new(format!("✔ {label}")))
                    .on_hover_text(format!("{label} {} staged file(s)  (Ctrl+Enter)", staged.len()))
                    .clicked()
                    || (can && ui.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::Enter))))
                {
                    self.do_commit(&ctx);
                }
            });
            ui.add_space(4.0);
        });

        ui.horizontal(|ui| {
            if ui.button("⟳").on_hover_text("Refresh (F5)").clicked() {
                self.refresh_all();
            }
            if ui.button("Stage all").clicked() {
                let r = repo.stage_all();
                self.git_action(&ctx, r);
            }
            if ui.add_enabled(!staged.is_empty(), egui::Button::new("Unstage all")).clicked() {
                let r = repo.unstage_all();
                self.git_action(&ctx, r);
            }
        });
        if self.status.is_empty() {
            ui.add_space(8.0);
            if self.is_indexing() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("Checking git status…").weak());
                });
            } else {
                ui.label(RichText::new("Working tree clean.").weak());
            }
            return;
        }

        let mut open: Option<(DiffSpec, Vec<DiffSpec>)> = None;
        let mut op: Option<(char, String)> = None;
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            let sections: [(&str, &Vec<StatusEntry>, u8); 3] =
                [("Staged", &staged, 0), ("Changes", &unstaged, 1), ("Untracked", &untracked, 2)];
            for (title, list, kind) in sections {
                if list.is_empty() {
                    continue;
                }
                let specs: Vec<DiffSpec> = list
                    .iter()
                    .map(|s| match kind {
                        0 => DiffSpec::Staged { path: s.path.clone() },
                        1 => DiffSpec::Unstaged { path: s.path.clone() },
                        _ => DiffSpec::Untracked { path: s.path.clone() },
                    })
                    .collect();
                egui::CollapsingHeader::new(RichText::new(format!("{title} ({})", list.len())).strong())
                    .id_salt(title)
                    .default_open(true)
                    .show(ui, |ui| {
                        for (s, spec) in list.iter().zip(&specs) {
                            let letter = match kind {
                                0 => s.x,
                                2 => '?',
                                _ if s.is_conflicted() => 'U',
                                _ => s.y,
                            };
                            let buttons: &[(&str, &str)] = match kind {
                                0 => &[("−", "Unstage")],
                                1 => &[("+", "Stage"), ("↩", "Discard changes")],
                                _ => &[("+", "Stage"), ("🗑", "Delete file")],
                            };
                            let (clicked, btn) = file_row(
                                ui,
                                pal,
                                letter,
                                &s.path,
                                s.orig_path.as_deref(),
                                self.viewed.contains(spec),
                                active_spec.as_ref() == Some(spec),
                                buttons,
                            );
                            if clicked {
                                open = Some((spec.clone(), specs.clone()));
                            }
                            match (kind, btn) {
                                (0, Some(0)) => op = Some(('u', s.path.clone())),
                                (_, Some(0)) => op = Some(('s', s.path.clone())),
                                (1, Some(1)) => op = Some(('d', s.path.clone())),
                                (2, Some(1)) => op = Some(('x', s.path.clone())),
                                _ => {}
                            }
                        }
                    });
            }
        });
        if let Some((spec, nav)) = open {
            self.open_diff(spec, nav);
        }
        match op {
            Some(('s', p)) => {
                let r = repo.stage(&p);
                self.git_action(&ctx, r);
            }
            Some(('u', p)) => {
                let r = repo.unstage(&p);
                self.git_action(&ctx, r);
            }
            Some(('d', p)) => self.confirm = Some(Confirm::Discard { path: p, untracked: false }),
            Some(('x', p)) => self.confirm = Some(Confirm::Discard { path: p, untracked: true }),
            _ => {}
        }
    }

    fn history_panel(&mut self, ui: &mut Ui, pal: &Palette) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            let r = ui.add(egui::TextEdit::singleline(&mut self.log_rev).hint_text("HEAD, branch, a..b").desired_width(150.0));
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            egui::ComboBox::from_id_salt("log-branch").width(20.0).selected_text("").show_ui(ui, |ui| {
                for b in self.branches.clone() {
                    if ui.selectable_label(self.log_rev == b, &b).clicked() {
                        self.log_rev = b;
                        self.refresh_log();
                    }
                }
            });
            if ui.button("Load").clicked() || enter {
                self.refresh_log();
            }
        });
        let label = match (self.log_file_only, self.active_path()) {
            (true, Some(p)) => format!("Only {}", util::file_name(&p)),
            _ => "Only the open file".into(),
        };
        if ui.checkbox(&mut self.log_file_only, label).changed() {
            self.refresh_log();
        }
        ui.separator();

        let selected_sha = self.selected_commit.as_ref().map(|c| c.commit.sha.clone());
        let mut pick: Option<String> = None;
        let list_h = if self.selected_commit.is_some() { ui.available_height() * 0.42 } else { ui.available_height() };
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
        ScrollArea::vertical()
            .id_salt("commits")
            .max_height(list_h)
            .auto_shrink([false, true])
            .show_rows(ui, row_h, self.commits.len(), |ui, range| {
                for c in &self.commits[range] {
                    let mut job = egui::text::LayoutJob::default();
                    job.append(&c.short, 0.0, egui::TextFormat::simple(FontId::monospace(12.0), pal.hunk_fg));
                    job.append(&format!("  {}", c.subject), 0.0, egui::TextFormat::simple(FontId::proportional(13.0), ui.visuals().text_color()));
                    if !c.refs.is_empty() {
                        job.append(&format!("  ({})", c.refs), 0.0, egui::TextFormat::simple(FontId::proportional(11.0), pal.comment));
                    }
                    let resp = ui
                        .add(egui::Button::selectable(selected_sha.as_deref() == Some(&c.sha), job).truncate())
                        .on_hover_text(format!("{}\n{} · {}\n\n{}", c.sha, c.author, c.date, c.subject));
                    if resp.clicked() {
                        pick = Some(c.sha.clone());
                    }
                }
            });
        if let Some(sha) = pick {
            self.show_commit(&ctx, &sha);
        }
        if self.commits.is_empty() {
            ui.label(RichText::new("No commits.").weak());
        }

        let Some(sel) = &self.selected_commit else { return };
        ui.separator();
        let sha = sel.commit.sha.clone();
        ui.horizontal(|ui| {
            ui.label(RichText::new(&sel.commit.short).monospace().strong());
            if ui.small_button("📋").on_hover_text("Copy SHA").clicked() {
                ctx.copy_text(sha.clone());
            }
            if ui.small_button("Compare from here").on_hover_text("Review everything since this commit (exclusive)").clicked() {
                self.cmp_base = format!("{sha}^");
                self.cmp_head = "HEAD".into();
            }
        });
        let details = sel.details.clone();
        let files = sel.files.clone();
        ScrollArea::vertical().id_salt("commit-msg").max_height(110.0).show(ui, |ui| {
            ui.label(RichText::new(details.trim_end()).monospace().size(11.5));
        });
        ui.separator();
        let specs: Vec<DiffSpec> = files
            .iter()
            .map(|f| DiffSpec::Commit { sha: sha.clone(), path: f.path.clone(), old_path: f.old_path.clone() })
            .collect();
        let viewed_n = specs.iter().filter(|s| self.viewed.contains(s)).count();
        ui.label(RichText::new(format!("{} files · {viewed_n} viewed", files.len())).weak());
        let active_spec = match self.tabs.get(self.active) {
            Some(Tab::Diff(d)) => Some(d.spec.clone()),
            _ => None,
        };
        let mut open = None;
        ScrollArea::vertical().id_salt("commit-files").auto_shrink(false).show(ui, |ui| {
            for (f, spec) in files.iter().zip(&specs) {
                let (clicked, _) = file_row(ui, pal, f.status, &f.path, f.old_path.as_deref(), self.viewed.contains(spec), active_spec.as_ref() == Some(spec), &[]);
                if clicked {
                    open = Some(spec.clone());
                }
            }
        });
        if let Some(s) = open {
            self.open_diff(s, specs);
        }
    }

    fn compare_panel(&mut self, ui: &mut Ui, pal: &Palette) {
        let branches = self.branches.clone();
        let mut run = false;
        let field_w = (ui.available_width() - 90.0).max(120.0);
        ui.horizontal(|ui| {
            ui.add_sized([36.0, 20.0], egui::Label::new("Base"));
            ui.add_sized([field_w, 20.0], egui::TextEdit::singleline(&mut self.cmp_base));
            egui::ComboBox::from_id_salt("cmp-base").width(20.0).selected_text("").show_ui(ui, |ui| {
                for b in &branches {
                    if ui.selectable_value(&mut self.cmp_base, b.clone(), b).clicked() {
                        run = true;
                    }
                }
            });
        });
        ui.horizontal(|ui| {
            ui.add_sized([36.0, 20.0], egui::Label::new("Head"));
            ui.add_sized([field_w, 20.0], egui::TextEdit::singleline(&mut self.cmp_head));
            egui::ComboBox::from_id_salt("cmp-head").width(20.0).selected_text("").show_ui(ui, |ui| {
                let mut opts = vec![WORKTREE.to_string(), "HEAD".to_string()];
                opts.extend(branches.iter().cloned());
                for b in opts {
                    if ui.selectable_value(&mut self.cmp_head, b.clone(), &b).clicked() {
                        run = true;
                    }
                }
            });
        });
        ui.horizontal(|ui| {
            if ui.button("Compare").clicked() {
                run = true;
            }
            if ui.button("Swap").clicked() && self.cmp_head != WORKTREE {
                std::mem::swap(&mut self.cmp_base, &mut self.cmp_head);
                run = true;
            }
        });
        ui.label(RichText::new("Shows changes on head since it branched from base (base...head).").weak().size(11.0));
        if run {
            self.run_compare();
        }
        if let Some(e) = &self.cmp_error {
            ui.colored_label(pal.removed_strong, e);
        }
        ui.separator();
        if self.cmp_files.is_empty() {
            ui.label(RichText::new("No files to show.").weak());
            return;
        }
        let (base, head) = (self.cmp_base.trim().to_string(), self.cmp_head.trim().to_string());
        let specs: Vec<DiffSpec> = self
            .cmp_files
            .iter()
            .map(|f| DiffSpec::Range { base: base.clone(), head: head.clone(), path: f.path.clone(), old_path: f.old_path.clone() })
            .collect();
        let viewed_n = specs.iter().filter(|s| self.viewed.contains(s)).count();
        ui.add(egui::ProgressBar::new(viewed_n as f32 / specs.len() as f32).text(format!("{viewed_n}/{} files viewed", specs.len())));
        let active_spec = match self.tabs.get(self.active) {
            Some(Tab::Diff(d)) => Some(d.spec.clone()),
            _ => None,
        };
        let mut open = None;
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for (f, spec) in self.cmp_files.iter().zip(&specs) {
                let (clicked, _) = file_row(ui, pal, f.status, &f.path, f.old_path.as_deref(), self.viewed.contains(spec), active_spec.as_ref() == Some(spec), &[]);
                if clicked {
                    open = Some(spec.clone());
                }
            }
        });
        if let Some(s) = open {
            self.open_diff(s, specs);
        }
    }

    fn search_panel(&mut self, ui: &mut Ui, pal: &Palette) {
        let ctx = ui.ctx().clone();
        let mut go = false;
        ui.horizontal(|ui| {
            let r = ui.add(egui::TextEdit::singleline(&mut self.search_q).hint_text("Search repository…").desired_width(ui.available_width() - 30.0));
            if self.search_focus {
                r.request_focus();
                self.search_focus = false;
            }
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                go = true;
            }
            if ui.button("🔍").clicked() {
                go = true;
            }
        });
        ui.checkbox(&mut self.search_case, "Match case");
        if go {
            self.run_search(&ctx);
        }
        ui.separator();
        if self.search_rx.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Searching…");
            });
        } else if !self.search_results.is_empty() {
            let shown = self.search_results.len().min(3000);
            let more = if shown < self.search_results.len() { format!(" (showing first {shown})") } else { String::new() };
            ui.label(RichText::new(format!("{} matches{more}", self.search_results.len())).weak());
        }
        let mut open = None;
        ScrollArea::both().auto_shrink(false).show(ui, |ui| {
            let mut last = "";
            for h in self.search_results.iter().take(3000) {
                if h.path != last {
                    ui.add_space(4.0);
                    ui.label(RichText::new(&h.path).strong().color(pal.modified));
                    last = &h.path;
                }
                let text = format!("{:>5}  {}", h.line, h.text.trim());
                if ui.add(egui::Button::selectable(false, RichText::new(text).monospace().size(12.0))).clicked() {
                    open = Some((h.path.clone(), h.line));
                }
            }
        });
        if let Some((p, l)) = open {
            self.open_file(&ctx, &p, Some(l as usize));
        }
    }

    fn review_panel(&mut self, ui: &mut Ui, pal: &Palette) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            if ui.add_enabled(!self.review.comments.is_empty(), egui::Button::new("📋 Copy Markdown")).clicked() {
                ctx.copy_text(self.review.to_markdown());
                self.notify(&ctx, "Review copied to clipboard", false);
            }
            if ui.add_enabled(!self.review.comments.is_empty(), egui::Button::new("💾 Export…")).clicked() {
                if let Some(p) = rfd::FileDialog::new().set_file_name("review.md").save_file() {
                    let r = std::fs::write(&p, self.review.to_markdown()).map_err(|e| e.to_string());
                    if self.report(&ctx, r).is_some() {
                        self.notify(&ctx, format!("Exported to {}", p.display()), false);
                    }
                }
            }
            if ui.add_enabled(!self.review.comments.is_empty(), egui::Button::new("Clear")).clicked() {
                self.confirm = Some(Confirm::ClearReview);
            }
        });
        ui.label(RichText::new("Click a line number in a diff to comment. Notes are stored in .git/glint-review.json.").weak().size(11.0));
        ui.separator();
        let mut comments = self.review.comments.clone();
        comments.sort_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)));
        let mut delete = None;
        let mut edit = None;
        let mut toggle = None;
        let mut open = None;
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for c in &comments {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let loc = format!("{}:{}{}", c.path, c.line, if c.side == Side::Old { " (old)" } else { "" });
                        if ui.link(RichText::new(loc).monospace().size(12.0)).clicked() {
                            open = Some(c.clone());
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("🗑").on_hover_text("Delete").clicked() {
                                delete = Some(c.id);
                            }
                            if ui.small_button("✏").on_hover_text("Edit").clicked() {
                                edit = Some(c.clone());
                            }
                            let mut r = c.resolved;
                            if ui.checkbox(&mut r, "").on_hover_text("Resolved").changed() {
                                toggle = Some(c.id);
                            }
                        });
                    });
                    ui.label(RichText::new(c.code.trim()).monospace().size(11.0).weak());
                    let body = RichText::new(&c.body);
                    ui.label(if c.resolved { body.strikethrough().weak() } else { body.color(ui.visuals().text_color()) });
                    ui.label(RichText::new(&c.source).size(10.0).color(pal.hunk_fg));
                });
            }
        });
        if let Some(id) = delete {
            self.review.remove(id);
        }
        if let Some(id) = toggle {
            if let Some(c) = self.review.comments.iter_mut().find(|c| c.id == id) {
                c.resolved = !c.resolved;
            }
            self.review.save();
        }
        if let Some(c) = edit {
            self.start_comment(c.path, c.side, c.line, c.code, c.source);
        }
        if let Some(c) = open {
            if c.side == Side::New {
                self.open_file(&ctx, &c.path, Some(c.line as usize));
            } else {
                self.notify(&ctx, "That comment is on a removed line", false);
            }
        }
    }

    fn tab_bar(&mut self, ui: &mut Ui) {
        let mut close = None;
        let mut pin = None;
        ScrollArea::horizontal().id_salt("tabs").show(ui, |ui| {
            ui.horizontal(|ui| {
                for (i, t) in self.tabs.iter().enumerate() {
                    let mut title = RichText::new(t.title());
                    if matches!(t, Tab::Diff(d) if d.preview) {
                        title = title.italics();
                    }
                    let resp = ui.selectable_label(i == self.active, title).on_hover_text(t.tooltip());
                    if resp.clicked() {
                        self.active = i;
                    }
                    if resp.double_clicked() {
                        pin = Some(i);
                    }
                    if resp.middle_clicked() {
                        close = Some(i);
                    }
                    if ui.small_button("×").clicked() {
                        close = Some(i);
                    }
                    ui.add_space(6.0);
                }
            });
        });
        if let Some(i) = pin {
            if let Some(Tab::Diff(d)) = self.tabs.get_mut(i) {
                d.preview = false;
            }
        }
        if let Some(i) = close {
            self.close_tab(i, false);
        }
    }

    fn center(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        if self.root.is_none() {
            self.welcome(ui);
            return;
        }
        if self.tabs.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("Pick a file on the left, or press Ctrl+P.\nUse Changes, History or Compare to review code.")
                        .weak()
                        .size(15.0),
                );
            });
            return;
        }
        self.tab_bar(ui);
        ui.separator();
        let font = self.code_font();
        let theme = CodeTheme::from_style(ui.style()).with_font_id(font.clone());
        let pal = Palette::new(self.settings.dark);
        let mut ds = self.diff_settings();
        let active = self.active.min(self.tabs.len() - 1);
        self.active = active;

        enum Act {
            Diff(DiffAction, DiffSpec),
            Editor(EditorAction, String, Option<String>, usize),
            Blame(BlameAction, String, Option<String>),
        }
        let act = match &mut self.tabs[active] {
            Tab::Editor(e) => {
                let a = e.ui(ui, &font, &theme, &pal);
                Act::Editor(a, e.rel.clone(), e.rev.clone(), e.cursor_line)
            }
            Tab::Diff(d) => {
                let viewed = self.viewed.contains(&d.spec);
                let a = d.ui(ui, &font, &theme, &pal, &mut ds, viewed, &self.review);
                Act::Diff(a, d.spec.clone())
            }
            Tab::Blame(b) => {
                let a = b.ui(ui, &font, &theme, &pal);
                Act::Blame(a, b.rel.clone(), b.rev.clone())
            }
        };
        self.settings.split = ds.split;
        self.settings.ignore_ws = ds.ignore_ws;
        self.settings.context = ds.context;

        match act {
            Act::Editor(a, rel, rev, line) => match a {
                EditorAction::None => {}
                EditorAction::Save => self.save_active(&ctx),
                EditorAction::Blame => self.open_blame(&rel, rev, Some(line)),
            },
            Act::Blame(a, rel, rev) => match a {
                BlameAction::None => {}
                BlameAction::ShowCommit(sha) => self.show_commit(&ctx, &sha),
                BlameAction::OpenFile(line) => match rev {
                    Some(r) => self.open_file_at_rev(&ctx, &rel, &r, Some(line as usize)),
                    None => self.open_file(&ctx, &rel, Some(line as usize)),
                },
            },
            Act::Diff(a, spec) => match a {
                DiffAction::None => {}
                DiffAction::Reload => self.reload_active_diff(),
                DiffAction::Nav(d) => self.nav_diff(d),
                DiffAction::ToggleViewed => self.toggle_viewed(),
                DiffAction::Pin => {
                    if let Some(Tab::Diff(d)) = self.tabs.get_mut(self.active) {
                        d.preview = false;
                    }
                }
                DiffAction::Comment { side, line, code } => {
                    self.start_comment(spec.path().to_string(), side, line, code, spec.source_label())
                }
                DiffAction::OpenFile { line } => match spec.new_rev() {
                    Some(rev) => self.open_file_at_rev(&ctx, spec.path(), &rev, Some(line as usize)),
                    None => self.open_file(&ctx, spec.path(), Some(line as usize)),
                },
                DiffAction::Blame => self.open_blame(spec.path(), spec.new_rev(), None),
            },
        }
    }

    fn welcome(&mut self, ui: &mut Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.2);
            ui.heading(RichText::new("Glint").size(34.0).strong());
            ui.label(RichText::new("a lightweight editor for reviewing code").weak());
            ui.add_space(20.0);
            if ui.button(RichText::new("📂  Open folder…").size(16.0)).clicked() {
                self.pick_folder();
            }
            ui.add_space(16.0);
            let recent = self.settings.recent.clone();
            if !recent.is_empty() {
                ui.label(RichText::new("Recent").strong());
                for p in recent.into_iter().filter(|p| p.exists()) {
                    if ui.link(p.display().to_string()).clicked() {
                        self.open_folder(&p);
                    }
                }
            }
        });
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        // Quick open
        let mut open_file = None;
        if let Some(q) = &mut self.quick {
            let mut close = false;
            let modal = egui::Modal::new(Id::unique("glint-quick-open")).show(ctx, |ui| {
                ui.set_width(560.0);
                let r = ui.add(egui::TextEdit::singleline(&mut q.query).hint_text("Go to file…").desired_width(f32::INFINITY));
                if q.focus {
                    r.request_focus();
                    if r.has_focus() {
                        q.focus = false;
                    }
                }
                if r.changed() {
                    q.selected = 0;
                }
                let hits = self.quick_cache.get(&self.files, self.files_gen, &q.query, 40);
                let (down, up, enter, esc) = ui.input_mut(|i| {
                    (
                        i.consume_key(Modifiers::NONE, Key::ArrowDown),
                        i.consume_key(Modifiers::NONE, Key::ArrowUp),
                        i.key_pressed(Key::Enter),
                        i.key_pressed(Key::Escape),
                    )
                });
                if down && q.selected + 1 < hits.len() {
                    q.selected += 1;
                }
                if up && q.selected > 0 {
                    q.selected -= 1;
                }
                ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
                    for (i, f) in hits.iter().enumerate() {
                        let resp = ui.add(egui::Button::selectable(i == q.selected, RichText::new(f.as_str()).monospace()));
                        if i == q.selected && (up || down) {
                            resp.scroll_to_me(None);
                        }
                        if resp.clicked() {
                            open_file = Some(f.clone());
                        }
                    }
                });
                if enter {
                    if let Some(f) = hits.get(q.selected) {
                        open_file = Some(f.clone());
                    }
                }
                if esc {
                    close = true;
                }
            });
            if modal.should_close() || close || open_file.is_some() {
                self.quick = None;
            }
        }
        if let Some(f) = open_file {
            self.open_file(ctx, &f, None);
        }

        // Comment composer
        let mut save = None;
        let mut cancel = false;
        let mut remove = None;
        if let Some(c) = &mut self.composer {
            egui::Window::new("Review comment")
                .collapsible(false)
                .resizable(true)
                .default_width(460.0)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    let side = if c.side == Side::Old { " (old side)" } else { "" };
                    ui.label(RichText::new(format!("{}:{}{side}", c.path, c.line)).monospace().strong());
                    ui.label(RichText::new(c.code.trim()).monospace().weak());
                    let r = ui.add(egui::TextEdit::multiline(&mut c.text).desired_rows(5).desired_width(f32::INFINITY).hint_text("What should change here?"));
                    // Windows skip their first frame while sizing, so keep asking for focus
                    // until the text box actually has it.
                    if c.focus {
                        r.request_focus();
                        if r.has_focus() {
                            c.focus = false;
                        }
                    }
                    ui.horizontal(|ui| {
                        let submit = ui.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::Enter)));
                        if ui.button("Save  (Ctrl+Enter)").clicked() || submit {
                            save = Some(());
                        }
                        if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                            cancel = true;
                        }
                        if let Some(id) = c.editing {
                            if ui.button("🗑 Delete").clicked() {
                                remove = Some(id);
                            }
                        }
                    });
                });
        }
        if let Some(id) = remove {
            self.review.remove(id);
            self.composer = None;
        }
        if save.is_some() {
            if let Some(c) = self.composer.take() {
                if let Some(id) = c.editing {
                    self.review.remove(id);
                }
                if !c.text.trim().is_empty() {
                    self.review.add(Comment {
                        id: 0,
                        path: c.path,
                        side: c.side,
                        line: c.line,
                        source: c.source,
                        code: c.code,
                        body: c.text,
                        resolved: false,
                    });
                }
            }
        }
        if cancel {
            self.composer = None;
        }

        // Confirmations
        if let Some(confirm) = &self.confirm {
            let msg = match confirm {
                Confirm::Discard { path, untracked: false } => format!("Discard all unstaged changes to {path}?"),
                Confirm::Discard { path, untracked: true } => format!("Delete untracked file {path}?"),
                Confirm::CloseTab(_) => "This file has unsaved changes. Close it anyway?".into(),
                Confirm::ClearReview => "Delete all review comments?".into(),
                Confirm::Quit => "Some files have unsaved changes. Quit anyway?".into(),
            };
            let mut yes = false;
            let mut no = false;
            let m = egui::Modal::new(Id::unique("glint-confirm")).show(ctx, |ui| {
                ui.set_max_width(380.0);
                ui.label(msg);
                ui.label(RichText::new("This can't be undone.").weak());
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Yes").clicked() {
                        yes = true;
                    }
                    if ui.button("Cancel").clicked() {
                        no = true;
                    }
                });
            });
            if m.should_close() {
                no = true;
            }
            if yes {
                let c = self.confirm.take().unwrap();
                match c {
                    Confirm::Discard { path, untracked } => {
                        let r = if untracked {
                            let root = self.root.clone().unwrap_or_default();
                            std::fs::remove_file(root.join(&path)).map_err(|e| e.to_string())
                        } else {
                            self.repo.as_ref().map(|r| r.discard(&path)).unwrap_or(Ok(()))
                        };
                        self.git_action(ctx, r);
                        self.refresh_files();
                    }
                    Confirm::CloseTab(i) => self.close_tab(i, true),
                    Confirm::ClearReview => {
                        self.review.comments.clear();
                        self.review.save();
                    }
                    Confirm::Quit => {
                        self.allow_close = true;
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    }
                }
            } else if no {
                self.confirm = None;
            }
        }
    }
}

impl eframe::App for GlintApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_background();
        ctx.set_theme(if self.settings.dark { egui::Theme::Dark } else { egui::Theme::Light });

        // Refresh git state when the window regains focus (e.g. after using a terminal).
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        if focused && !self.was_focused && self.repo.is_some() {
            self.request_refresh(true);
        }
        self.was_focused = focused;

        if ctx.input(|i| i.viewport().close_requested())
            && !self.allow_close
            && self.tabs.iter().any(|t| matches!(t, Tab::Editor(e) if e.dirty))
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.confirm = Some(Confirm::Quit);
        }

        let title = match (&self.root, self.repo.is_some()) {
            (Some(r), true) => format!("{} ({}) — Glint", r.file_name().unwrap_or_default().to_string_lossy(), self.branch),
            (Some(r), false) => format!("{} — Glint", r.file_name().unwrap_or_default().to_string_lossy()),
            _ => "Glint".into(),
        };
        if title != self.title {
            ctx.send_viewport_cmd(ViewportCommand::Title(title.clone()));
            self.title = title;
        }

        if self.quick.is_none() && self.composer.is_none() && self.confirm.is_none() {
            self.handle_shortcuts(&ctx);
        }

        egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui));
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        if self.root.is_some() {
            egui::Panel::left("sidebar")
                .resizable(true)
                .default_size(320.0)
                .min_size(200.0)
                .show(ui, |ui| self.sidebar(ui));
        }
        egui::CentralPanel::default().show(ui, |ui| self.center(ui));
        self.dialogs(&ctx);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "glint-settings", &self.settings);
    }
}
