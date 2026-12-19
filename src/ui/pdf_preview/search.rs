//! Find embedded PDF text without blocking the viewer.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use egui::{Key, TextEdit, Ui};

use crate::i18n::{Locale, gettext};
use crate::theme::{self, Icon, Palette};

use super::{Error, protect, read_pdf};

const MAX_PAGE_CONTENT: usize = 1024 * 1024;
static INDEXING: Mutex<()> = Mutex::new(());

struct TextIndex {
    pages: Vec<(usize, String)>,
    incomplete: bool,
}

impl TextIndex {
    fn load(path: &Path, pages: usize, cancelled: &AtomicBool) -> Result<Self, Error> {
        let _guard = INDEXING.lock().unwrap_or_else(|error| error.into_inner());
        if cancelled.load(Ordering::Relaxed) {
            return Err(Error::Read);
        }
        let bytes = read_pdf(path)?;
        let options = lopdf::LoadOptions::with_max_decompressed_size(8 * MAX_PAGE_CONTENT);
        let pdf =
            lopdf::Document::load_mem_with_options(&bytes, options).map_err(|_| Error::Invalid)?;
        drop(bytes);
        let mut index = Self {
            pages: Vec::new(),
            incomplete: false,
        };
        for page in 1..=pages {
            if cancelled.load(Ordering::Relaxed) {
                return Err(Error::Read);
            }
            match pdf.extract_text_with_limit(&[page as u32], MAX_PAGE_CONTENT) {
                Ok(text) if text.len() <= MAX_PAGE_CONTENT => {
                    let text = for_search(&text);
                    if !text.is_empty() {
                        index.pages.push((page - 1, text));
                    }
                }
                _ => index.incomplete = true,
            }
        }
        Ok(index)
    }

    fn matching_pages(&self, query: &str) -> Vec<usize> {
        let query = for_search(query);
        if query.is_empty() {
            return Vec::new();
        }
        self.pages
            .iter()
            .filter_map(|(page, text)| text.contains(&query).then_some(*page))
            .collect()
    }
}

fn for_search(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

enum IndexState {
    Loading(mpsc::Receiver<Result<TextIndex, Error>>),
    Ready(TextIndex),
    Failed,
}

#[derive(Default)]
pub(super) struct Find {
    pub(super) visible: bool,
    focus: bool,
    query: String,
    index: Option<IndexState>,
    matches: Vec<usize>,
    selected: usize,
    jump: Option<usize>,
}

impl Find {
    pub(super) fn toggle(&mut self) {
        self.visible = !self.visible;
        self.focus = self.visible;
        if !self.visible {
            self.jump = None;
        }
    }

    fn start(&mut self, ui: &Ui, path: &Path, pages: usize, cancelled: &Arc<AtomicBool>) {
        let (send, receive) = mpsc::sync_channel(1);
        let path = path.to_owned();
        let cancelled = cancelled.clone();
        let ctx = ui.ctx().clone();
        self.index = Some(
            match std::thread::Builder::new()
                .name("pdf-find".into())
                .spawn(move || {
                    let result =
                        protect(Error::Invalid, || TextIndex::load(&path, pages, &cancelled));
                    if !cancelled.load(Ordering::Relaxed) && send.send(result).is_ok() {
                        ctx.request_repaint();
                    }
                }) {
                Ok(_) => IndexState::Loading(receive),
                Err(_) => IndexState::Failed,
            },
        );
    }

    fn select(&mut self, position: usize) {
        self.selected = position;
        self.jump = self.matches.get(position).copied();
    }

    fn refresh_matches(&mut self) {
        if let Some(IndexState::Ready(index)) = &self.index {
            self.matches = index.matching_pages(&self.query);
        }
        self.select(0);
    }

    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        locale: Locale,
        path: &Path,
        pages: usize,
        cancelled: &Arc<AtomicBool>,
    ) {
        if !self.visible {
            return;
        }
        let text = |label| gettext(locale, label);
        if let Some(IndexState::Loading(receiver)) = &self.index {
            match receiver.try_recv() {
                Ok(Ok(index)) => {
                    self.index = Some(IndexState::Ready(index));
                    self.refresh_matches();
                }
                Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => {
                    self.index = Some(IndexState::Failed)
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        ui.horizontal_wrapped(|ui| {
            let hint = text("Find text in PDF");
            let response = ui.add(
                TextEdit::singleline(&mut self.query)
                    .hint_text(hint.as_ref())
                    .desired_width(180.0)
                    .char_limit(256),
            );
            if std::mem::take(&mut self.focus) {
                response.request_focus();
            }
            if response.changed() {
                if self.index.is_none() && !self.query.trim().is_empty() {
                    self.start(ui, path, pages, cancelled);
                }
                self.refresh_matches();
            }
            if !self.matches.is_empty() {
                let prev = theme::icon_button(
                    ui,
                    Icon::ChevronUp,
                    16.0,
                    palette.text,
                    palette.accent,
                    &text("Previous matching page"),
                );
                let next = theme::icon_button(
                    ui,
                    Icon::ChevronDown,
                    16.0,
                    palette.text,
                    palette.accent,
                    &text("Next matching page"),
                );
                let enter =
                    response.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter));
                if prev.clicked() || enter && ui.input(|input| input.modifiers.shift) {
                    self.select((self.selected + self.matches.len() - 1) % self.matches.len());
                } else if next.clicked() || enter {
                    self.select((self.selected + 1) % self.matches.len());
                }
                if enter {
                    response.request_focus();
                }
                ui.label(
                    text("Page {page} · {current} of {total}")
                        .replace("{page}", &(self.matches[self.selected] + 1).to_string())
                        .replace("{current}", &(self.selected + 1).to_string())
                        .replace("{total}", &self.matches.len().to_string()),
                );
            } else if !self.query.trim().is_empty() {
                let label = match &self.index {
                    Some(IndexState::Loading(_)) => "Reading PDF text…",
                    Some(IndexState::Ready(index))
                        if index.pages.is_empty() && !index.incomplete =>
                    {
                        "No searchable text found."
                    }
                    Some(IndexState::Ready(_)) => "No matching pages.",
                    Some(IndexState::Failed) => "Could not read PDF text.",
                    None => return,
                };
                ui.label(text(label));
            }
        });
        if !self.query.trim().is_empty()
            && matches!(&self.index, Some(IndexState::Ready(index)) if index.incomplete)
        {
            ui.label(text("Some pages could not be searched."));
        }
    }

    pub(super) fn take_jump(&mut self) -> Option<usize> {
        self.jump.take()
    }

    pub(super) fn mark_page(&self, ui: &Ui, rect: egui::Rect, page: usize) {
        if self.visible && self.matches.get(self.selected) == Some(&page) {
            ui.painter().rect_stroke(
                rect,
                0.0,
                ui.visuals().selection.stroke,
                egui::StrokeKind::Inside,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_embedded_text_on_the_displayed_pages() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), super::super::sample_pdf(3)).unwrap();
        let index = TextIndex::load(file.path(), 2, &AtomicBool::new(false)).unwrap();
        assert_eq!(index.matching_pages("  NOTES  on the engine "), [0, 1]);
        assert_eq!(index.matching_pages("page 2 of 3"), [1]);
        assert!(index.matching_pages("page 3 of 3").is_empty());
        assert!(index.matching_pages(" ").is_empty());
    }
}
