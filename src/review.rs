//! Review comments: notes attached to diff lines, persisted inside `.git/`
//! so they never show up as changes in the repository itself.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Side {
    Old,
    New,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Comment {
    pub id: u64,
    pub path: String,
    pub side: Side,
    pub line: u32,
    /// Where the comment was made (e.g. "commit abc123", "main...feature").
    pub source: String,
    /// The code line the comment refers to, kept for context in exports.
    pub code: String,
    pub body: String,
    #[serde(default)]
    pub resolved: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Review {
    pub comments: Vec<Comment>,
    #[serde(skip)]
    file: Option<PathBuf>,
    #[serde(default)]
    next_id: u64,
}

impl Review {
    pub fn load(repo_root: &Path) -> Review {
        let file = git_dir(repo_root).join("glint-review.json");
        let mut r: Review = std::fs::read_to_string(&file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        r.file = Some(file);
        r.next_id = r.next_id.max(r.comments.iter().map(|c| c.id + 1).max().unwrap_or(0));
        r
    }

    pub fn save(&self) {
        if let Some(f) = &self.file {
            if let Ok(s) = serde_json::to_string_pretty(self) {
                let _ = std::fs::write(f, s);
            }
        }
    }

    pub fn add(&mut self, mut c: Comment) {
        c.id = self.next_id;
        self.next_id += 1;
        self.comments.push(c);
        self.save();
    }

    pub fn remove(&mut self, id: u64) {
        self.comments.retain(|c| c.id != id);
        self.save();
    }

    pub fn for_line(&self, path: &str, side: &Side, line: u32) -> impl Iterator<Item = &Comment> {
        let side = side.clone();
        self.comments
            .iter()
            .filter(move |c| c.path == path && c.side == side && c.line == line)
    }

    pub fn to_markdown(&self) -> String {
        let mut out = String::from("# Review notes\n");
        let mut paths: Vec<&str> = self.comments.iter().map(|c| c.path.as_str()).collect();
        paths.sort();
        paths.dedup();
        for p in paths {
            out.push_str(&format!("\n## `{p}`\n"));
            let mut cs: Vec<&Comment> = self.comments.iter().filter(|c| c.path == p).collect();
            cs.sort_by_key(|c| c.line);
            for c in cs {
                let side = match c.side {
                    Side::Old => " (old)",
                    Side::New => "",
                };
                let done = if c.resolved { " ✅" } else { "" };
                out.push_str(&format!(
                    "\n**Line {}{side}** — _{}_{done}\n\n```\n{}\n```\n\n{}\n",
                    c.line,
                    c.source,
                    c.code.trim_end(),
                    c.body.trim()
                ));
            }
        }
        out
    }
}

/// Resolve the real git dir (handles worktrees where `.git` is a file).
fn git_dir(root: &Path) -> PathBuf {
    let dot = root.join(".git");
    if dot.is_file() {
        if let Ok(s) = std::fs::read_to_string(&dot) {
            if let Some(p) = s.trim().strip_prefix("gitdir:") {
                let p = PathBuf::from(p.trim());
                return if p.is_absolute() { p } else { root.join(p) };
            }
        }
    }
    dot
}
