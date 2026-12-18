//! Portable PDF rasterizer for builds outside Windows.

use egui::ColorImage;
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::LoadPdfError;
pub(super) use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};
use std::sync::Arc;

use super::{Error, MAX_PAGES, MAX_PIXELS, Pages, page_aspect, page_scale};

pub(super) fn load(bytes: Vec<u8>) -> Result<Pdf, Error> {
    Pdf::new(bytes).map_err(|error| match error {
        LoadPdfError::Invalid => Error::Invalid,
        LoadPdfError::Decryption(_) => Error::Protected,
    })
}

pub(super) fn render(
    pdf: &Pdf,
    index: usize,
    width: usize,
    limit: usize,
) -> Result<ColorImage, Error> {
    let page = pdf.pages().get(index).ok_or(Error::Render)?;
    let (w, h) = page.render_dimensions();
    let scale = page_scale(w, h, width, limit)?;
    // Give extremely narrow pages at least one pixel on their short side.
    let settings = PixmapSettings {
        x_scale: scale.max(1.0 / w),
        y_scale: scale.max(1.0 / h),
        bg_color: WHITE,
    };
    let interpreter = InterpreterSettings {
        font_resolver: Arc::new(|_| Some((Arc::new(fastframe_fonts::INTER), 0))),
        ..Default::default()
    };
    let pixels = hayro::render(
        page,
        &RenderCache::new(),
        &interpreter,
        &RenderSettings::default(),
        &settings,
    );
    let size = [usize::from(pixels.width()), usize::from(pixels.height())];
    let rgba = pixels.data_as_u8_slice();
    if size.contains(&0)
        || size[0].max(size[1]) > limit
        || size[0] * size[1] > MAX_PIXELS as usize
        || rgba.len() != size[0] * size[1] * 4
    {
        return Err(Error::Render);
    }
    Ok(ColorImage::from_rgba_premultiplied(size, rgba))
}

pub(super) fn pages(pdf: &Pdf) -> Result<Pages, Error> {
    let total = pdf.pages().len();
    if total == 0 {
        return Err(Error::Invalid);
    }
    let aspect = pdf
        .pages()
        .iter()
        .take(MAX_PAGES)
        .map(|page| {
            let (w, h) = page.render_dimensions();
            page_aspect(w, h)
        })
        .collect();
    Ok(Pages { total, aspect })
}
