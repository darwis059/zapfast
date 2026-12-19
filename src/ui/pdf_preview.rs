//! Local PDF previews for downloaded document attachments.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use egui::{Align2, ColorImage, TextureHandle, TextureOptions, Ui, vec2};

use crate::app::App;
use crate::model::{AccountId, Action, ChatId, Media, MediaState};

#[cfg(not(windows))]
#[path = "pdf_preview/hayro.rs"]
mod renderer;
#[cfg(windows)]
#[path = "pdf_preview/winrt.rs"]
mod renderer;

#[path = "pdf_preview/search.rs"]
mod search;

use crate::theme::{self, Icon, Palette};
use renderer::{Pdf, pages};

pub(crate) const MAX_BYTES: u64 = 40 * 1024 * 1024;
const MAX_PAGES: usize = 60;
const MAX_PIXELS: f64 = 16_000_000.0;
const PAGE_CACHE_BYTES: usize = 128 * 1024 * 1024;
const THUMB_SIDE: usize = 128;

pub(crate) fn is_pdf(name: &str, media: &Media) -> bool {
    media
        .mime
        .split(';')
        .next()
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/pdf"))
        || Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Error {
    Read,
    TooLarge,
    Invalid,
    Protected,
    Render,
}

impl Error {
    fn label(self) -> &'static str {
        match self {
            Self::Read => "ZapFast could not read this PDF.",
            Self::TooLarge => "PDF preview is limited to files up to 40 MiB.",
            Self::Invalid => "This PDF is damaged or invalid.",
            Self::Protected => "This PDF is password-protected or uses unsupported encryption.",
            Self::Render => "ZapFast could not render this PDF.",
        }
    }
}

fn open_pdf(path: &Path) -> Result<Pdf, Error> {
    renderer::load(read_pdf(path)?)
}

fn read_pdf(path: &Path) -> Result<Vec<u8>, Error> {
    let file = File::open(path).map_err(|_| Error::Read)?;
    if file.metadata().map_err(|_| Error::Read)?.len() > MAX_BYTES {
        return Err(Error::TooLarge);
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::Read)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Error::TooLarge);
    }
    if !bytes.windows(5).take(1024).any(|header| header == b"%PDF-") {
        return Err(Error::Invalid);
    }
    Ok(bytes)
}

fn protect<T>(failure: Error, work: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or(Err(failure))
}

fn page_scale(w: f32, h: f32, width: usize, limit: usize) -> Result<f32, Error> {
    if !w.is_finite() || !h.is_finite() || w < 1.0 || h < 1.0 || limit == 0 {
        return Err(Error::Render);
    }
    let (w, h) = (f64::from(w), f64::from(h));
    let scale = (width as f64 / w)
        .min(4.0)
        .min((MAX_PIXELS / (w * h)).sqrt())
        .min(limit.min(u16::MAX as usize).saturating_sub(1).max(1) as f64 / w.max(h))
        as f32;
    Ok(scale)
}

fn render_page(pdf: &Pdf, index: usize, width: usize, limit: usize) -> Result<ColorImage, Error> {
    protect(Error::Render, || renderer::render(pdf, index, width, limit))
}

struct Pages {
    total: usize,
    aspect: Vec<Option<f32>>,
}

fn page_aspect(w: f32, h: f32) -> Option<f32> {
    let ratio = h / w;
    (w.is_finite() && h.is_finite() && w >= 1.0 && h >= 1.0 && ratio.is_finite()).then_some(ratio)
}

fn bucket(width: f32, scale: f32, limit: usize) -> usize {
    (((width * scale).clamp(100.0, 2400.0).ceil() as usize).div_ceil(100) * 100).min(limit)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PageKey {
    index: usize,
    width: usize,
    limit: usize,
}

enum Reply {
    Opened(Result<Pages, Error>),
    Rendered(PageKey, Result<ColorImage, Error>),
}

// Serialize document parsing and rasterization across viewers. Closing a preview
// drops its queues and cancels any request waiting for the renderer.
static RENDERER: Mutex<()> = Mutex::new(());

struct Session {
    path: PathBuf,
    requests: mpsc::SyncSender<PageKey>,
    replies: mpsc::Receiver<Reply>,
    cancelled: Arc<AtomicBool>,
    pages: Option<Result<Pages, Error>>,
    pending: bool,
    find: search::Find,
    // Keys are scoped to this session's document. Keep recent widths for a
    // resize back and bound GPU memory even when the document is long.
    cache: VecDeque<(PageKey, Result<TextureHandle, Error>)>,
    bytes: usize,
}

impl Session {
    fn start(path: &Path, ctx: &egui::Context) -> Result<Self, Error> {
        let (send_request, requests) = mpsc::sync_channel::<PageKey>(1);
        let (replies, receive_reply) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = cancelled.clone();
        let ctx = ctx.clone();
        let file = path.to_owned();
        std::thread::Builder::new()
            .name("pdf-preview".into())
            .spawn(move || {
                let report = |result| {
                    let sent = replies.send(result).is_ok();
                    if sent {
                        ctx.request_repaint();
                    }
                    sent
                };
                let pdf = {
                    let _guard = RENDERER.lock().unwrap_or_else(|error| error.into_inner());
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let result = protect(Error::Invalid, || {
                        let pdf = open_pdf(&file)?;
                        let pages = pages(&pdf)?;
                        Ok((pdf, pages))
                    });
                    match result {
                        Ok((pdf, pages)) => {
                            if !report(Reply::Opened(Ok(pages))) {
                                return;
                            }
                            pdf
                        }
                        Err(error) => {
                            report(Reply::Opened(Err(error)));
                            return;
                        }
                    }
                };
                while let Ok(key) = requests.recv() {
                    let _guard = RENDERER.lock().unwrap_or_else(|error| error.into_inner());
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let result = render_page(&pdf, key.index, key.width, key.limit);
                    if stop.load(Ordering::Relaxed) || !report(Reply::Rendered(key, result)) {
                        break;
                    }
                }
            })
            .map_err(|_| Error::Render)?;
        Ok(Self {
            path: path.to_owned(),
            requests: send_request,
            replies: receive_reply,
            cancelled,
            pages: None,
            pending: false,
            find: search::Find::default(),
            cache: VecDeque::new(),
            bytes: 0,
        })
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let limit = ctx.input(|input| input.max_texture_side);
        loop {
            let reply = match self.replies.try_recv() {
                Ok(reply) => reply,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if self.pages.is_none() || self.pending {
                        self.pages = Some(Err(Error::Render));
                        self.pending = false;
                    }
                    break;
                }
            };
            match reply {
                Reply::Opened(pages) => self.pages = Some(pages),
                Reply::Rendered(key, image) => {
                    self.pending = false;
                    if key.limit != limit {
                        continue;
                    }
                    let texture = image
                        .map(|image| ctx.load_texture("pdf page", image, TextureOptions::LINEAR));
                    self.bytes += texture_bytes(&texture);
                    self.cache.push_back((key, texture));
                    while self.bytes > PAGE_CACHE_BYTES || self.cache.len() > MAX_PAGES * 2 {
                        if let Some((_, old)) = self.cache.pop_front() {
                            self.bytes -= texture_bytes(&old);
                        }
                    }
                }
            }
        }
    }

    fn page(&mut self, key: PageKey) -> Option<Result<TextureHandle, Error>> {
        if let Some(index) = self.cache.iter().position(|(stored, _)| *stored == key) {
            let entry = self.cache.remove(index).expect("position in cache");
            let result = entry.1.clone();
            self.cache.push_back(entry);
            return Some(result);
        }
        if !self.pending {
            if self.requests.try_send(key).is_err() {
                return Some(Err(Error::Render));
            }
            self.pending = true;
        }
        None
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

fn texture_bytes(texture: &Result<TextureHandle, Error>) -> usize {
    texture.as_ref().map_or(0, TextureHandle::byte_size)
}

pub(crate) struct Preview {
    pub account: AccountId,
    pub chat: ChatId,
    pub message: String,
    scroll_id: egui::Id,
    session: Option<Result<Session, Error>>,
}

impl Preview {
    pub(crate) fn new(
        account: AccountId,
        chat: ChatId,
        message: String,
        ctx: &egui::Context,
    ) -> Self {
        let scroll_id = egui::Id::unique((
            "pdf-scroll",
            &account,
            &chat,
            &message,
            ctx.cumulative_frame_nr(),
        ));
        Self {
            account,
            chat,
            message,
            scroll_id,
            session: None,
        }
    }
}

#[cfg(test)]
impl Preview {
    pub(crate) fn rendered_pages(&self) -> Vec<(usize, usize)> {
        self.session
            .as_ref()
            .and_then(|state| state.as_ref().ok())
            .map_or_else(Vec::new, |session| {
                session
                    .cache
                    .iter()
                    .filter_map(|(key, image)| image.as_ref().ok().map(|_| (key.index, key.width)))
                    .collect()
            })
    }
}

pub(crate) fn show(app: &mut App, ui: &mut Ui) {
    use crate::i18n::gettext;
    let Some(preview) = app.pdf_preview.as_ref() else {
        return;
    };
    let chat = preview.chat.clone();
    let message = preview.message.clone();
    let Some(
        content @ crate::model::Content::Document {
            file_name, media, ..
        },
    ) = app
        .conversations
        .get(&chat)
        .and_then(|conversation| conversation.message(&message))
        .map(|message| &message.content)
    else {
        app.actions.push(Action::ClosePdfPreview);
        return;
    };
    let name = media.path.as_deref().map_or_else(
        || file_name.clone(),
        |path| super::conversation::attachment_name(content, path),
    );
    let media = media.clone();
    let locale = app.locale;
    let palette = &app.palette;
    let text = |label| gettext(locale, label);
    let preview = app.pdf_preview.as_mut().expect("shown above");
    let scroll_id = preview.scroll_id;
    egui::Frame::new()
        .fill(app.palette.surface)
        .inner_margin(12)
        .show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            ui.horizontal_wrapped(|ui| {
                let toolbar = |ui: &mut Ui, icon, label| {
                    theme::soft_button(ui, palette, Some(icon), &text(label), false)
                };
                if toolbar(ui, Icon::ArrowLeft, "Back").clicked() {
                    app.actions.push(Action::ClosePdfPreview);
                }
                if let Some(path) = &media.path {
                    if toolbar(ui, Icon::ExternalLink, "Open file").clicked() {
                        app.actions.push(Action::OpenFile(path.clone()));
                    }
                    if toolbar(ui, Icon::Download, "Save as…").clicked() {
                        app.actions.push(Action::SaveAttachmentAs {
                            path: path.clone(),
                            name: name.clone(),
                        });
                    }
                } else if ui
                    .add_enabled_ui(!matches!(media.state, MediaState::Downloading), |ui| {
                        toolbar(ui, Icon::Download, "Download")
                    })
                    .inner
                    .clicked()
                {
                    app.actions.push(Action::Download {
                        manual: true,
                        card: None,
                        chat,
                        message,
                    });
                }
                let find = preview
                    .session
                    .as_mut()
                    .and_then(|result| result.as_mut().ok())
                    .filter(|session| {
                        media.size <= MAX_BYTES
                            && media.path.as_ref() == Some(&session.path)
                            && matches!(session.pages, Some(Ok(_)))
                    })
                    .map(|session| &mut session.find);
                let active = find.as_ref().is_some_and(|find| find.visible);
                if ui
                    .add_enabled_ui(find.is_some(), |ui| {
                        theme::soft_button(ui, palette, Some(Icon::Search), &text("Find"), active)
                    })
                    .inner
                    .clicked()
                    && let Some(find) = find
                {
                    find.toggle();
                }
            });
            ui.add(egui::Label::new(&name).truncate())
                .on_hover_text(&name);
            ui.separator();
            let status =
                if media.size > MAX_BYTES {
                    preview.session = None;
                    Some(text(Error::TooLarge.label()).into_owned())
                } else if let Some(path) = &media.path {
                    if preview.session.as_ref().is_none_or(|state| {
                        state.as_ref().is_ok_and(|session| session.path != *path)
                    }) {
                        preview.session = Some(Session::start(path, ui.ctx()));
                    }
                    match preview.session.as_mut().expect("started above") {
                        Ok(session) => {
                            draw_pages(ui, session, scroll_id, locale, palette);
                            None
                        }
                        Err(error) => Some(text(error.label()).into_owned()),
                    }
                } else {
                    preview.session = None;
                    Some(match &media.state {
                        MediaState::Failed(error) => error.clone(),
                        MediaState::Downloading => text("Downloading…").into_owned(),
                        _ => text("Download the PDF to preview it.").into_owned(),
                    })
                };
            if let Some(status) = status {
                ui.label(status);
            }
        });
}

fn draw_pages(
    ui: &mut Ui,
    session: &mut Session,
    scroll_id: egui::Id,
    locale: crate::i18n::Locale,
    palette: &Palette,
) {
    use crate::i18n::gettext;
    let had_pages = session.pages.is_some();
    session.poll(ui.ctx());
    if !had_pages && session.pages.is_some() {
        ui.ctx().request_repaint();
    }
    let (total, aspect) = match &session.pages {
        Some(Ok(pages)) => (pages.total, pages.aspect.clone()),
        Some(Err(error)) => {
            ui.label(gettext(locale, error.label()));
            return;
        }
        None => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(gettext(locale, "Loading PDF…"));
            });
            return;
        }
    };
    if total > MAX_PAGES {
        ui.label(
            gettext(
                locale,
                "Showing {shown} of {total} pages. Open the file to read the rest.",
            )
            .replace("{shown}", &MAX_PAGES.to_string())
            .replace("{total}", &total.to_string()),
        );
    }
    session.find.show(
        ui,
        palette,
        locale,
        &session.path,
        aspect.len(),
        &session.cancelled,
    );
    let jump = session.find.take_jump();
    egui::ScrollArea::vertical()
        .id_salt(scroll_id)
        .auto_shrink([false, false])
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
        .show(ui, |ui| {
            let width = ui.available_width().max(1.0);
            let limit = ui.input(|input| input.max_texture_side);
            let render_width = bucket(width, ui.ctx().pixels_per_point(), limit);
            for (index, ratio) in aspect.into_iter().enumerate() {
                let ratio = ratio.filter(|ratio| (width * ratio).is_finite());
                let height = width * ratio.unwrap_or(297.0 / 210.0);
                let (rect, _) =
                    ui.allocate_exact_size(vec2(width, height.max(1.0)), egui::Sense::hover());
                if jump == Some(index) {
                    let top = egui::Rect::from_min_size(rect.min, vec2(width, 1.0));
                    ui.scroll_to_rect(top, Some(egui::Align::Min));
                }
                if !ui.is_rect_visible(rect) {
                    continue;
                }
                let key = PageKey {
                    index,
                    width: render_width,
                    limit,
                };
                let image = ratio.map_or(Some(Err(Error::Render)), |_| session.page(key));
                if let Some(Ok(texture)) = image {
                    egui::Image::new(&texture).paint_at(ui, rect);
                } else {
                    ui.painter()
                        .rect_filled(rect, 0.0, ui.visuals().faint_bg_color);
                    let label = if image.is_some() {
                        "Page {page} could not be rendered."
                    } else {
                        "Rendering page {page}…"
                    };
                    ui.painter().text(
                        rect.intersect(ui.clip_rect()).center(),
                        Align2::CENTER_CENTER,
                        gettext(locale, label).replace("{page}", &(index + 1).to_string()),
                        crate::theme::regular(14.0),
                        ui.visuals().text_color(),
                    );
                }
                session.find.mark_page(ui, rect, index);
            }
        });
}

#[derive(Clone, PartialEq, Eq)]
struct ThumbnailKey {
    chat: ChatId,
    message: String,
    path: PathBuf,
    side: usize,
}

type ThumbnailReply = mpsc::Receiver<Result<ColorImage, Error>>;

#[derive(Default)]
struct Thumbnails {
    cache: VecDeque<(ThumbnailKey, Option<TextureHandle>)>,
    pending: Option<(ThumbnailKey, ThumbnailReply)>,
}

pub(crate) fn thumbnail(ui: &Ui, chat: &str, message: &str, path: &Path) -> Option<TextureHandle> {
    let key = egui::Id::unique("pdf-thumbnails");
    let ctx = ui.ctx();
    let cache = ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<Arc<Mutex<Thumbnails>>>(key)
            .clone()
    });
    let mut cache = cache.lock().unwrap_or_else(|error| error.into_inner());
    let limit = ui.input(|input| input.max_texture_side).min(THUMB_SIDE);
    if let Some((file, result)) = &cache.pending
        && let result @ (Ok(_) | Err(mpsc::TryRecvError::Disconnected)) = result.try_recv()
    {
        let texture = result
            .ok()
            .and_then(Result::ok)
            .filter(|image| image.width() <= limit && image.height() <= limit)
            .map(|image| ctx.load_texture("pdf thumbnail", image, TextureOptions::LINEAR));
        let file = file.clone();
        cache.pending = None;
        if cache.cache.len() == 128 {
            cache.cache.pop_front();
        }
        cache.cache.push_back((file, texture));
    }
    if let Some(index) = cache.cache.iter().position(|(file, _)| {
        file.chat == chat && file.message == message && file.path == path && file.side == limit
    }) {
        let entry = cache.cache.remove(index).expect("position in cache");
        let texture = entry.1.clone();
        cache.cache.push_back(entry);
        return texture;
    }
    if cache.pending.is_none() {
        let (send, receive) = mpsc::sync_channel(1);
        let file = path.to_owned();
        let ctx = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("pdf-thumbnail".into())
            .spawn(move || {
                let _guard = RENDERER.lock().unwrap_or_else(|error| error.into_inner());
                let image = protect(Error::Invalid, || {
                    let pdf = open_pdf(&file)?;
                    render_page(&pdf, 0, limit, limit)
                });
                let _ = send.send(image);
                ctx.request_repaint();
            });
        cache.pending = Some((
            ThumbnailKey {
                chat: chat.to_owned(),
                message: message.to_owned(),
                path: path.to_owned(),
                side: limit,
            },
            receive,
        ));
        // A thread creation failure also needs a frame to clear the request.
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
    None
}

#[cfg(test)]
pub(crate) fn has_thumbnail(ctx: &egui::Context, path: &Path) -> bool {
    let cache = ctx
        .data(|data| data.get_temp::<Arc<Mutex<Thumbnails>>>(egui::Id::unique("pdf-thumbnails")));
    cache.is_some_and(|cache| {
        cache
            .lock()
            .unwrap()
            .cache
            .iter()
            .any(|(file, image)| file.path == path && image.is_some())
    })
}

#[cfg(any(test, feature = "demo"))]
pub(crate) fn sample_pdf(count: usize) -> Vec<u8> {
    let kids = (0..count)
        .map(|index| format!("{} 0 R", 4 + 2 * index))
        .collect::<Vec<_>>()
        .join(" ");
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {count} >>"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    for index in 0..count {
        let (w, h) = if index % 2 == 0 {
            (360, 440)
        } else {
            (440, 300)
        };
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w} {h}] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
            5 + 2 * index,
        ));
        let content = format!(
            "0.10 0.27 0.29 rg 0 {} {w} 122 re f\n\
             1 1 1 rg BT /F1 23 Tf 26 {} Td (Notes on the Engine) Tj ET\n\
             0.10 0.27 0.29 rg BT /F1 14 Tf 26 {} Td (Page {} of {count}) Tj ET\n\
             0.20 0.55 0.49 rg 26 55 50 45 re 92 55 50 70 re 158 55 50 95 re f\n",
            h - 122,
            h - 72,
            h - 155,
            index + 1,
        );
        objects.push(format!(
            "<< /Length {} >>\nstream\n{content}endstream",
            content.len()
        ));
    }
    write_pdf(objects, "")
}

#[cfg(any(test, feature = "demo"))]
fn write_pdf(objects: Vec<String>, trailer: &str) -> Vec<u8> {
    use std::fmt::Write as _;

    let mut pdf = "%PDF-1.4\n".to_owned();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        writeln!(pdf, "{} 0 obj\n{object}\nendobj", index + 1).unwrap();
    }
    let xref = pdf.len();
    writeln!(pdf, "xref\n0 {}\n0000000000 65535 f ", offsets.len() + 1).unwrap();
    for offset in &offsets {
        writeln!(pdf, "{offset:010} 00000 n ").unwrap();
    }
    writeln!(
        pdf,
        "trailer\n<< /Size {} /Root 1 0 R {trailer} >>\nstartxref\n{xref}\n%%EOF",
        offsets.len() + 1
    )
    .unwrap();
    pdf.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_first_page_and_caps_the_page_list() {
        let single = renderer::load(sample_pdf(1)).unwrap();
        assert_eq!(pages(&single).unwrap().total, 1);
        let thumbnail = render_page(&single, 0, THUMB_SIDE, THUMB_SIDE).unwrap();
        assert!(thumbnail.height() <= THUMB_SIDE);
        assert!(thumbnail.width() < thumbnail.height());
        assert!(
            thumbnail
                .pixels()
                .iter()
                .any(|pixel| *pixel != egui::Color32::WHITE)
        );

        let multi = renderer::load(sample_pdf(61)).unwrap();
        let info = pages(&multi).unwrap();
        assert_eq!(info.total, 61);
        assert_eq!(info.aspect.len(), 60);
        let portrait = render_page(&multi, 0, 800, 2048).unwrap();
        let landscape = render_page(&multi, 1, 800, 2048).unwrap();
        assert!(portrait.width() < portrait.height());
        assert!(landscape.width() > landscape.height());
        assert!(matches!(
            render_page(&single, 1, 100, 2048),
            Err(Error::Render)
        ));
    }

    #[test]
    fn rejects_invalid_and_oversized_files_and_reports_read_errors() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"%PDF-1.7\nInvalid").unwrap();
        assert!(matches!(open_pdf(file.path()), Err(Error::Invalid)));
        file.as_file().set_len(MAX_BYTES + 1).unwrap();
        assert!(matches!(open_pdf(file.path()), Err(Error::TooLarge)));
        let path = file.path().to_owned();
        file.close().unwrap();
        assert!(matches!(open_pdf(&path), Err(Error::Read)));
    }

    #[test]
    fn password_protected_pdfs_have_a_distinct_error() {
        // Standard Security Handler R=2, with user password "preview-test".
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 360 440] >>",
            "<< /Filter /Standard /V 1 /R 2 /P -4 /O <91e9094058bc13047e52023262829f11585ebba5438a9ee631eac11a0e581f67> /U <a3d8c73f95aa65fcbbed0730237dba1bdeaa251557a45a0c1eceb45f530a868d> >>",
        ];
        let pdf = write_pdf(
            objects.into_iter().map(str::to_owned).collect(),
            "/Encrypt 4 0 R /ID [<0123456789abcdeffedcba9876543210> <0123456789abcdeffedcba9876543210>]",
        );
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), pdf).unwrap();
        assert!(matches!(open_pdf(file.path()), Err(Error::Protected)));
    }

    #[test]
    fn buckets_resizes_and_bounds_raster_dimensions() {
        assert_eq!(bucket(504.0, 1.0, 2048), 600);
        assert_eq!(bucket(599.0, 1.0, 2048), 600);
        assert_eq!(bucket(600.5, 1.0, 2048), 700);
        assert_eq!(bucket(2200.0, 2.0, 2048), 2048);
        let tall_scale = page_scale(800.0, 60_000.0, 1200, 4096).unwrap();
        assert!(60_000.0 * tall_scale <= 4096.0);
        let large_scale = page_scale(4000.0, 8000.0, 8000, 16384).unwrap();
        assert!(f64::from(4000.0 * large_scale) * f64::from(8000.0 * large_scale) <= MAX_PIXELS);
        assert!(page_scale(f32::NAN, 1.0, 800, 2048).is_err());
    }

    #[test]
    fn switching_documents_drops_the_old_render_queue() {
        let ctx = egui::Context::default();
        let old = tempfile::NamedTempFile::new().unwrap();
        let new = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(old.path(), sample_pdf(1)).unwrap();
        std::fs::write(new.path(), sample_pdf(61)).unwrap();

        let first = Session::start(old.path(), &ctx).unwrap();
        assert!(matches!(
            first.replies.recv_timeout(Duration::from_secs(10)).unwrap(),
            Reply::Opened(Ok(Pages { total: 1, .. }))
        ));
        let key = PageKey {
            index: 0,
            width: 1700,
            limit: 2048,
        };
        first.requests.send(key).unwrap();
        let cancelled = first.cancelled.clone();
        drop(first);
        assert!(cancelled.load(Ordering::Relaxed));

        let second = Session::start(new.path(), &ctx).unwrap();
        assert!(matches!(
            second
                .replies
                .recv_timeout(Duration::from_secs(10))
                .unwrap(),
            Reply::Opened(Ok(Pages { total: 61, .. }))
        ));
        second
            .requests
            .send(PageKey {
                index: 1,
                width: 300,
                ..key
            })
            .unwrap();
        assert!(matches!(
            second
                .replies
                .recv_timeout(Duration::from_secs(10))
                .unwrap(),
            Reply::Rendered(
                PageKey {
                    index: 1,
                    width: 300,
                    ..
                },
                Ok(_)
            )
        ));
    }
}
