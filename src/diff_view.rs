//! Diff tab: unified or side-by-side, syntax highlighted, with intra-line change
//! highlighting, hunk navigation and inline review comments.

use crate::git::{DiffLine, DiffSpec, FileDiff, LineKind};
use crate::syntax;
use crate::review::{Review, Side};
use crate::util::{self, Palette};
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Rect, ScrollArea, Sense, Ui, pos2, vec2,
};
use egui_extras::syntax_highlighting::CodeTheme;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use egui::text::LayoutJob;

#[derive(Clone, Copy)]
enum URow {
    Hunk(usize),
    Line(usize, usize),
}

#[derive(Clone, Copy)]
enum SRow {
    Hunk(usize),
    Pair(Option<(usize, usize)>, Option<(usize, usize)>),
}

pub struct DiffTab {
    pub spec: DiffSpec,
    pub diff: FileDiff,
    pub error: Option<String>,
    lang: String,
    unified: Vec<URow>,
    split: Vec<SRow>,
    inline: HashMap<(usize, usize), Range<usize>>,
    max_chars: usize,
    /// Sibling files for next/previous navigation (e.g. all files in a commit).
    pub nav: Vec<DiffSpec>,
    pub nav_idx: usize,
    /// Preview tabs get replaced when another file is opened from a list.
    pub preview: bool,
    scroll_to_row: Option<usize>,
    offset: f32,
    /// Full old/new file contents, used to highlight lines with their surrounding context.
    old_src: Option<String>,
    new_src: Option<String>,
    /// Per-line highlighted jobs for old/new, keyed by (dark theme, font size).
    hl_key: Option<(bool, u32)>,
    old_hl: Vec<LayoutJob>,
    new_hl: Vec<LayoutJob>,
    pending_hl: Option<std::sync::mpsc::Receiver<Vec<Vec<LayoutJob>>>>,
}

/// Files larger than this are highlighted line by line instead of as a whole.
const CONTEXT_HIGHLIGHT_LIMIT: usize = 256 * 1024;

pub struct DiffSettings {
    pub split: bool,
    pub ignore_ws: bool,
    pub context: u32,
}

pub enum DiffAction {
    None,
    Reload,
    Comment { side: Side, line: u32, code: String },
    OpenFile { line: u32 },
    Blame,
    Nav(isize),
    ToggleViewed,
    Pin,
}

impl DiffTab {
    pub fn new(spec: DiffSpec, result: Result<FileDiff, String>) -> Self {
        let mut t = DiffTab {
            lang: util::language_for(spec.path()),
            spec,
            diff: FileDiff::default(),
            error: None,
            unified: Vec::new(),
            split: Vec::new(),
            inline: HashMap::new(),
            max_chars: 0,
            nav: Vec::new(),
            nav_idx: 0,
            preview: true,
            scroll_to_row: None,
            offset: 0.0,
            old_src: None,
            new_src: None,
            hl_key: None,
            old_hl: Vec::new(),
            new_hl: Vec::new(),
            pending_hl: None,
        };
        t.set_result(result);
        t
    }

    pub fn set_result(&mut self, result: Result<FileDiff, String>) {
        match result {
            Ok(mut d) => {
                for l in d.hunks.iter_mut().flat_map(|h| h.lines.iter_mut()) {
                    l.text = util::expand_tabs(&l.text);
                }
                self.diff = d;
                self.error = None;
            }
            Err(e) => {
                self.diff = FileDiff::default();
                self.error = Some(e);
            }
        }
        self.build_rows();
        self.scroll_to_row = Some(0);
    }

    pub fn title(&self) -> String {
        format!("Δ {}", util::file_name(self.spec.path()))
    }

    /// Provide the full old/new file contents so lines are highlighted in context
    /// (essential for Vue single-file components and PHP mixed with HTML).
    pub fn set_sources(&mut self, (old, new): (Option<String>, Option<String>)) {
        let prep = |s: String| {
            (s.len() <= CONTEXT_HIGHLIGHT_LIMIT).then(|| util::expand_tabs(&s.replace("\r\n", "\n")))
        };
        self.old_src = old.and_then(prep);
        self.new_src = new.and_then(prep);
        self.hl_key = None;
        self.pending_hl = None;
    }

    fn ensure_highlighted(&mut self, ctx: &egui::Context, theme: &CodeTheme, font: &FontId) {
        if let Some(rx) = &self.pending_hl {
            if let Ok(mut v) = rx.try_recv() {
                self.new_hl = v.pop().unwrap_or_default();
                self.old_hl = v.pop().unwrap_or_default();
                self.pending_hl = None;
            }
        }
        let key = (theme.is_dark(), font.size.to_bits());
        if self.hl_key == Some(key) || self.lang.is_empty() {
            return;
        }
        self.hl_key = Some(key);
        self.old_hl.clear();
        self.new_hl.clear();
        let lines = |s: &Option<String>| s.as_deref().map(syntax::line_count).unwrap_or(0);
        if lines(&self.old_src) + lines(&self.new_src) > 2 * syntax::SYNC_LINE_LIMIT {
            // Big file: per-line highlighting until the full-context result arrives.
            self.pending_hl = Some(syntax::spawn_lines(
                ctx,
                vec![self.old_src.clone(), self.new_src.clone()],
                self.lang.clone(),
                font.clone(),
                theme.is_dark(),
            ));
        } else {
            let run = |src: &Option<String>| {
                src.as_deref()
                    .map(|s| syntax::Highlighter::lines(s, &self.lang, font, theme.is_dark()))
                    .unwrap_or_default()
            };
            self.old_hl = run(&self.old_src);
            self.new_hl = run(&self.new_src);
        }
    }

    /// The context-highlighted job for a diff line, if available and still matching.
    fn pre_job(&self, line: &DiffLine) -> Option<&LayoutJob> {
        let (list, no) = match line.kind {
            LineKind::Removed => (&self.old_hl, line.old_no?),
            LineKind::Added | LineKind::Context => (&self.new_hl, line.new_no?),
            LineKind::Meta => return None,
        };
        list.get((no as usize).checked_sub(1)?).filter(|j| j.text == line.text)
    }

    fn build_rows(&mut self) {
        self.unified.clear();
        self.split.clear();
        self.inline.clear();
        self.max_chars = 0;
        for (hi, h) in self.diff.hunks.iter().enumerate() {
            self.unified.push(URow::Hunk(hi));
            self.split.push(SRow::Hunk(hi));
            let mut removed: Vec<usize> = Vec::new();
            let mut added: Vec<usize> = Vec::new();
            let flush = |removed: &mut Vec<usize>,
                         added: &mut Vec<usize>,
                         split: &mut Vec<SRow>,
                         inline: &mut HashMap<(usize, usize), Range<usize>>| {
                let n = removed.len().max(added.len());
                for i in 0..n {
                    let l = removed.get(i).map(|&li| (hi, li));
                    let r = added.get(i).map(|&li| (hi, li));
                    if let (Some(a), Some(b)) = (l, r) {
                        if let Some((ra, rb)) =
                            util::inline_change(&h.lines[a.1].text, &h.lines[b.1].text)
                        {
                            inline.insert(a, ra);
                            inline.insert(b, rb);
                        }
                    }
                    split.push(SRow::Pair(l, r));
                }
                removed.clear();
                added.clear();
            };
            for (li, l) in h.lines.iter().enumerate() {
                self.unified.push(URow::Line(hi, li));
                self.max_chars = self.max_chars.max(l.text.chars().count());
                match l.kind {
                    LineKind::Removed => {
                        if !added.is_empty() {
                            flush(&mut removed, &mut added, &mut self.split, &mut self.inline);
                        }
                        removed.push(li)
                    }
                    LineKind::Added => added.push(li),
                    LineKind::Context => {
                        flush(&mut removed, &mut added, &mut self.split, &mut self.inline);
                        self.split.push(SRow::Pair(Some((hi, li)), Some((hi, li))));
                    }
                    LineKind::Meta => {}
                }
            }
            flush(&mut removed, &mut added, &mut self.split, &mut self.inline);
        }
    }

    fn hunk_rows(&self, split: bool) -> Vec<usize> {
        if split {
            self.split
                .iter()
                .enumerate()
                .filter(|(_, r)| matches!(r, SRow::Hunk(_)))
                .map(|(i, _)| i)
                .collect()
        } else {
            self.unified
                .iter()
                .enumerate()
                .filter(|(_, r)| matches!(r, URow::Hunk(_)))
                .map(|(i, _)| i)
                .collect()
        }
    }

    pub fn jump_hunk(&mut self, forward: bool, split: bool, row_h: f32) {
        let current = (self.offset / row_h).round() as usize;
        let rows = self.hunk_rows(split);
        let target = if forward {
            rows.into_iter().find(|&r| r > current)
        } else {
            rows.into_iter().rev().find(|&r| r < current)
        };
        if let Some(t) = target {
            self.scroll_to_row = Some(t);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ui(
        &mut self,
        ui: &mut Ui,
        font: &FontId,
        theme: &CodeTheme,
        pal: &Palette,
        settings: &mut DiffSettings,
        viewed: bool,
        review: &Review,
    ) -> DiffAction {
        let mut action = DiffAction::None;
        let ctx = ui.ctx().clone();
        let row_h = ctx.fonts_mut(|f| f.row_height(font)).ceil() + 2.0;

        // --- header -----------------------------------------------------------
        ui.horizontal_wrapped(|ui| {
            if let Some(old) = self.spec.old_path() {
                ui.label(egui::RichText::new(format!("{old} → ")).monospace().weak());
            }
            ui.label(egui::RichText::new(self.spec.path()).monospace().strong());
            ui.label(egui::RichText::new(self.spec.source_label()).weak());
            let (a, d) = self.diff.stats();
            ui.label(egui::RichText::new(format!("+{a}")).color(pal.added_strong));
            ui.label(egui::RichText::new(format!("−{d}")).color(pal.removed_strong));
            for n in &self.diff.notes {
                ui.label(egui::RichText::new(format!("· {n}")).italics().weak());
            }
        });
        ui.horizontal(|ui| {
            if self.nav.len() > 1 {
                if ui
                    .add_enabled(self.nav_idx > 0, egui::Button::new("◀"))
                    .on_hover_text("Previous file (Alt+↑)")
                    .clicked()
                {
                    action = DiffAction::Nav(-1);
                }
                ui.label(format!("{}/{}", self.nav_idx + 1, self.nav.len()));
                if ui
                    .add_enabled(self.nav_idx + 1 < self.nav.len(), egui::Button::new("▶"))
                    .on_hover_text("Next file (Alt+↓)")
                    .clicked()
                {
                    action = DiffAction::Nav(1);
                }
                ui.separator();
            }
            let mut v = viewed;
            if ui
                .checkbox(&mut v, "Viewed")
                .on_hover_text("Mark as reviewed and go to the next file (Alt+V)")
                .changed()
            {
                action = DiffAction::ToggleViewed;
            }
            ui.separator();
            if ui.button("⏶ hunk").on_hover_text("Previous hunk (Alt+P)").clicked() {
                self.jump_hunk(false, settings.split, row_h);
            }
            if ui.button("⏷ hunk").on_hover_text("Next hunk (Alt+N)").clicked() {
                self.jump_hunk(true, settings.split, row_h);
            }
            ui.separator();
            ui.selectable_value(&mut settings.split, false, "Unified");
            ui.selectable_value(&mut settings.split, true, "Split");
            if ui
                .checkbox(&mut settings.ignore_ws, "Ignore whitespace")
                .changed()
            {
                action = DiffAction::Reload;
            }
            ui.label("Context:");
            let before = settings.context;
            egui::ComboBox::from_id_salt("ctx-lines")
                .width(50.0)
                .selected_text(if settings.context >= 9999 { "all".to_string() } else { settings.context.to_string() })
                .show_ui(ui, |ui| {
                    for n in [3u32, 10, 25, 9999] {
                        let label = if n >= 9999 { "all".to_string() } else { n.to_string() };
                        ui.selectable_value(&mut settings.context, n, label);
                    }
                });
            if before != settings.context {
                action = DiffAction::Reload;
            }
            ui.separator();
            if ui.button("Open file").clicked() {
                action = DiffAction::OpenFile { line: 1 };
            }
            if ui.button("Blame").clicked() {
                action = DiffAction::Blame;
            }
            if self.preview && ui.button("📌").on_hover_text("Keep this tab open").clicked() {
                action = DiffAction::Pin;
            }
        });
        ui.separator();

        if let Some(e) = &self.error {
            ui.colored_label(pal.removed_strong, e);
            return action;
        }
        if self.diff.binary {
            ui.label("Binary file changed.");
            return action;
        }
        if self.diff.hunks.is_empty() {
            ui.label(egui::RichText::new("No textual changes.").weak());
            return action;
        }

        // --- body -------------------------------------------------------------
        self.ensure_highlighted(&ctx, theme, font);
        let char_w = ctx.fonts_mut(|f| f.glyph_width(font, '0'));
        let max_no = self
            .diff
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .filter_map(|l| l.new_no.max(l.old_no))
            .max()
            .unwrap_or(1);
        let num_w = max_no.to_string().len().max(3) as f32 * char_w + 10.0;
        let cbtn_w = 18.0;
        let sign_w = char_w + 8.0;
        let code_w = (self.max_chars as f32 + 2.0) * char_w;
        let path = self.spec.path().to_string();
        let source = self.spec.source_label();

        let row_count = if settings.split { self.split.len() } else { self.unified.len() };
        let mut scroll = ScrollArea::both().id_salt(("diff", &self.spec)).auto_shrink(false);
        if let Some(r) = self.scroll_to_row.take() {
            scroll = scroll.vertical_scroll_offset(r as f32 * row_h);
        }

        let r = ui.scope(|ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            scroll.show_rows(ui, row_h, row_count, |ui, range| {
                let half_w = cbtn_w + num_w + sign_w + code_w;
                let total_w = if settings.split {
                    (half_w * 2.0 + 6.0).max(ui.available_width())
                } else {
                    (cbtn_w + num_w * 2.0 + sign_w + code_w).max(ui.available_width())
                };
                ui.set_min_width(total_w);
                let mut painter_ctx = RowPainter {
                    ctx: &ctx,
                    style: ui.style().clone(),
                    theme,
                    font,
                    pal,
                    lang: &self.lang,
                    row_h,
                };
                for row in range {
                    let (rect, resp) = ui.allocate_exact_size(vec2(total_w, row_h), Sense::click());
                    if !ui.is_rect_visible(rect) {
                        continue;
                    }
                    let painter = ui.painter_at(rect.expand2(vec2(0.0, 0.5)));
                    let hover_pos = resp.hover_pos();
                    if settings.split {
                        match self.split[row] {
                            SRow::Hunk(h) => paint_hunk(&painter, rect, &self.diff.hunks[h].header, font, pal),
                            SRow::Pair(l, r) => {
                                let left = Rect::from_min_size(rect.min, vec2(half_w, row_h));
                                let right = Rect::from_min_size(
                                    pos2(rect.min.x + half_w + 6.0, rect.min.y),
                                    vec2(rect.width() - half_w - 6.0, row_h),
                                );
                                painter.vline(
                                    rect.min.x + half_w + 3.0,
                                    rect.y_range(),
                                    ui.visuals().widgets.noninteractive.bg_stroke,
                                );
                                for (half, cell, side) in [(left, l, Side::Old), (right, r, Side::New)] {
                                    let Some((hi, li)) = cell else {
                                        painter.rect_filled(half, CornerRadius::ZERO, pal.empty_bg);
                                        continue;
                                    };
                                    let line = &self.diff.hunks[hi].lines[li];
                                    let no = if side == Side::Old { line.old_no } else { line.new_no };
                                    let nos = [no];
                                    let has_c = no
                                        .map(|n| review.for_line(&path, &side, n).next().is_some())
                                        .unwrap_or(false);
                                    let hovered = hover_pos.map(|p| half.contains(p)).unwrap_or(false);
                                    painter_ctx.paint_line(
                                        &painter,
                                        half,
                                        cbtn_w,
                                        num_w,
                                        sign_w,
                                        &nos,
                                        line.kind,
                                        &line.text,
                                        self.pre_job(line),
                                        self.inline.get(&(hi, li)).cloned(),
                                        has_c,
                                        hovered,
                                    );
                                    if hovered {
                                        handle_line_click(
                                            &resp, half, cbtn_w + num_w, side.clone(), no,
                                            &line.text, line.new_no, &mut action,
                                        );
                                    }
                                }
                                if let Some((hi, li)) = r.or(l) {
                                    let line = &self.diff.hunks[hi].lines[li];
                                    comment_tooltip(&resp, review, &path, line.old_no, line.new_no);
                                }
                            }
                        }
                    } else {
                        match self.unified[row] {
                            URow::Hunk(h) => paint_hunk(&painter, rect, &self.diff.hunks[h].header, font, pal),
                            URow::Line(hi, li) => {
                                let line = &self.diff.hunks[hi].lines[li];
                                let side = if line.kind == LineKind::Removed { Side::Old } else { Side::New };
                                let no = if side == Side::Old { line.old_no } else { line.new_no };
                                let has_c = no
                                    .map(|n| review.for_line(&path, &side, n).next().is_some())
                                    .unwrap_or(false);
                                painter_ctx.paint_line(
                                    &painter,
                                    rect,
                                    cbtn_w,
                                    num_w,
                                    sign_w,
                                    &[line.old_no, line.new_no],
                                    line.kind,
                                    &line.text,
                                    self.pre_job(line),
                                    self.inline.get(&(hi, li)).cloned(),
                                    has_c,
                                    resp.hovered(),
                                );
                                if line.kind != LineKind::Meta {
                                    handle_line_click(
                                        &resp, rect, cbtn_w + num_w * 2.0, side, no,
                                        &line.text, line.new_no, &mut action,
                                    );
                                    comment_tooltip(&resp, review, &path, line.old_no, line.new_no);
                                }
                            }
                        }
                    }
                }
                let _ = &mut painter_ctx;
            })
        });
        self.offset = r.inner.state.clamped_offset().y;
        let _ = source;
        action
    }
}

struct RowPainter<'a> {
    ctx: &'a egui::Context,
    style: Arc<egui::Style>,
    theme: &'a CodeTheme,
    font: &'a FontId,
    pal: &'a Palette,
    lang: &'a str,
    row_h: f32,
}

impl RowPainter<'_> {
    #[allow(clippy::too_many_arguments)]
    fn paint_line(
        &mut self,
        painter: &egui::Painter,
        rect: Rect,
        cbtn_w: f32,
        num_w: f32,
        sign_w: f32,
        numbers: &[Option<u32>],
        kind: LineKind,
        text: &str,
        pre: Option<&LayoutJob>,
        inline: Option<Range<usize>>,
        has_comment: bool,
        hovered: bool,
    ) {
        let pal = self.pal;
        let (bg, inline_c, sign) = match kind {
            LineKind::Added => (pal.added_bg, pal.added_inline, "+"),
            LineKind::Removed => (pal.removed_bg, pal.removed_inline, "−"),
            _ => (Color32::TRANSPARENT, Color32::TRANSPARENT, " "),
        };
        if bg != Color32::TRANSPARENT {
            painter.rect_filled(rect, CornerRadius::ZERO, bg);
        }
        let weak = self.style.visuals.weak_text_color();
        let cy = rect.center().y;
        let mut x = rect.min.x;
        if has_comment {
            painter.text(pos2(x + cbtn_w / 2.0, cy), Align2::CENTER_CENTER, "💬", FontId::proportional(self.font.size * 0.85), pal.comment);
        } else if hovered && kind != LineKind::Meta {
            let r = Rect::from_center_size(pos2(x + cbtn_w / 2.0, cy), vec2(14.0, 14.0));
            painter.rect_filled(r, CornerRadius::same(3), pal.modified);
            painter.text(r.center(), Align2::CENTER_CENTER, "+", FontId::monospace(12.0), Color32::WHITE);
        }
        x += cbtn_w;
        for n in numbers {
            if let Some(n) = n {
                painter.text(pos2(x + num_w - 6.0, cy), Align2::RIGHT_CENTER, n.to_string(), self.font.clone(), weak);
            }
            x += num_w;
        }
        let sign_color = match kind {
            LineKind::Added => pal.added_strong,
            LineKind::Removed => pal.removed_strong,
            _ => weak,
        };
        painter.text(pos2(x + 4.0, cy), Align2::LEFT_CENTER, sign, self.font.clone(), sign_color);
        x += sign_w;

        if kind == LineKind::Meta {
            painter.text(pos2(x, cy), Align2::LEFT_CENTER, text, self.font.clone(), weak);
            return;
        }
        let mut job = if let Some(p) = pre {
            p.clone()
        } else if self.lang.is_empty() {
            egui::text::LayoutJob::simple_singleline(text.to_string(), self.font.clone(), self.style.visuals.text_color())
        } else {
            syntax::highlight(self.ctx, &self.style, self.theme, text, self.lang)
        };
        if let Some(r) = inline {
            util::apply_background(&mut job, r, inline_c);
        }
        job.wrap.max_width = f32::INFINITY;
        let galley = self.ctx.fonts_mut(|f| f.layout_job(job));
        let y = rect.min.y + (self.row_h - galley.size().y) / 2.0;
        painter.galley(pos2(x, y), galley, self.style.visuals.text_color());
    }
}

fn paint_hunk(painter: &egui::Painter, rect: Rect, header: &str, font: &FontId, pal: &Palette) {
    painter.rect_filled(rect, CornerRadius::ZERO, pal.hunk_bg);
    painter.text(
        pos2(rect.min.x + 8.0, rect.center().y),
        Align2::LEFT_CENTER,
        header,
        font.clone(),
        pal.hunk_fg,
    );
}

#[allow(clippy::too_many_arguments)]
fn handle_line_click(
    resp: &egui::Response,
    area: Rect,
    gutter_w: f32,
    side: Side,
    no: Option<u32>,
    text: &str,
    new_no: Option<u32>,
    action: &mut DiffAction,
) {
    let Some(no) = no else { return };
    if resp.clicked() {
        if let Some(p) = resp.interact_pointer_pos() {
            if area.contains(p) && p.x < area.min.x + gutter_w {
                *action = DiffAction::Comment { side: side.clone(), line: no, code: text.to_string() };
            }
        }
    }
    if resp.double_clicked() {
        *action = DiffAction::OpenFile { line: new_no.unwrap_or(no) };
    }
    resp.context_menu(|ui| {
        if ui.button("💬 Add comment").clicked() {
            *action = DiffAction::Comment { side: side.clone(), line: no, code: text.to_string() };
            ui.close();
        }
        if ui.button("📋 Copy line").clicked() {
            ui.ctx().copy_text(text.to_string());
            ui.close();
        }
        if ui.button("📄 Open file at line").clicked() {
            *action = DiffAction::OpenFile { line: new_no.unwrap_or(no) };
            ui.close();
        }
    });
}

fn comment_tooltip(resp: &egui::Response, review: &Review, path: &str, old: Option<u32>, new: Option<u32>) {
    let mut bodies: Vec<String> = Vec::new();
    if let Some(n) = new {
        bodies.extend(review.for_line(path, &Side::New, n).map(|c| c.body.clone()));
    }
    if let Some(o) = old {
        bodies.extend(review.for_line(path, &Side::Old, o).map(|c| c.body.clone()));
    }
    if !bodies.is_empty() {
        resp.clone().on_hover_ui(|ui| {
            for b in bodies {
                ui.label(b);
                ui.separator();
            }
        });
    }
}
