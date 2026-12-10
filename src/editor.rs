//! Plain code editor tab: syntax highlighting, line numbers, git change markers, find.

use crate::git::Marker;
use crate::util::{self, Palette};
use eframe::egui::{
    self, Align, CornerRadius, FontId, Id, Key, Rect, ScrollArea, Sense, TextBuffer, TextEdit,
    Ui, pos2, vec2,
};
use egui::text::{CCursor, CCursorRange};
use egui_extras::syntax_highlighting::CodeTheme;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::SystemTime;

/// Files bigger than this are shown without syntax highlighting.
const HIGHLIGHT_LIMIT: usize = 256 * 1024;

pub struct EditorTab {
    pub abs: PathBuf,
    pub rel: String,
    pub text: String,
    pub lang: String,
    pub dirty: bool,
    /// Viewing a historical version (read only).
    pub rev: Option<String>,
    pub markers: HashMap<u32, Marker>,
    pub mtime: Option<SystemTime>,
    pub find: Option<String>,
    find_focus: bool,
    pub goto_line: Option<usize>,
    flash_line: Option<usize>,
    pub cursor_line: usize,
    highlighter: crate::syntax::Highlighter,
}

pub enum EditorAction {
    None,
    Blame,
    Save,
}

impl EditorTab {
    pub fn new(abs: PathBuf, rel: String, text: String, rev: Option<String>) -> Self {
        let mtime = if rev.is_none() {
            std::fs::metadata(&abs).and_then(|m| m.modified()).ok()
        } else {
            None
        };
        EditorTab {
            lang: util::language_for(&rel),
            abs,
            rel,
            text,
            dirty: false,
            rev,
            markers: HashMap::new(),
            mtime,
            find: None,
            find_focus: false,
            goto_line: None,
            flash_line: None,
            cursor_line: 1,
            highlighter: Default::default(),
        }
    }

    pub fn title(&self) -> String {
        let name = util::file_name(&self.rel);
        match &self.rev {
            Some(r) => format!("{name} @ {}", util::short_rev(r)),
            None if self.dirty => format!("* {name}"),
            None => name.to_string(),
        }
    }

    pub fn readonly(&self) -> bool {
        self.rev.is_some()
    }

    pub fn save(&mut self) -> Result<(), String> {
        if self.readonly() {
            return Err("historical versions are read only".into());
        }
        std::fs::write(&self.abs, &self.text).map_err(|e| e.to_string())?;
        self.dirty = false;
        self.mtime = std::fs::metadata(&self.abs).and_then(|m| m.modified()).ok();
        Ok(())
    }

    /// Reload from disk if the file changed underneath us and we have no local edits.
    pub fn reload_if_changed(&mut self) -> bool {
        if self.readonly() || self.dirty {
            return false;
        }
        let m = std::fs::metadata(&self.abs).and_then(|m| m.modified()).ok();
        if m.is_some() && m != self.mtime {
            if let Ok(t) = std::fs::read_to_string(&self.abs) {
                self.text = t;
                self.mtime = m;
                return true;
            }
        }
        false
    }

    pub fn open_find(&mut self) {
        if self.find.is_none() {
            self.find = Some(String::new());
        }
        self.find_focus = true;
    }

    fn edit_id(&self) -> Id {
        Id::unique(("glint-editor", &self.abs, &self.rev))
    }

    fn find_next(&mut self, ctx: &egui::Context, backwards: bool) {
        let Some(q) = self.find.clone().filter(|q| !q.is_empty()) else {
            return;
        };
        let id = self.edit_id();
        let mut state = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
        let (sel_start, sel_end) = state
            .cursor
            .char_range()
            .map(|r| {
                let (a, b) = (r.primary.index.0, r.secondary.index.0);
                (a.min(b), a.max(b))
            })
            .unwrap_or((0, 0));
        let lower_text = self.text.to_lowercase();
        let lower_q = q.to_lowercase();
        // Work in char indices to stay consistent with egui cursors.
        let byte_of = |ci: usize| util::char_to_byte(&lower_text, ci);
        let found = if backwards {
            let end = byte_of(sel_start);
            lower_text[..end]
                .rfind(&lower_q)
                .or_else(|| lower_text.rfind(&lower_q))
        } else {
            let start = byte_of(sel_end);
            lower_text[start..]
                .find(&lower_q)
                .map(|i| i + start)
                .or_else(|| lower_text.find(&lower_q))
        };
        if let Some(b) = found {
            let a = lower_text[..b].chars().count();
            let n = lower_q.chars().count();
            state
                .cursor
                .set_char_range(Some(CCursorRange::two(CCursor::new(a), CCursor::new(a + n))));
            state.store(ctx, id);
            let line = lower_text[..b].matches('\n').count() + 1;
            self.goto_line = Some(line);
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, font: &FontId, theme: &CodeTheme, pal: &Palette) -> EditorAction {
        let mut action = EditorAction::None;
        let ctx = ui.ctx().clone();

        // --- toolbar --------------------------------------------------------
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(&self.rel).monospace().strong());
            if let Some(r) = &self.rev {
                ui.label(egui::RichText::new(format!("@ {}  (read only)", util::short_rev(r))).weak());
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Blame").on_hover_text("Show who last changed each line").clicked() {
                    action = EditorAction::Blame;
                }
                if !self.readonly()
                    && ui.add_enabled(self.dirty, egui::Button::new("Save")).clicked()
                {
                    action = EditorAction::Save;
                }
                if ui.button("🔍").on_hover_text("Find (Ctrl+F)").clicked() {
                    self.open_find();
                }
                ui.label(egui::RichText::new(format!("Ln {}", self.cursor_line)).weak());
            });
        });

        // --- find bar -------------------------------------------------------
        let mut close_find = false;
        if self.find.is_some() {
            let mut next = None;
            ui.horizontal(|ui| {
                let q = self.find.as_mut().unwrap();
                let r = ui.add(egui::TextEdit::singleline(q).hint_text("Find…").desired_width(240.0));
                if self.find_focus {
                    r.request_focus();
                    self.find_focus = false;
                }
                if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    next = Some(ui.input(|i| i.modifiers.shift));
                    r.request_focus();
                }
                if ui.input(|i| i.key_pressed(Key::Escape)) {
                    close_find = true;
                }
                let count = if q.is_empty() {
                    0
                } else {
                    self.text.to_lowercase().matches(&q.to_lowercase()).count()
                };
                ui.label(format!("{count} matches"));
                if ui.button("⏶").on_hover_text("Previous (Shift+Enter)").clicked() {
                    next = Some(true);
                }
                if ui.button("⏷").on_hover_text("Next (Enter)").clicked() {
                    next = Some(false);
                }
                if ui.button("×").clicked() {
                    close_find = true;
                }
            });
            if let Some(back) = next {
                self.find_next(&ctx, back);
            }
        }
        if close_find {
            self.find = None;
        }
        ui.separator();

        // --- editor body ----------------------------------------------------
        let row_h = ctx.fonts_mut(|f| f.row_height(font));
        let char_w = ctx.fonts_mut(|f| f.glyph_width(font, '0'));
        let line_count = self.text.matches('\n').count() + 1;
        let digits = line_count.to_string().len().max(3);
        let gutter_w = digits as f32 * char_w + 18.0;
        let id = self.edit_id();
        let lang = if self.text.len() > HIGHLIGHT_LIMIT {
            String::new()
        } else {
            self.lang.clone()
        };
        let readonly = self.readonly();
        let dark = theme.is_dark();
        let highlighter = &mut self.highlighter;
        let mut layouter = |ui: &Ui, buf: &dyn TextBuffer, _wrap: f32| {
            let (mut job, done) = highlighter.job(buf.as_str(), &lang, font, dark, ui.visuals().text_color());
            if !done {
                // Large file still being highlighted progressively.
                ui.ctx().request_repaint();
            }
            job.wrap.max_width = f32::INFINITY;
            ui.ctx().fonts_mut(|f| f.layout_job(job))
        };

        let goto = self.goto_line.take();
        if goto.is_some() {
            self.flash_line = goto;
        }
        let markers = &self.markers;
        let mut changed = false;
        let mut cursor_line = self.cursor_line;
        let flash = self.flash_line;

        ScrollArea::both()
            .id_salt(id.with("scroll"))
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    let (gutter, _) = ui.allocate_exact_size(
                        vec2(gutter_w, line_count as f32 * row_h + 8.0),
                        Sense::hover(),
                    );
                    let output = if readonly {
                        let mut s: &str = &self.text;
                        text_edit(ui, &mut s, id, font, &mut layouter)
                    } else {
                        text_edit(ui, &mut self.text, id, font, &mut layouter)
                    };
                    if output.response.changed() {
                        changed = true;
                    }
                    if let Some(r) = output.cursor_range {
                        let ci = r.primary.index.0;
                        let byte = util::char_to_byte(&self.text, ci);
                        cursor_line = self.text[..byte].matches('\n').count() + 1;
                    }

                    let painter = ui.painter().clone();
                    let clip = ui.clip_rect();
                    let origin = output.galley_pos;
                    for (i, row) in output.galley.rows.iter().enumerate() {
                        let rect = row.rect().translate(origin.to_vec2());
                        if rect.bottom() < clip.top() || rect.top() > clip.bottom() {
                            continue;
                        }
                        let line = i + 1;
                        let line_rect = Rect::from_min_max(
                            pos2(gutter.left(), rect.top()),
                            pos2(clip.right().max(rect.right()), rect.bottom()),
                        );
                        if flash == Some(line) {
                            painter.rect_filled(line_rect, CornerRadius::ZERO, pal.flash);
                        } else if cursor_line == line {
                            painter.rect_filled(
                                Rect::from_min_max(line_rect.min, pos2(gutter.right(), line_rect.max.y)),
                                CornerRadius::ZERO,
                                pal.current_line,
                            );
                        }
                        let color = if cursor_line == line {
                            ui.visuals().strong_text_color()
                        } else {
                            ui.visuals().weak_text_color()
                        };
                        painter.text(
                            pos2(gutter.right() - 9.0, rect.center().y),
                            egui::Align2::RIGHT_CENTER,
                            line.to_string(),
                            font.clone(),
                            color,
                        );
                        if let Some(m) = markers.get(&(line as u32)) {
                            let x = gutter.right() - 5.0;
                            match m {
                                Marker::Added | Marker::Modified => {
                                    let c = if *m == Marker::Added { pal.added_strong } else { pal.modified };
                                    painter.rect_filled(
                                        Rect::from_min_max(pos2(x, rect.top()), pos2(x + 3.0, rect.bottom())),
                                        CornerRadius::ZERO,
                                        c,
                                    );
                                }
                                Marker::Deleted => {
                                    let y = rect.top();
                                    painter.add(egui::Shape::convex_polygon(
                                        vec![pos2(x - 2.0, y - 4.0), pos2(x + 4.0, y), pos2(x - 2.0, y + 4.0)],
                                        pal.removed_strong,
                                        egui::Stroke::NONE,
                                    ));
                                }
                            }
                        }
                        if goto == Some(line) {
                            ui.scroll_to_rect(line_rect, Some(Align::Center));
                        }
                    }
                });
            });
        if changed {
            self.dirty = true;
            self.flash_line = None;
        }
        if cursor_line != self.cursor_line {
            self.cursor_line = cursor_line;
            self.flash_line = None;
        }
        action
    }
}

fn text_edit(
    ui: &mut Ui,
    buf: &mut dyn TextBuffer,
    id: Id,
    font: &FontId,
    layouter: &mut dyn FnMut(&Ui, &dyn TextBuffer, f32) -> std::sync::Arc<egui::Galley>,
) -> egui::text_edit::TextEditOutput {
    TextEdit::multiline(buf)
        .id(id)
        .code_editor()
        .font(font.clone())
        .frame(egui::Frame::NONE)
        .desired_width(f32::INFINITY)
        .lock_focus(true)
        .layouter(layouter)
        .show(ui)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Headless typing benchmark: `cargo test --release typing_in_large_file -- --ignored --nocapture`
    /// Set GLINT_TYPING_FILE to use a real file.
    #[test]
    #[ignore]
    fn typing_in_large_file() {
        let text = std::env::var("GLINT_TYPING_FILE")
            .ok()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_else(|| {
                (0..9000)
                    .map(|i| format!("    if (ioc->value_{i} > {i}) {{ rc = do_work(ioc, \"text {i}\"); }} // note\n"))
                    .collect()
            });
        let lines = text.lines().count();
        let mut tab = EditorTab::new("/tmp/x.c".into(), "x.c".into(), text, None);
        let ctx = egui::Context::default();
        let font = FontId::monospace(13.0);
        let pal = Palette::new(true);
        let mut frame = |events: Vec<egui::Event>, tab: &mut EditorTab| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
                events,
                ..Default::default()
            };
            let t = Instant::now();
            let _ = ctx.run_ui(input, |ui| {
                let theme = CodeTheme::from_style(ui.style()).with_font_id(font.clone());
                tab.ui(ui, &font, &theme, &pal);
            });
            t.elapsed()
        };
        // Open the file: run frames until progressive highlighting is done.
        let mut open_frames = Vec::new();
        for _ in 0..200 {
            open_frames.push(frame(vec![], &mut tab));
            if !ctx.has_requested_repaint() {
                break;
            }
        }
        ctx.memory_mut(|m| m.request_focus(tab.edit_id()));
        frame(vec![], &mut tab);
        // Type 30 characters at the top of the file.
        let mut typing = Vec::new();
        for c in "let answer = compute(42); // x".chars() {
            typing.push(frame(vec![egui::Event::Text(c.to_string())], &mut tab));
        }
        typing.sort();
        let max_open = open_frames.iter().max().copied().unwrap_or(Duration::ZERO);
        eprintln!("{lines} lines: first frame {:?}, {} frames to finish highlighting (slowest {:?})",
            open_frames[0], open_frames.len(), max_open);
        eprintln!("typing: median frame {:?}, slowest {:?}", typing[typing.len() / 2], typing[typing.len() - 1]);
        assert!(tab.dirty, "typed text should have reached the editor");
    }
}
