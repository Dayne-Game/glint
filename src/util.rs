use eframe::egui::{Color32, text::{ByteIndex, LayoutJob}};
use std::ops::Range;

/// Colors that depend on light/dark mode.
#[derive(Clone)]
pub struct Palette {
    pub added_bg: Color32,
    pub removed_bg: Color32,
    pub added_inline: Color32,
    pub removed_inline: Color32,
    pub added_strong: Color32,
    pub removed_strong: Color32,
    pub modified: Color32,
    pub hunk_bg: Color32,
    pub hunk_fg: Color32,
    pub empty_bg: Color32,
    pub flash: Color32,
    pub current_line: Color32,
    pub comment: Color32,
    pub conflict: Color32,
}

impl Palette {
    pub fn new(dark: bool) -> Self {
        let a = |r, g, b, a| Color32::from_rgba_unmultiplied(r, g, b, a);
        if dark {
            Palette {
                added_bg: a(46, 160, 67, 38),
                removed_bg: a(248, 81, 73, 38),
                added_inline: a(46, 160, 67, 110),
                removed_inline: a(248, 81, 73, 110),
                added_strong: Color32::from_rgb(63, 185, 80),
                removed_strong: Color32::from_rgb(248, 81, 73),
                modified: Color32::from_rgb(88, 166, 255),
                hunk_bg: a(56, 139, 253, 30),
                hunk_fg: Color32::from_rgb(140, 160, 200),
                empty_bg: a(128, 128, 128, 14),
                flash: a(255, 210, 0, 40),
                current_line: a(255, 255, 255, 12),
                comment: Color32::from_rgb(210, 153, 34),
                conflict: Color32::from_rgb(248, 81, 73),
            }
        } else {
            Palette {
                added_bg: a(46, 160, 67, 34),
                removed_bg: a(248, 81, 73, 30),
                added_inline: a(46, 160, 67, 90),
                removed_inline: a(248, 81, 73, 90),
                added_strong: Color32::from_rgb(26, 127, 55),
                removed_strong: Color32::from_rgb(207, 34, 46),
                modified: Color32::from_rgb(9, 105, 218),
                hunk_bg: a(84, 174, 255, 40),
                hunk_fg: Color32::from_rgb(80, 100, 140),
                empty_bg: a(128, 128, 128, 18),
                flash: a(255, 200, 0, 70),
                current_line: a(0, 0, 0, 12),
                comment: Color32::from_rgb(154, 103, 0),
                conflict: Color32::from_rgb(207, 34, 46),
            }
        }
    }

    pub fn status_color(&self, c: char) -> Color32 {
        match c {
            'A' | '?' => self.added_strong,
            'D' => self.removed_strong,
            'U' => self.conflict,
            'R' | 'C' => self.comment,
            _ => self.modified,
        }
    }
}

/// Map a file path to a syntect language token (extension or well known file name).
pub fn language_for(path: &str) -> String {
    let name = file_name(path);
    match name {
        "Makefile" | "makefile" | "GNUmakefile" => return "Makefile".into(),
        "Dockerfile" => return "Dockerfile".into(),
        "CMakeLists.txt" => return "cmake".into(),
        _ => {}
    }
    if name.ends_with(".blade.php") {
        return "blade".into();
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "mts" | "cts" => "ts".into(),
        "jsx" | "mjs" | "cjs" => "js".into(),
        "yml" => "yaml".into(),
        "h" | "hpp" | "hh" => "cpp".into(),
        "kt" | "kts" => "java".into(),
        "svelte" => "html".into(),
        "zsh" | "bash" | "env" => "sh".into(),
        e => e.to_string(),
    }
}

pub fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub fn short_rev(rev: &str) -> &str {
    if rev.len() == 40 && rev.chars().all(|c| c.is_ascii_hexdigit()) {
        &rev[..8]
    } else {
        rev
    }
}

pub fn char_to_byte(s: &str, ci: usize) -> usize {
    s.char_indices().nth(ci).map(|(b, _)| b).unwrap_or(s.len())
}

pub fn expand_tabs(s: &str) -> String {
    if s.contains('\t') {
        s.replace('\t', "    ")
    } else {
        s.to_string()
    }
}

/// Byte ranges that differ between two lines (common prefix/suffix trimmed).
/// Returns `None` when the lines are completely different (highlighting everything is noise).
pub fn inline_change(old: &str, new: &str) -> Option<(Range<usize>, Range<usize>)> {
    let prefix = old
        .char_indices()
        .zip(new.chars())
        .take_while(|((_, a), b)| a == b)
        .last()
        .map(|((i, c), _)| i + c.len_utf8())
        .unwrap_or(0);
    let o = &old[prefix..];
    let n = &new[prefix..];
    let suffix = o
        .chars()
        .rev()
        .zip(n.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum::<usize>();
    let suffix = suffix.min(o.len()).min(n.len());
    let common = prefix + suffix;
    let longest = old.len().max(new.len());
    if longest == 0 || common * 10 < longest * 3 {
        return None;
    }
    Some((prefix..old.len() - suffix, prefix..new.len() - suffix))
}

/// Paint a background color over a byte range of a layout job, splitting sections as needed.
pub fn apply_background(job: &mut LayoutJob, range: Range<usize>, color: Color32) {
    if range.is_empty() {
        return;
    }
    let mut out = Vec::with_capacity(job.sections.len() + 2);
    for s in job.sections.drain(..) {
        let r = s.byte_range.start.0..s.byte_range.end.0;
        let cuts = [r.start, range.start.clamp(r.start, r.end), range.end.clamp(r.start, r.end), r.end];
        for w in cuts.windows(2) {
            if w[0] >= w[1] {
                continue;
            }
            let mut piece = s.clone();
            piece.byte_range = ByteIndex(w[0])..ByteIndex(w[1]);
            if w[0] >= range.start && w[1] <= range.end {
                piece.format.background = color;
            }
            out.push(piece);
        }
    }
    job.sections = out;
}

/// Simple fuzzy matcher for quick-open: all query chars must appear in order.
/// Higher score is better; bonus for matches in the file name and consecutive runs.
#[cfg(test)]
pub fn fuzzy_score(path: &str, query: &str) -> Option<i64> {
    let lower = path.to_lowercase();
    let name_start = lower.rfind('/').map(|i| i + 1).unwrap_or(0);
    fuzzy_score_lower(&lower, name_start, &query.to_lowercase())
}

/// Fast path: `path` and `query` already lowercased; works on bytes (paths are nearly always ASCII).
pub fn fuzzy_score_lower(path: &str, name_start: usize, query: &str) -> Option<i64> {
    let p = path.as_bytes();
    let mut score = 0i64;
    let mut pi = 0;
    let mut last: Option<usize> = None;
    for &qc in query.as_bytes() {
        if qc == b' ' {
            continue;
        }
        let found = p[pi..].iter().position(|&c| c == qc)? + pi;
        score += 1;
        if found >= name_start {
            score += 3;
        }
        if last.is_some_and(|l| l + 1 == found) {
            score += 5;
        }
        if found == 0 || matches!(p[found - 1], b'/' | b'_' | b'-' | b'.') {
            score += 4;
        }
        last = Some(found);
        pi = found + 1;
    }
    Some(score * 100 - p.len() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline() {
        let (a, b) = inline_change("let x = foo(1);", "let x = foo(2);").unwrap();
        assert_eq!(a, 12..13);
        assert_eq!(b, 12..13);
        assert!(inline_change("abc", "xyz").is_none());
    }

    #[test]
    fn fuzzy() {
        assert!(fuzzy_score("src/main.rs", "mrs").is_some());
        assert!(fuzzy_score("src/main.rs", "zz").is_none());
        assert!(fuzzy_score("src/main.rs", "main").unwrap() > fuzzy_score("domain/x.rs", "main").unwrap());
    }

    #[test]
    fn langs() {
        assert_eq!(language_for("a/b/c.rs"), "rs");
        assert_eq!(language_for("Makefile"), "Makefile");
        assert_eq!(language_for("resources/views/users/index.blade.php"), "blade");
        assert_eq!(language_for("app/Models/User.php"), "php");
    }
}
