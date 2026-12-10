//! `glint --bench [folder]`: time the operations Glint runs when opening, refreshing and
//! searching a repository, without opening a window.

use crate::app::{FuzzyCache, TreeNode, walk_dir};
use crate::git::Repo;
use std::path::Path;
use std::time::{Duration, Instant};

const RUNS: usize = 5;

fn time<T>(mut f: impl FnMut() -> T) -> (Duration, Duration, T) {
    let start = Instant::now();
    let mut out = f();
    let first = start.elapsed();
    let mut times = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        let t = Instant::now();
        out = f();
        times.push(t.elapsed());
    }
    times.sort();
    (first, times[RUNS / 2], out)
}

fn ms(d: Duration) -> String {
    format!("{:>9.1} ms", d.as_secs_f64() * 1000.0)
}

fn row(name: &str, first: Duration, median: Duration, note: impl AsRef<str>) {
    println!("{name:<38}{}{}   {}", ms(first), ms(median), note.as_ref());
}

pub fn run(path: &Path) {
    println!("Glint index benchmark: {}", path.display());
    println!("{:<38}{:>12}{:>12}", "operation", "first", "median");
    println!("{}", "-".repeat(80));

    let (f, m, repo) = time(|| Repo::discover(path));
    row("find repository root", f, m, "");
    let Some(repo) = repo else {
        let (f, m, files) = time(|| walk_dir(path));
        row("walk folder (not a git repo)", f, m, format!("{} files", files.len()));
        bench_files(&files);
        return;
    };

    let (f, m, files) = time(|| repo.list_files().unwrap_or_default());
    row("list files (git ls-files)", f, m, format!("{} files", files.len()));
    bench_files(&files);

    let t = Instant::now();
    repo.refresh_index();
    row("refresh git stat cache (on open)", t.elapsed(), t.elapsed(), "once per folder open, background");
    let (f, m, status) = time(|| repo.status().unwrap_or_default());
    row("git status", f, m, format!("{} changed", status.len()));
    let (f, m, b) = time(|| repo.branches());
    row("branches", f, m, format!("{} refs", b.len()));
    let (f, m, c) = time(|| repo.log("HEAD", None, 1000).unwrap_or_default());
    row("history (1000 commits)", f, m, format!("{} commits", c.len()));

    let (f, m, _) = time(|| {
        let _ = repo.current_branch();
        let _ = repo.ahead_behind();
        let _ = repo.status();
        let files = repo.list_files().unwrap_or_default();
        TreeNode::build(&files)
    });
    row("full refresh (background thread)", f, m, "on open, F5, window focus; UI never waits");

    for q in ["function", "TODO"] {
        let (f, m, hits) = time(|| repo.grep(q, true).unwrap_or_default());
        row(&format!("search \"{q}\" (git grep)"), f, m, format!("{} hits", hits.len()));
    }

    // Opening the largest text file in a diff/editor.
    if let Some((p, len)) = files
        .iter()
        .filter_map(|p| std::fs::metadata(repo.root.join(p)).ok().map(|m| (p, m.len())))
        .filter(|(p, len)| {
            let lang = crate::util::language_for(p);
            let ps = &crate::syntax::settings().ps;
            *len < 256 * 1024 && (ps.find_syntax_by_extension(&lang).is_some() || ps.find_syntax_by_name(&lang).is_some())
        })
        .max_by_key(|(_, l)| *l)
    {
        let text = std::fs::read_to_string(repo.root.join(p)).unwrap_or_default();
        let lang = crate::util::language_for(p);
        let font = eframe::egui::FontId::monospace(13.0);
        let (f, m, lines) = time(|| crate::syntax::Highlighter::lines(&text, &lang, &font, true));
        row("highlight largest file (<256 KB)", f, m, format!("{p} ({} KB, {} lines)", len / 1024, lines.len()));
    }
}

fn bench_files(files: &[String]) {
    let (f, m, _) = time(|| TreeNode::build(files));
    row("build file tree", f, m, "");
    // Quick open: typing a file name, one lookup per keystroke (as in the UI).
    let mut cache = FuzzyCache::default();
    let typed = "usercontroller";
    let (f, m, _) = time(|| {
        let mut n = cache.get(files, 1, "", 40).len(); // dialog opened
        for i in 1..=typed.len() {
            n = cache.get(files, 1, &typed[..i], 40).len();
        }
        n
    });
    let per_key = m / typed.len() as u32;
    row("quick open: type 14 chars", f, m, format!("{} per keystroke", ms(per_key).trim()));
}
