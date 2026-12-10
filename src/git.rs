//! Thin wrapper around the `git` command line.
//!
//! Glint shells out to the user's `git` instead of linking libgit2. That keeps the
//! binary small and guarantees that diffs, renames, `.gitattributes`, hooks and
//! config behave exactly like they do in the terminal.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub type GitResult<T> = Result<T, String>;

/// Special `head` value for compare mode meaning "the working tree".
pub const WORKTREE: &str = "(working tree)";

#[derive(Clone, Debug)]
pub struct Repo {
    pub root: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusEntry {
    pub path: String,
    pub orig_path: Option<String>,
    /// Index (staged) status letter.
    pub x: char,
    /// Worktree (unstaged) status letter.
    pub y: char,
}

impl StatusEntry {
    pub fn is_untracked(&self) -> bool {
        self.x == '?'
    }
    pub fn is_conflicted(&self) -> bool {
        matches!(
            (self.x, self.y),
            ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D')
        )
    }
    pub fn has_staged(&self) -> bool {
        !self.is_untracked() && !self.is_conflicted() && self.x != ' ' && self.x != '!'
    }
    pub fn has_unstaged(&self) -> bool {
        !self.is_untracked() && (self.is_conflicted() || self.y != ' ')
    }
}

#[derive(Clone, Debug)]
pub struct Commit {
    pub sha: String,
    pub short: String,
    pub author: String,
    pub date: String,
    pub subject: String,
    pub refs: String,
}

#[derive(Clone, Debug)]
pub struct ChangedFile {
    pub status: char,
    pub path: String,
    pub old_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DiffSpec {
    /// Working tree vs index.
    Unstaged { path: String },
    /// Index vs HEAD.
    Staged { path: String },
    /// A file git does not know about yet.
    Untracked { path: String },
    /// A single commit against its first parent.
    Commit {
        sha: String,
        path: String,
        old_path: Option<String>,
    },
    /// `base...head` (merge-base diff), or merge-base vs working tree when head is [`WORKTREE`].
    Range {
        base: String,
        head: String,
        path: String,
        old_path: Option<String>,
    },
}

impl DiffSpec {
    pub fn path(&self) -> &str {
        match self {
            DiffSpec::Unstaged { path }
            | DiffSpec::Staged { path }
            | DiffSpec::Untracked { path }
            | DiffSpec::Commit { path, .. }
            | DiffSpec::Range { path, .. } => path,
        }
    }

    pub fn old_path(&self) -> Option<&str> {
        match self {
            DiffSpec::Commit { old_path, .. } | DiffSpec::Range { old_path, .. } => {
                old_path.as_deref()
            }
            _ => None,
        }
    }

    /// Short human description of where the diff comes from.
    pub fn source_label(&self) -> String {
        match self {
            DiffSpec::Unstaged { .. } => "unstaged".into(),
            DiffSpec::Staged { .. } => "staged".into(),
            DiffSpec::Untracked { .. } => "untracked".into(),
            DiffSpec::Commit { sha, .. } => format!("commit {}", &sha[..sha.len().min(8)]),
            DiffSpec::Range { base, head, .. } => format!("{base}...{head}"),
        }
    }

    /// The revision whose version of the file is the "new" side, if it is not the working tree.
    pub fn new_rev(&self) -> Option<String> {
        match self {
            DiffSpec::Staged { .. } => Some(":0".into()), // index
            DiffSpec::Commit { sha, .. } => Some(sha.clone()),
            DiffSpec::Range { head, .. } if head != WORKTREE => Some(head.clone()),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
    /// "\ No newline at end of file"
    Meta,
}

#[derive(Clone, Debug)]
pub struct DiffLine {
    pub kind: LineKind,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct Hunk {
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, Default)]
pub struct FileDiff {
    pub hunks: Vec<Hunk>,
    pub binary: bool,
    /// Extra header info worth showing (renames, mode changes, new/deleted file).
    pub notes: Vec<String>,
}

impl FileDiff {
    pub fn stats(&self) -> (usize, usize) {
        let mut add = 0;
        let mut del = 0;
        for l in self.hunks.iter().flat_map(|h| &h.lines) {
            match l.kind {
                LineKind::Added => add += 1,
                LineKind::Removed => del += 1,
                _ => {}
            }
        }
        (add, del)
    }
}

#[derive(Clone, Debug)]
pub struct BlameLine {
    pub sha: String,
    pub author: String,
    pub date: String,
    pub summary: String,
    pub line_no: u32,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marker {
    Added,
    Modified,
    /// Lines were deleted just above this line.
    Deleted,
}

#[derive(Clone, Debug)]
pub struct GrepHit {
    pub path: String,
    pub line: u32,
    pub text: String,
}

impl Repo {
    pub fn discover(path: &Path) -> Option<Repo> {
        let out = git_command()
            .arg("-C")
            .arg(path)
            .args(["rev-parse", "--show-toplevel"])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Some(Repo {
            root: PathBuf::from(root),
        })
    }

    fn command(&self) -> Command {
        let mut c = git_command();
        c.arg("-C")
            .arg(&self.root)
            .args(["-c", "core.quotepath=off", "-c", "color.ui=never"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str], ok_codes: &[i32]) -> GitResult<String> {
        let out = self
            .command()
            .args(args)
            .output()
            .map_err(|e| format!("failed to run git: {e}"))?;
        let code = out.status.code().unwrap_or(-1);
        if ok_codes.contains(&code) {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(if err.is_empty() {
                format!("git {} exited with {code}", args.join(" "))
            } else {
                err
            })
        }
    }

    fn git(&self, args: &[&str]) -> GitResult<String> {
        self.run(args, &[0])
    }

    pub fn has_head(&self) -> bool {
        self.git(&["rev-parse", "--verify", "-q", "HEAD"]).is_ok()
    }

    pub fn current_branch(&self) -> String {
        match self.git(&["symbolic-ref", "--short", "-q", "HEAD"]) {
            Ok(b) if !b.trim().is_empty() => b.trim().to_string(),
            _ => self
                .git(&["rev-parse", "--short", "HEAD"])
                .map(|s| format!("detached @ {}", s.trim()))
                .unwrap_or_else(|_| "(no commits)".into()),
        }
    }

    /// Ahead/behind counts relative to the upstream branch, if one is configured.
    pub fn ahead_behind(&self) -> Option<(u32, u32)> {
        let out = self
            .git(&["rev-list", "--left-right", "--count", "HEAD...@{upstream}"])
            .ok()?;
        let mut it = out.split_whitespace().map(|n| n.parse::<u32>().unwrap_or(0));
        Some((it.next()?, it.next()?))
    }

    pub fn status(&self) -> GitResult<Vec<StatusEntry>> {
        let started = std::time::Instant::now();
        let out = self.git(&["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
        // Glint runs git with optional locks off so it never blocks your own git commands, but
        // that also stops `git status` from saving its refreshed stat cache. When the cache is
        // stale, every status re-reads file contents (1.4 s instead of 70 ms on large repos).
        // Refresh the cache explicitly in that case; it only takes the index lock briefly.
        if started.elapsed() > std::time::Duration::from_millis(150) {
            self.refresh_index();
        }
        Ok(parse_status(&out))
    }

    /// `git update-index --refresh`: update cached stat info so later status calls are fast.
    pub fn refresh_index(&self) {
        let _ = self
            .command()
            .env_remove("GIT_OPTIONAL_LOCKS")
            .args(["update-index", "-q", "--refresh"])
            .output();
    }

    /// Tracked + untracked (non-ignored) files, relative to the repo root.
    pub fn list_files(&self) -> GitResult<Vec<String>> {
        let out = self.git(&["ls-files", "-z", "-co", "--exclude-standard", "--deduplicate"])?;
        let mut files: Vec<String> = out
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        files.sort();
        files.dedup();
        Ok(files)
    }

    pub fn branches(&self) -> Vec<String> {
        self.git(&[
            "for-each-ref",
            "--format=%(refname:short)",
            "--sort=-committerdate",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ])
        .map(|s| {
            s.lines()
                .filter(|l| !l.is_empty() && !l.ends_with("/HEAD"))
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
    }

    /// Best guess at the branch a feature branch should be compared against.
    pub fn default_base(&self) -> String {
        if let Ok(s) = self.git(&["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"]) {
            let s = s.trim();
            if !s.is_empty() {
                return s.to_string();
            }
        }
        for cand in ["origin/main", "origin/master", "main", "master"] {
            if self.git(&["rev-parse", "--verify", "-q", cand]).is_ok() {
                return cand.to_string();
            }
        }
        "HEAD".into()
    }

    pub fn log(&self, rev: &str, path: Option<&str>, limit: usize) -> GitResult<Vec<Commit>> {
        if !self.has_head() {
            return Ok(Vec::new());
        }
        let n = format!("-n{limit}");
        let mut args = vec![
            "log",
            &n,
            "--date=short",
            "--format=%H%x1f%h%x1f%an%x1f%ad%x1f%s%x1f%D%x1e",
        ];
        let rev = if rev.trim().is_empty() { "HEAD" } else { rev.trim() };
        args.push(rev);
        if let Some(p) = path {
            args.extend(["--follow", "--", p]);
        }
        let out = self.git(&args)?;
        Ok(parse_log(&out))
    }

    /// Full commit header + message, as shown at the top of the commit view.
    pub fn commit_details(&self, sha: &str) -> GitResult<String> {
        self.git(&[
            "show",
            "-s",
            "--format=commit %H%nAuthor: %an <%ae>%nDate:   %ad%n%n%B",
            "--date=iso",
            sha,
        ])
    }

    pub fn commit_files(&self, sha: &str) -> GitResult<Vec<ChangedFile>> {
        let out = self.git(&[
            "show",
            "--format=",
            "--name-status",
            "-z",
            "-M",
            "--diff-merges=first-parent",
            sha,
        ])?;
        Ok(parse_name_status(&out))
    }

    pub fn range_files(&self, base: &str, head: &str) -> GitResult<Vec<ChangedFile>> {
        let out = if head == WORKTREE {
            let mut files = parse_name_status(&self.git(&[
                "diff",
                "--name-status",
                "-z",
                "-M",
                "--merge-base",
                base,
            ])?);
            // Untracked files are part of "my changes" too.
            for p in self
                .git(&["ls-files", "-z", "-o", "--exclude-standard"])?
                .split('\0')
                .filter(|s| !s.is_empty())
            {
                files.push(ChangedFile {
                    status: '?',
                    path: p.to_string(),
                    old_path: None,
                });
            }
            return Ok(files);
        } else {
            self.git(&[
                "diff",
                "--name-status",
                "-z",
                "-M",
                &format!("{base}...{head}"),
            ])?
        };
        Ok(parse_name_status(&out))
    }

    pub fn diff(&self, spec: &DiffSpec, ignore_ws: bool, context: u32) -> GitResult<FileDiff> {
        let ctx = format!("-U{context}");
        let mut args: Vec<String> = Vec::new();
        let mut ok_codes = vec![0];
        let ws = if ignore_ws { Some("-w".to_string()) } else { None };
        let paths = |path: &str, old: &Option<String>| {
            let mut v = vec!["--".to_string()];
            if let Some(o) = old {
                v.push(o.clone());
            }
            v.push(path.to_string());
            v
        };
        match spec {
            DiffSpec::Unstaged { path } => {
                args.extend(["diff".into(), ctx]);
                args.extend(ws);
                args.extend(["--".into(), path.clone()]);
            }
            DiffSpec::Staged { path } => {
                args.extend(["diff".into(), "--cached".into(), "-M".into(), ctx]);
                args.extend(ws);
                args.extend(["--".into(), path.clone()]);
            }
            DiffSpec::Untracked { path } => {
                ok_codes.push(1);
                args.extend(["diff".into(), "--no-index".into(), ctx]);
                args.extend(ws);
                args.extend(["--".into(), "/dev/null".into(), path.clone()]);
            }
            DiffSpec::Commit {
                sha,
                path,
                old_path,
            } => {
                args.extend([
                    "show".into(),
                    "--format=".into(),
                    "-M".into(),
                    "--diff-merges=first-parent".into(),
                    ctx,
                ]);
                args.extend(ws);
                args.push(sha.clone());
                args.extend(paths(path, old_path));
            }
            DiffSpec::Range {
                base,
                head,
                path,
                old_path,
            } => {
                if head == WORKTREE {
                    if !self.is_tracked_anywhere(path, base) {
                        return self.diff(&DiffSpec::Untracked { path: path.clone() }, ignore_ws, context);
                    }
                    args.extend(["diff".into(), "-M".into(), ctx]);
                    args.extend(ws);
                    args.extend(["--merge-base".into(), base.clone()]);
                } else {
                    args.extend(["diff".into(), "-M".into(), ctx]);
                    args.extend(ws);
                    args.push(format!("{base}...{head}"));
                }
                args.extend(paths(path, old_path));
            }
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self.run(&refs, &ok_codes)?;
        Ok(parse_diff(&out))
    }

    fn is_tracked_anywhere(&self, path: &str, base: &str) -> bool {
        self.git(&["ls-files", "--error-unmatch", "--", path]).is_ok()
            || self.git(&["cat-file", "-e", &format!("{base}:{path}")]).is_ok()
    }

    /// Change markers for the editor gutter: working tree vs HEAD.
    pub fn line_markers(&self, path: &str) -> Vec<(u32, Marker)> {
        let args: Vec<&str> = if self.has_head() {
            vec!["diff", "-U0", "HEAD", "--", path]
        } else {
            return Vec::new();
        };
        match self.git(&args) {
            Ok(out) => parse_markers(&out),
            Err(_) => Vec::new(),
        }
    }

    pub fn blame(&self, path: &str, rev: Option<&str>) -> GitResult<Vec<BlameLine>> {
        let mut args = vec!["blame", "--porcelain"];
        if let Some(r) = rev {
            args.push(r);
        }
        args.extend(["--", path]);
        let out = self.git(&args)?;
        Ok(parse_blame(&out))
    }

    pub fn merge_base(&self, a: &str, b: &str) -> Option<String> {
        self.git(&["merge-base", a, b]).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }

    /// Full contents of the old and new side of a diff (None when a side doesn't exist,
    /// e.g. added/deleted files). Used for context-aware syntax highlighting.
    pub fn file_versions(&self, spec: &DiffSpec) -> (Option<String>, Option<String>) {
        let show = |rev: &str, path: &str| self.show_file(rev, path).ok();
        let work = |path: &str| std::fs::read_to_string(self.root.join(path)).ok();
        match spec {
            // An empty rev means the index (`git show :path`).
            DiffSpec::Unstaged { path } => (show("", path), work(path)),
            DiffSpec::Staged { path } => (show("HEAD", path), show("", path)),
            DiffSpec::Untracked { path } => (None, work(path)),
            DiffSpec::Commit { sha, path, old_path } => (
                show(&format!("{sha}^"), old_path.as_deref().unwrap_or(path)),
                show(sha, path),
            ),
            DiffSpec::Range { base, head, path, old_path } => {
                let tip = if head == WORKTREE { "HEAD" } else { head.as_str() };
                let old = self
                    .merge_base(base, tip)
                    .and_then(|mb| show(&mb, old_path.as_deref().unwrap_or(path)));
                let new = if head == WORKTREE { work(path) } else { show(head, path) };
                (old, new)
            }
        }
    }

    pub fn show_file(&self, rev: &str, path: &str) -> GitResult<String> {
        self.git(&["show", &format!("{rev}:{path}")])
    }

    pub fn grep(&self, pattern: &str, ignore_case: bool) -> GitResult<Vec<GrepHit>> {
        let mut args = vec![
            "grep",
            "-n",
            "-I",
            "-z",
            "--untracked",
            "--no-color",
            "--fixed-strings",
        ];
        if ignore_case {
            args.push("-i");
        }
        args.extend(["-e", pattern]);
        // Exit code 1 means "no matches".
        let out = self.run(&args, &[0, 1])?;
        Ok(parse_grep(&out))
    }

    pub fn stage(&self, path: &str) -> GitResult<()> {
        self.git(&["add", "-A", "--", path]).map(|_| ())
    }

    pub fn stage_all(&self) -> GitResult<()> {
        self.git(&["add", "-A"]).map(|_| ())
    }

    pub fn unstage(&self, path: &str) -> GitResult<()> {
        if self.has_head() {
            self.git(&["reset", "-q", "HEAD", "--", path]).map(|_| ())
        } else {
            self.git(&["rm", "--cached", "-q", "--", path]).map(|_| ())
        }
    }

    pub fn unstage_all(&self) -> GitResult<()> {
        if self.has_head() {
            self.git(&["reset", "-q"]).map(|_| ())
        } else {
            self.git(&["rm", "-r", "--cached", "-q", "."]).map(|_| ())
        }
    }

    /// Throw away unstaged changes to a tracked file.
    pub fn discard(&self, path: &str) -> GitResult<()> {
        self.git(&["checkout", "--", path]).map(|_| ())
    }

    pub fn commit(&self, message: &str, amend: bool) -> GitResult<String> {
        let mut cmd = self.command();
        cmd.args(["commit", "-F", "-"]);
        if amend {
            cmd.arg("--amend");
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(message.as_bytes())
            .map_err(|e| e.to_string())?;
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or("").to_string())
        } else {
            let mut e = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if e.is_empty() {
                e = String::from_utf8_lossy(&out.stdout).trim().to_string();
            }
            Err(e)
        }
    }

    pub fn last_commit_message(&self) -> String {
        self.git(&["log", "-1", "--format=%B"]).unwrap_or_default().trim().to_string()
    }
}

/// A `git` command that doesn't pop up a console window on Windows.
fn git_command() -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new("git");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

// ---------------------------------------------------------------------------
// Parsers (pure functions, unit tested below)
// ---------------------------------------------------------------------------

pub fn parse_status(out: &str) -> Vec<StatusEntry> {
    let mut entries = Vec::new();
    let mut parts = out.split('\0').filter(|s| !s.is_empty());
    while let Some(rec) = parts.next() {
        if rec.len() < 4 {
            continue;
        }
        let mut chars = rec.chars();
        let x = chars.next().unwrap();
        let y = chars.next().unwrap();
        let path = rec[3..].to_string();
        let orig_path = if x == 'R' || x == 'C' {
            parts.next().map(String::from)
        } else {
            None
        };
        if x == '!' {
            continue;
        }
        entries.push(StatusEntry {
            path,
            orig_path,
            x,
            y,
        });
    }
    entries
}

pub fn parse_log(out: &str) -> Vec<Commit> {
    out.split('\x1e')
        .map(|r| r.trim_matches(['\n', '\r']))
        .filter(|r| !r.is_empty())
        .filter_map(|r| {
            let f: Vec<&str> = r.split('\x1f').collect();
            if f.len() < 5 {
                return None;
            }
            Some(Commit {
                sha: f[0].into(),
                short: f[1].into(),
                author: f[2].into(),
                date: f[3].into(),
                subject: f[4].into(),
                refs: f.get(5).copied().unwrap_or("").into(),
            })
        })
        .collect()
}

pub fn parse_name_status(out: &str) -> Vec<ChangedFile> {
    let mut files = Vec::new();
    let mut parts = out.split('\0').filter(|s| !s.is_empty());
    while let Some(code) = parts.next() {
        let status = code.chars().next().unwrap_or('M');
        if status == 'R' || status == 'C' {
            let old = parts.next().unwrap_or_default().to_string();
            let new = parts.next().unwrap_or_default().to_string();
            files.push(ChangedFile {
                status,
                path: new,
                old_path: Some(old),
            });
        } else if let Some(p) = parts.next() {
            files.push(ChangedFile {
                status,
                path: p.to_string(),
                old_path: None,
            });
        }
    }
    files
}

fn parse_range(s: &str) -> (u32, u32) {
    // "12,3" or "12"
    let mut it = s.split(',');
    let start = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let len = it.next().and_then(|v| v.parse().ok()).unwrap_or(1);
    (start, len)
}

/// Parse "@@ -a,b +c,d @@ ..." into ((a,b),(c,d)).
pub fn parse_hunk_header(line: &str) -> Option<((u32, u32), (u32, u32))> {
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let mut it = rest[..end].split(' ');
    let old = it.next()?.strip_prefix('-')?;
    let new = it.next()?.strip_prefix('+')?;
    Some((parse_range(old), parse_range(new)))
}

pub fn parse_diff(out: &str) -> FileDiff {
    let mut diff = FileDiff::default();
    let mut cur: Option<Hunk> = None;
    let (mut old_no, mut new_no) = (0u32, 0u32);
    for line in out.lines() {
        if line.starts_with("@@ ") {
            if let Some(h) = cur.take() {
                diff.hunks.push(h);
            }
            if let Some(((o, _), (n, _))) = parse_hunk_header(line) {
                old_no = o;
                new_no = n;
            }
            cur = Some(Hunk {
                header: line.to_string(),
                lines: Vec::new(),
            });
            continue;
        }
        let Some(h) = cur.as_mut() else {
            // File header area.
            if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
                diff.binary = true;
            } else if let Some(rest) = line
                .strip_prefix("rename from ")
                .map(|r| format!("renamed from {r}"))
                .or_else(|| line.strip_prefix("new file mode").map(|_| "new file".to_string()))
                .or_else(|| line.strip_prefix("deleted file mode").map(|_| "deleted file".to_string()))
                .or_else(|| line.strip_prefix("old mode ").map(|m| format!("mode changed from {m}")))
                .or_else(|| line.strip_prefix("similarity index ").map(|s| format!("similarity {s}")))
            {
                diff.notes.push(rest);
            }
            continue;
        };
        if line.starts_with("diff --git ") {
            // Next file (shouldn't happen for single-path diffs); stop to keep things simple.
            break;
        }
        let (kind, text) = match line.chars().next() {
            Some('+') => (LineKind::Added, &line[1..]),
            Some('-') => (LineKind::Removed, &line[1..]),
            Some(' ') => (LineKind::Context, &line[1..]),
            Some('\\') => (LineKind::Meta, line),
            None => (LineKind::Context, ""),
            _ => continue,
        };
        let (o, n) = match kind {
            LineKind::Added => {
                new_no += 1;
                (None, Some(new_no - 1))
            }
            LineKind::Removed => {
                old_no += 1;
                (Some(old_no - 1), None)
            }
            LineKind::Context => {
                old_no += 1;
                new_no += 1;
                (Some(old_no - 1), Some(new_no - 1))
            }
            LineKind::Meta => (None, None),
        };
        h.lines.push(DiffLine {
            kind,
            old_no: o,
            new_no: n,
            text: text.to_string(),
        });
    }
    if let Some(h) = cur.take() {
        diff.hunks.push(h);
    }
    diff
}

pub fn parse_markers(out: &str) -> Vec<(u32, Marker)> {
    let mut v = Vec::new();
    for line in out.lines() {
        if let Some(((_, old_len), (new_start, new_len))) = parse_hunk_header(line) {
            if new_len == 0 {
                v.push((new_start.max(1), Marker::Deleted));
            } else {
                let kind = if old_len == 0 {
                    Marker::Added
                } else {
                    Marker::Modified
                };
                for l in new_start..new_start + new_len {
                    v.push((l, kind));
                }
            }
        }
    }
    v
}

pub fn parse_blame(out: &str) -> Vec<BlameLine> {
    use std::collections::HashMap;
    #[derive(Default, Clone)]
    struct Info {
        author: String,
        time: i64,
        summary: String,
    }
    let mut infos: HashMap<String, Info> = HashMap::new();
    let mut lines = Vec::new();
    let mut cur_sha = String::new();
    let mut cur_line = 0u32;
    for l in out.lines() {
        if let Some(text) = l.strip_prefix('\t') {
            let info = infos.get(&cur_sha).cloned().unwrap_or_default();
            lines.push(BlameLine {
                sha: cur_sha.clone(),
                author: info.author,
                date: format_unix_date(info.time),
                summary: info.summary,
                line_no: cur_line,
                text: text.to_string(),
            });
            continue;
        }
        let mut it = l.splitn(2, ' ');
        let key = it.next().unwrap_or("");
        let val = it.next().unwrap_or("");
        if key.len() == 40 && key.chars().all(|c| c.is_ascii_hexdigit()) {
            cur_sha = key.to_string();
            let nums: Vec<u32> = val.split(' ').filter_map(|n| n.parse().ok()).collect();
            cur_line = nums.get(1).copied().unwrap_or(0);
            infos.entry(cur_sha.clone()).or_default();
            continue;
        }
        let info = infos.entry(cur_sha.clone()).or_default();
        match key {
            "author" => info.author = val.to_string(),
            "author-time" => info.time = val.parse().unwrap_or(0),
            "summary" => info.summary = val.to_string(),
            _ => {}
        }
    }
    lines
}

pub fn parse_grep(out: &str) -> Vec<GrepHit> {
    // With -z: path\0line\0text\n
    out.lines()
        .filter_map(|l| {
            let mut it = l.splitn(3, '\0');
            let path = it.next()?.to_string();
            let line = it.next()?.parse().ok()?;
            let text = it.next().unwrap_or("").to_string();
            Some(GrepHit { path, line, text })
        })
        .collect()
}

/// Format a unix timestamp as YYYY-MM-DD (UTC) without pulling in a date crate.
pub fn format_unix_date(ts: i64) -> String {
    if ts == 0 {
        return String::new();
    }
    let days = ts.div_euclid(86_400);
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_parsing() {
        let out = "M  src/a.rs\0 M b.txt\0?? new file.txt\0R  new.rs\0old.rs\0UU c.rs\0";
        let s = parse_status(out);
        assert_eq!(s.len(), 5);
        assert!(s[0].has_staged() && !s[0].has_unstaged());
        assert!(!s[1].has_staged() && s[1].has_unstaged());
        assert!(s[2].is_untracked());
        assert_eq!(s[2].path, "new file.txt");
        assert_eq!(s[3].orig_path.as_deref(), Some("old.rs"));
        assert!(s[4].is_conflicted() && s[4].has_unstaged() && !s[4].has_staged());
    }

    #[test]
    fn diff_parsing() {
        let out = "diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n@@ -1,3 +1,4 @@ fn main\n a\n-b\n+B\n+C\n c\n\\ No newline at end of file\n";
        let d = parse_diff(out);
        assert_eq!(d.hunks.len(), 1);
        let l = &d.hunks[0].lines;
        assert_eq!(l[0].old_no, Some(1));
        assert_eq!(l[1].kind, LineKind::Removed);
        assert_eq!(l[1].old_no, Some(2));
        assert_eq!(l[2].new_no, Some(2));
        assert_eq!(l[3].new_no, Some(3));
        assert_eq!((l[4].old_no, l[4].new_no), (Some(3), Some(4)));
        assert_eq!(l[5].kind, LineKind::Meta);
        assert_eq!(d.stats(), (2, 1));
    }

    #[test]
    fn hunk_header() {
        assert_eq!(parse_hunk_header("@@ -10 +12,0 @@"), Some(((10, 1), (12, 0))));
    }

    #[test]
    fn markers() {
        let out = "@@ -0,0 +1,2 @@\n+a\n+b\n@@ -5 +7 @@\n-x\n+y\n@@ -9,2 +10,0 @@\n";
        let m = parse_markers(out);
        assert_eq!(
            m,
            vec![
                (1, Marker::Added),
                (2, Marker::Added),
                (7, Marker::Modified),
                (10, Marker::Deleted)
            ]
        );
    }

    #[test]
    fn name_status() {
        let f = parse_name_status("M\0a.rs\0R087\0old.rs\0new.rs\0A\0b.rs\0");
        assert_eq!(f.len(), 3);
        assert_eq!(f[1].path, "new.rs");
        assert_eq!(f[1].old_path.as_deref(), Some("old.rs"));
    }

    #[test]
    fn dates() {
        assert_eq!(format_unix_date(1_700_000_000), "2023-11-14");
    }

    #[test]
    fn grep_parsing() {
        let h = parse_grep("src/a.rs\x0012\x00let x = 1;\n");
        assert_eq!(h[0].line, 12);
        assert_eq!(h[0].text, "let x = 1;");
    }
}
