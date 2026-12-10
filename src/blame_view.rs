use crate::git::BlameLine;
use crate::util::{self, Palette};
use eframe::egui::{self, Align2, CornerRadius, FontId, ScrollArea, Sense, Ui, pos2, vec2};
use egui_extras::syntax_highlighting::CodeTheme;

pub struct BlameTab {
    pub rel: String,
    pub rev: Option<String>,
    pub lines: Vec<BlameLine>,
    pub error: Option<String>,
    lang: String,
    /// Index of the commit block each line belongs to (for alternate shading).
    blocks: Vec<usize>,
    pub goto_line: Option<usize>,
    /// Whole-file highlighting split per line, keyed by (dark theme, font size).
    hl_key: Option<(bool, u32)>,
    hl: Vec<egui::text::LayoutJob>,
    pending_hl: Option<std::sync::mpsc::Receiver<Vec<Vec<egui::text::LayoutJob>>>>,
}

pub enum BlameAction {
    None,
    ShowCommit(String),
    OpenFile(u32),
}

impl BlameTab {
    pub fn new(rel: String, rev: Option<String>, result: Result<Vec<BlameLine>, String>) -> Self {
        let (lines, error) = match result {
            Ok(mut l) => {
                for b in &mut l {
                    b.text = util::expand_tabs(&b.text);
                }
                (l, None)
            }
            Err(e) => (Vec::new(), Some(e)),
        };
        let mut blocks = Vec::with_capacity(lines.len());
        let mut b = 0;
        for i in 0..lines.len() {
            if i > 0 && lines[i - 1].sha != lines[i].sha {
                b += 1;
            }
            blocks.push(b);
        }
        BlameTab {
            hl_key: None,
            hl: Vec::new(),
            pending_hl: None,
            blocks,
            lang: util::language_for(&rel),
            rel,
            rev,
            lines,
            error,
            goto_line: None,
        }
    }

    pub fn title(&self) -> String {
        format!("Blame {}", util::file_name(&self.rel))
    }

    pub fn ui(&mut self, ui: &mut Ui, font: &FontId, theme: &CodeTheme, pal: &Palette) -> BlameAction {
        let mut action = BlameAction::None;
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("Blame: {}", self.rel)).monospace().strong());
            if let Some(r) = &self.rev {
                ui.label(egui::RichText::new(format!("@ {}", util::short_rev(r))).weak());
            }
            ui.label(egui::RichText::new("click a commit to open it · double-click a line to edit").weak());
        });
        ui.separator();
        if let Some(e) = &self.error {
            ui.colored_label(pal.removed_strong, e);
            return action;
        }
        let ctx = ui.ctx().clone();
        let row_h = ctx.fonts_mut(|f| f.row_height(font)).ceil() + 2.0;
        let char_w = ctx.fonts_mut(|f| f.glyph_width(font, '0'));
        let info_w = 52.0 * char_w;
        let num_w = self.lines.len().to_string().len().max(3) as f32 * char_w + 14.0;
        let max_chars = self.lines.iter().map(|l| l.text.chars().count()).max().unwrap_or(0);
        let total_w = info_w + num_w + (max_chars as f32 + 2.0) * char_w;
        let style = ui.style().clone();
        let key = (theme.is_dark(), font.size.to_bits());
        if let Some(rx) = &self.pending_hl {
            if let Ok(mut v) = rx.try_recv() {
                self.hl = v.pop().unwrap_or_default();
                self.pending_hl = None;
            }
        }
        if self.hl_key != Some(key) {
            self.hl_key = Some(key);
            self.hl.clear();
            let text: Vec<&str> = self.lines.iter().map(|l| l.text.as_str()).collect();
            let text = text.join("\n");
            if self.lines.len() > crate::syntax::SYNC_LINE_LIMIT {
                self.pending_hl = Some(crate::syntax::spawn_lines(&ctx, vec![Some(text)], self.lang.clone(), font.clone(), theme.is_dark()));
            } else {
                self.hl = crate::syntax::Highlighter::lines(&text, &self.lang, font, theme.is_dark());
            }
        }
        let mut scroll = ScrollArea::both().id_salt(("blame", &self.rel, &self.rev)).auto_shrink(false);
        if let Some(l) = self.goto_line.take() {
            scroll = scroll.vertical_scroll_offset((l.saturating_sub(10)) as f32 * row_h);
        }
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            scroll.show_rows(ui, row_h, self.lines.len(), |ui, range| {
                let w = total_w.max(ui.available_width());
                ui.set_min_width(w);
                for i in range {
                    let l = &self.lines[i];
                    let (rect, resp) = ui.allocate_exact_size(vec2(w, row_h), Sense::click());
                    let painter = ui.painter_at(rect);
                    let first_of_block = i == 0 || self.lines[i - 1].sha != l.sha;
                    // Alternate shading per commit block makes boundaries easy to see.
                    if self.blocks[i] % 2 == 1 {
                        painter.rect_filled(rect, CornerRadius::ZERO, pal.empty_bg);
                    }
                    let cy = rect.center().y;
                    let weak = style.visuals.weak_text_color();
                    let uncommitted = l.sha.chars().all(|c| c == '0');
                    if first_of_block {
                        let info = if uncommitted {
                            "uncommitted".to_string()
                        } else {
                            let author: String = l.author.chars().take(14).collect();
                            let summary: String = l.summary.chars().take(14).collect();
                            format!("{} {:<14} {} {}", &l.sha[..7], author, l.date, summary)
                        };
                        painter.text(pos2(rect.min.x + 6.0, cy), Align2::LEFT_CENTER, info, font.clone(), pal.hunk_fg);
                    }
                    painter.text(
                        pos2(rect.min.x + info_w + num_w - 8.0, cy),
                        Align2::RIGHT_CENTER,
                        l.line_no.to_string(),
                        font.clone(),
                        weak,
                    );
                    let mut job = match self.hl.get(i).filter(|j| j.text == l.text) {
                        Some(j) => j.clone(),
                        None => crate::syntax::highlight(&ctx, &style, theme, &l.text, &self.lang),
                    };
                    job.wrap.max_width = f32::INFINITY;
                    let g = ctx.fonts_mut(|f| f.layout_job(job));
                    let y = rect.min.y + (row_h - g.size().y) / 2.0;
                    painter.galley(pos2(rect.min.x + info_w + num_w, y), g, style.visuals.text_color());

                    if resp.hovered() && !uncommitted {
                        let in_info = resp.hover_pos().map(|p| p.x < rect.min.x + info_w).unwrap_or(false);
                        if in_info {
                            let tip = format!("{}\n{} · {}\n\n{}", l.sha, l.author, l.date, l.summary);
                            resp.clone().on_hover_text(tip);
                        }
                    }
                    if resp.clicked() && !uncommitted {
                        if let Some(p) = resp.interact_pointer_pos() {
                            if p.x < rect.min.x + info_w {
                                action = BlameAction::ShowCommit(l.sha.clone());
                            }
                        }
                    }
                    if resp.double_clicked() {
                        action = BlameAction::OpenFile(l.line_no);
                    }
                }
            });
        });
        action
    }
}
