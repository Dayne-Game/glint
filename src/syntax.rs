//! Syntax highlighting: syntect's default grammars plus bundled Vue, TypeScript and SCSS
//! (see `assets/syntaxes/README.md`).
//!
//! Diffs and blame show isolated lines, but languages like Vue and PHP need context
//! (is this line inside `<script>`, `<style>` or `<?php … ?>`?). [`highlight_lines`]
//! therefore highlights a whole file once and splits the result into per-line jobs.

use eframe::egui::{
    self, Color32, FontId, TextFormat,
    text::{ByteIndex, LayoutJob, LayoutSection},
};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use syntect::highlighting::{FontStyle, HighlightIterator, HighlightState};
use syntect::parsing::{ParseState, ScopeStack};
use syntect::util::LinesWithEndings;
use egui_extras::syntax_highlighting::{CodeTheme, SyntectSettings};
use std::sync::OnceLock;
use syntect::parsing::SyntaxSet;

/// syntect's default grammars plus the bundled ones, precompiled by `build.rs`.
pub fn syntax_set() -> SyntaxSet {
    syntect::dumps::from_binary(include_bytes!(concat!(env!("OUT_DIR"), "/syntaxes.packdump")))
}

pub fn settings() -> &'static SyntectSettings {
    static SETTINGS: OnceLock<SyntectSettings> = OnceLock::new();
    SETTINGS.get_or_init(|| SyntectSettings {
        ps: syntax_set(),
        ts: syntect::highlighting::ThemeSet::load_defaults(),
    })
}

/// Start building the syntax set in the background so the first file opens instantly.
pub fn warm_up() {
    std::thread::spawn(|| {
        let s = settings();
        // Grammars compile their regexes lazily; touch the common web ones now.
        let theme = &s.ts.themes["base16-mocha.dark"];
        for (ext, code) in [
            ("vue", "<template><div :a=\"b\">{{ c }}</div></template>\n<script setup lang=\"ts\">\nconst a: number = 1\n</script>\n<style lang=\"scss\">\n.a { b: $c; }\n</style>\n"),
            ("php", "<?php\nclass A { public function f(int $x): string { return \"$x\"; } }\n?>\n<div><?= $a ?></div>\n"),
            ("js", "export default { data() { return { a: 1 } } }\n"),
        ] {
            if let Some(syntax) = s.ps.find_syntax_by_extension(ext) {
                let mut h = syntect::easy::HighlightLines::new(syntax, theme);
                for line in syntect::util::LinesWithEndings::from(code) {
                    let _ = h.highlight_line(line, &s.ps);
                }
            }
        }
    });
}

/// Highlight a snippet (memoized per frame by egui).
pub fn highlight(ctx: &egui::Context, style: &egui::Style, theme: &CodeTheme, code: &str, lang: &str) -> LayoutJob {
    egui_extras::syntax_highlighting::highlight_with(ctx, style, theme, code, lang, settings())
}

/// Incremental syntax highlighter.
///
/// It caches syntect's parser state at the start and end of every line. After an edit, only the
/// edited lines are re-parsed, plus the lines after them until the parser state matches the
/// cached state again. Typing in a 5,000-line file therefore costs about the same as in a tiny one.
#[derive(Default)]
pub struct Highlighter {
    key: Option<(String, bool, u32)>,
    cache: Vec<CachedLine>,
    last: Option<(u64, LayoutJob)>,
    complete: bool,
}

/// Time spent highlighting per frame while a large file is first highlighted in the editor.
const FRAME_BUDGET: std::time::Duration = std::time::Duration::from_millis(12);

struct CachedLine {
    hash: u64,
    start: (ParseState, HighlightState),
    end: (ParseState, HighlightState),
    /// Byte ranges relative to the line start (including the trailing newline).
    sections: Vec<(Range<usize>, TextFormat)>,
}

/// How far ahead to look for a reusable cached line (handles inserted/deleted lines).
const LOOKAHEAD: usize = 64;

fn hash_str(s: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn theme_name(dark: bool) -> &'static str {
    // Same themes egui_extras' CodeTheme uses by default.
    if dark { "base16-mocha.dark" } else { "Solarized (light)" }
}

/// Files with more lines than this are highlighted on a background thread when first shown.
pub const SYNC_LINE_LIMIT: usize = 800;

pub fn line_count(text: &str) -> usize {
    text.bytes().filter(|&b| b == b'\n').count() + 1
}

/// Highlight per line on a background thread; the result arrives on the returned channel.
pub fn spawn_lines(
    ctx: &egui::Context,
    texts: Vec<Option<String>>,
    lang: String,
    font: FontId,
    dark: bool,
) -> std::sync::mpsc::Receiver<Vec<Vec<LayoutJob>>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let out = texts
            .iter()
            .map(|t| t.as_deref().map(|t| Highlighter::lines(t, &lang, &font, dark)).unwrap_or_default())
            .collect();
        let _ = tx.send(out);
        ctx.request_repaint();
    });
    rx
}

impl Highlighter {
    /// Re-highlight `text`, reusing cached lines where possible. Returns false if `lang` is unknown.
    /// With a `budget`, parsing stops once that much time has passed; the cache then only covers
    /// the start of the text and `self.complete` is false.
    fn update(&mut self, text: &str, lang: &str, font: &FontId, dark: bool, budget: Option<std::time::Duration>) -> bool {
        let key = (lang.to_string(), dark, font.size.to_bits());
        if self.key.as_ref() != Some(&key) {
            self.cache.clear();
            self.last = None;
            self.key = Some(key);
        }
        let s = settings();
        let Some(syntax) = s.ps.find_syntax_by_name(lang).or_else(|| s.ps.find_syntax_by_extension(lang)) else {
            self.cache.clear();
            return false;
        };
        let theme = &s.ts.themes[theme_name(dark)];
        let highlighter = syntect::highlighting::Highlighter::new(theme);
        let initial = (ParseState::new(syntax), HighlightState::new(&highlighter, ScopeStack::new()));

        let mut old: Vec<Option<CachedLine>> = std::mem::take(&mut self.cache).into_iter().map(Some).collect();
        let mut j = 0;
        let started = std::time::Instant::now();
        self.complete = true;
        for line in LinesWithEndings::from(text) {
            let h = hash_str(line);
            // State at the start of this line = end state of the previous line. Compared by
            // reference: unchanged lines are reused without cloning any parser state.
            let prev = self.cache.last().map(|c| &c.end).unwrap_or(&initial);
            let hit = (j..(j + LOOKAHEAD).min(old.len()))
                .find(|&k| old[k].as_ref().is_some_and(|c| c.hash == h && c.start == *prev));
            let entry = match hit {
                Some(k) => {
                    j = k + 1;
                    old[k].take().unwrap()
                }
                None => {
                    if budget.is_some_and(|b| started.elapsed() > b) {
                        self.complete = false;
                        break;
                    }
                    let start = prev.clone();
                    let (mut parse, mut state) = start.clone();
                    let ops = parse.parse_line(line, &s.ps).unwrap_or_default();
                    let mut sections: Vec<(Range<usize>, TextFormat)> = Vec::new();
                    let mut pos = 0;
                    for (style, piece) in HighlightIterator::new(&mut state, &ops, line, &highlighter) {
                        let fg = style.foreground;
                        let color = Color32::from_rgb(fg.r, fg.g, fg.b);
                        let underline = if style.font_style.contains(FontStyle::UNDERLINE) {
                            egui::Stroke::new(1.0, color)
                        } else {
                            egui::Stroke::NONE
                        };
                        let format = TextFormat {
                            font_id: font.clone(),
                            color,
                            italics: style.font_style.contains(FontStyle::ITALIC),
                            underline,
                            ..Default::default()
                        };
                        let end = pos + piece.len();
                        // Whitespace takes the previous color: fewer sections to lay out.
                        let blank = piece.trim().is_empty();
                        match sections.last_mut() {
                            Some((r, f)) if *f == format || blank => r.end = end,
                            _ => sections.push((pos..end, format)),
                        }
                        pos = end;
                    }
                    CachedLine { hash: h, start, end: (parse, state), sections }
                }
            };
            self.cache.push(entry);
        }
        true
    }

    /// One layout job for the whole text (for the editor). Cheap when nothing changed.
    /// Large files are highlighted progressively over several frames; returns
    /// `(job, done)` and the caller should repaint while `done` is false.
    pub fn job(&mut self, text: &str, lang: &str, font: &FontId, dark: bool, fallback: Color32) -> (LayoutJob, bool) {
        let key = (lang.to_string(), dark, font.size.to_bits());
        let h = hash_str(text);
        if self.key.as_ref() == Some(&key) {
            if let Some((lh, job)) = &self.last {
                if *lh == h {
                    return (job.clone(), true);
                }
            }
        }
        if lang.is_empty() || !self.update(text, lang, font, dark, Some(FRAME_BUDGET)) {
            return (LayoutJob::simple(text.to_string(), font.clone(), fallback, f32::INFINITY), true);
        }
        let mut job = LayoutJob { text: text.to_string(), ..Default::default() };
        let mut offset = 0;
        for (line, c) in LinesWithEndings::from(text).zip(&self.cache) {
            for (r, f) in &c.sections {
                let range = ByteIndex(offset + r.start)..ByteIndex(offset + r.end);
                match job.sections.last_mut() {
                    // Same color continuing on the next line (e.g. comment blocks): extend.
                    Some(last) if last.byte_range.end == range.start && last.format == *f => {
                        last.byte_range.end = range.end
                    }
                    _ => job.sections.push(LayoutSection {
                        leading_space: 0.0,
                        wrap_indent: 0.0,
                        byte_range: range,
                        format: f.clone(),
                    }),
                }
            }
            offset += line.len();
        }
        if offset < text.len() {
            // Not highlighted yet: plain text for the rest.
            job.sections.push(LayoutSection {
                leading_space: 0.0,
                wrap_indent: 0.0,
                byte_range: ByteIndex(offset)..ByteIndex(text.len()),
                format: TextFormat { font_id: font.clone(), color: fallback, ..Default::default() },
            });
        }
        if self.complete {
            self.last = Some((h, job.clone()));
        }
        (job, self.complete)
    }

    /// Highlight a whole file with full context and return one job per line (no newlines).
    /// Used by diffs and blame, where lines are shown out of context.
    pub fn lines(text: &str, lang: &str, font: &FontId, dark: bool) -> Vec<LayoutJob> {
        let mut h = Highlighter::default();
        if lang.is_empty() || !h.update(text, lang, font, dark, None) {
            return Vec::new();
        }
        LinesWithEndings::from(text)
            .zip(&h.cache)
            .map(|(line, c)| {
                let content = line.trim_end_matches(['\n', '\r']);
                let n = content.len();
                let mut job = LayoutJob { text: content.to_string(), ..Default::default() };
                for (r, f) in &c.sections {
                    let (a, b) = (r.start.min(n), r.end.min(n));
                    if a < b {
                        job.sections.push(LayoutSection {
                            leading_space: 0.0,
                            wrap_indent: 0.0,
                            byte_range: ByteIndex(a)..ByteIndex(b),
                            format: f.clone(),
                        });
                    }
                }
                job
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syntect::easy::HighlightLines;
    use syntect::highlighting::ThemeSet;

    /// Highlight with syntect directly and return the number of distinct foreground colors.
    fn colors(ext: &str, code: &str) -> usize {
        let ps = syntax_set();
        let syntax = ps.find_syntax_by_extension(ext).unwrap_or_else(|| panic!("no syntax for {ext}"));
        let ts = ThemeSet::load_defaults();
        let mut h = HighlightLines::new(syntax, &ts.themes["base16-mocha.dark"]);
        let mut set = std::collections::HashSet::new();
        for line in syntect::util::LinesWithEndings::from(code) {
            for (style, _) in h.highlight_line(line, &ps).expect("highlight failed") {
                set.insert((style.foreground.r, style.foreground.g, style.foreground.b));
            }
        }
        set.len()
    }

    #[test]
    #[ignore]
    fn time_syntax_set() {
        let t = std::time::Instant::now();
        let ps = syntax_set();
        eprintln!("build: {:?}", t.elapsed());
        let t = std::time::Instant::now();
        let n = colors("vue", "<template><div/></template>\n<script lang=\"ts\">\nconst a: number = 1\n</script>\n");
        eprintln!("first vue highlight (incl. rebuild): {:?} {n}", t.elapsed());
        drop(ps);
        let script: String = (0..1500).map(|i| format!("const v{i}: number = compute({i}, 'x') // c\n")).collect();
        let big = format!("<template>\n<div :a=\"b\">{{{{ c }}}}</div>\n</template>\n<script setup lang=\"ts\">\n{script}</script>\n");
        let t = std::time::Instant::now();
        colors("vue", &big);
        eprintln!("1500-line vue: {:?}", t.elapsed());
        let font = FontId::monospace(13.0);
        let mut h = Highlighter::default();
        let t = std::time::Instant::now();
        let mut frames = 1;
        let mut worst = std::time::Duration::ZERO;
        loop {
            let f = std::time::Instant::now();
            let done = h.job(&big, "vue", &font, true, Color32::WHITE).1;
            worst = worst.max(f.elapsed());
            if done { break; }
            frames += 1;
        }
        eprintln!("editor first highlight: {:?} over {frames} frames (slowest frame {worst:?})", t.elapsed());
        let edited = big.replacen("const v700", "const v700x", 1);
        let t = std::time::Instant::now();
        h.job(&edited, "vue", &font, true, Color32::WHITE);
        eprintln!("editor keystroke re-highlight: {:?}", t.elapsed());
        if let Ok(p) = std::env::var("GLINT_TYPING_FILE") {
            let text = std::fs::read_to_string(&p).unwrap();
            let lang = crate::util::language_for(&p);
            let mut h = Highlighter::default();
            while !h.job(&text, &lang, &font, true, Color32::WHITE).1 {}
            let edited = format!("x{text}");
            let t = std::time::Instant::now();
            let (job, _) = h.job(&edited, &lang, &font, true, Color32::WHITE);
            eprintln!("{p}: keystroke re-highlight {:?} ({} sections)", t.elapsed(), job.sections.len());
        }
    }

    #[test]
    fn extra_syntaxes_load() {
        let ps = syntax_set();
        for ext in ["vue", "ts", "tsx", "scss", "sass", "php", "blade", "blade.php"] {
            assert!(ps.find_syntax_by_extension(ext).is_some(), "{ext}");
        }
    }

    #[test]
    fn vue_sfc_highlights_all_blocks() {
        let code = r#"<template>
  <div :class="{ active: isActive }" @click="toggle">{{ title }}</div>
</template>

<script setup lang="ts">
import { ref } from 'vue'
const isActive = ref<boolean>(false)
function toggle(): void { isActive.value = !isActive.value }
</script>

<style scoped lang="scss">
$accent: #42b883;
.active { color: $accent; &:hover { opacity: .8; } }
</style>
"#;
        assert!(colors("vue", code) >= 5);
    }

    #[test]
    fn typescript_and_scss_and_php() {
        assert!(colors("ts", "interface A { x: number }\nexport const f = (a: A): string => `${a.x}`;\n") >= 4);
        assert!(colors("scss", "@use 'x';\n$c: red;\n.a { .b & { color: $c; } }\n") >= 3);
        assert!(colors("php", "<?php\nnamespace App;\nclass A { public function f(int $x): string { return \"$x\"; } }\n") >= 4);
    }

    /// Scope stacks for every token of `code` (for asserting how Blade is parsed).
    fn scopes(ext: &str, code: &str) -> Vec<(String, String)> {
        use syntect::parsing::{ParseState, ScopeStack};
        let ps = syntax_set();
        let syntax = ps.find_syntax_by_extension(ext).unwrap();
        let mut state = ParseState::new(syntax);
        let mut stack = ScopeStack::new();
        let mut out = Vec::new();
        for line in syntect::util::LinesWithEndings::from(code) {
            let ops = state.parse_line(line, &ps).unwrap();
            let mut last = 0;
            for (i, op) in ops {
                if i > last {
                    out.push((line[last..i].to_string(), format!("{stack:?}")));
                }
                stack.apply(&op).unwrap();
                last = i;
            }
            if last < line.len() {
                out.push((line[last..].to_string(), format!("{stack:?}")));
            }
        }
        out
    }

    fn scope_of(tokens: &[(String, String)], text: &str) -> String {
        tokens
            .iter()
            .find(|(t, _)| t.contains(text))
            .map(|(_, s)| s.clone())
            .unwrap_or_else(|| panic!("token {text:?} not found in {tokens:#?}"))
    }

    #[test]
    fn blade_templates() {
        let code = r#"@extends('layouts.app')
{{-- @foreach inside a comment is not a directive --}}
@section('content')
  <div class="card" @click="open = !open" :class="{ 'is-open': open }">
    @if ($user->isAdmin())
      <h1>{{ $user->name }}</h1>
      {!! $user->bio !!}
    @endif
    <span>@{{ vueValue }}</span>
    <a href="mailto:me@example.com">mail</a>
    <x-alert type="error" :message="$message" />
  </div>
  @php
    $count = count($items);
  @endphp
@endsection
"#;
        let t = scopes("blade.php", code);
        assert!(scope_of(&t, "@extends").contains("keyword.control.blade"));
        assert!(scope_of(&t, "@section").contains("keyword.control.blade"));
        assert!(scope_of(&t, "@if").contains("keyword.control.blade"));
        let exact = |text: &str| t.iter().find(|(x, _)| x == text).map(|(_, s)| s.clone()).unwrap();
        assert!(exact("user").contains("variable.other.php"));
        assert!(exact("bio").contains("variable.other.member.php") || exact("bio").contains("variable"));
        assert!(exact("count").contains("variable.other.php"));
        assert!(exact("{{").contains("punctuation.section.embedded.begin.php"));
        assert!(exact("{!!").contains("punctuation.section.embedded.begin.php"));
        assert!(scope_of(&t, " inside a comment").contains("comment.block.blade"));
        assert!(!scope_of(&t, "@foreach").contains("keyword.control.blade"));
        // Vue/Alpine attributes and email addresses are not Blade directives.
        assert!(!scope_of(&t, "@click").contains("keyword.control.blade"));
        assert!(!scope_of(&t, "@example").contains("keyword.control.blade"));
        assert!(scope_of(&t, "@{{ vueValue }}").contains("verbatim"));
        // HTML is still HTML after all of that.
        assert!(scope_of(&t, "x-alert").contains("entity.name.tag"));
        assert!(scope_of(&t, "@endsection").contains("keyword.control.blade"));
    }

    #[test]
    fn incremental_matches_fresh() {
        let font = FontId::monospace(13.0);
        let base = "<template>\n  <p>{{ a }}</p>\n</template>\n<script setup lang=\"ts\">\nconst a: number = 1\nconst b = `x${a}`\n</script>\n<style lang=\"scss\">\n.x { color: red; }\n</style>\n";
        let edits = [
            base.replace("const a", "/* open comment\nconst a"), // changes state of all following lines
            base.replace("const b", "const c = 2\nconst b"),     // inserted line
            base.replace("const b = `x${a}`\n", ""),             // deleted line
            base.to_string(),
        ];
        // Highlighting is progressive (time-budgeted per frame): call until done, like the UI does.
        fn full(h: &mut Highlighter, text: &str, font: &FontId) -> LayoutJob {
            loop {
                let (job, done) = h.job(text, "vue", font, true, Color32::WHITE);
                if done {
                    return job;
                }
            }
        }
        let mut inc = Highlighter::default();
        full(&mut inc, base, &font);
        for e in &edits {
            let a = full(&mut inc, e, &font);
            let b = full(&mut Highlighter::default(), e, &font);
            assert_eq!(a.text, b.text);
            assert_eq!(a.sections.len(), b.sections.len());
            for (x, y) in a.sections.iter().zip(&b.sections) {
                assert_eq!(x.byte_range, y.byte_range);
                assert_eq!(x.format.color, y.format.color);
            }
        }
    }

    #[test]
    fn per_line_jobs() {
        let font = FontId::monospace(13.0);
        let lines = Highlighter::lines("<?php\n$a = 1;\r\necho $a;", "php", &font, true);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[1].text, "$a = 1;");
        assert_eq!(lines[2].text, "echo $a;");
        assert!(lines[1].sections.len() > 1);
    }
}
