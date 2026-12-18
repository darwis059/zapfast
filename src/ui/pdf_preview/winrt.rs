//! Rasterize PDFs through the Windows Runtime on the preview worker.

use egui::ColorImage;
use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
use windows::Graphics::Imaging::BitmapEncoder;
use windows::Storage::Streams::{DataReader, DataWriter, InMemoryRandomAccessStream};
use windows::Win32::Foundation::{ERROR_INVALID_PASSWORD, ERROR_WRONG_PASSWORD};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};

use super::{Error, MAX_PAGES, MAX_PIXELS, Pages, page_aspect, page_scale};

pub(super) struct Pdf {
    document: PdfDocument,
    _stream: InMemoryRandomAccessStream,
    // Keep WinRT initialized until all of this worker's COM objects are dropped.
    _apartment: Apartment,
}

struct Apartment(std::marker::PhantomData<std::rc::Rc<()>>);

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: The guard is created only after initialization succeeds and cannot leave its thread.
        unsafe { RoUninitialize() };
    }
}

pub(super) fn load(bytes: Vec<u8>) -> Result<Pdf, Error> {
    // SAFETY: This runs on the dedicated worker and is balanced by the guard.
    unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.map_err(|_| Error::Render)?;
    let apartment = Apartment(std::marker::PhantomData);
    let stream = InMemoryRandomAccessStream::new().map_err(|_| Error::Read)?;
    let output = stream.GetOutputStreamAt(0).map_err(|_| Error::Read)?;
    let writer = DataWriter::CreateDataWriter(&output).map_err(|_| Error::Read)?;
    writer.WriteBytes(&bytes).map_err(|_| Error::Read)?;
    let written = writer
        .StoreAsync()
        .and_then(|op| op.join())
        .map_err(|_| Error::Read)?;
    if written as usize != bytes.len() {
        return Err(Error::Read);
    }
    drop(bytes);
    writer.DetachStream().map_err(|_| Error::Read)?;
    stream.Seek(0).map_err(|_| Error::Read)?;
    let document = PdfDocument::LoadFromStreamAsync(&stream)
        .and_then(|op| op.join())
        .map_err(|error| {
            if [
                ERROR_WRONG_PASSWORD.to_hresult(),
                ERROR_INVALID_PASSWORD.to_hresult(),
            ]
            .contains(&error.code())
            {
                Error::Protected
            } else {
                Error::Invalid
            }
        })?;
    Ok(Pdf {
        document,
        _stream: stream,
        _apartment: apartment,
    })
}

pub(super) fn pages(pdf: &Pdf) -> Result<Pages, Error> {
    let total = pdf.document.PageCount().map_err(|_| Error::Invalid)? as usize;
    if total == 0 {
        return Err(Error::Invalid);
    }
    let aspect = (0..total.min(MAX_PAGES))
        .map(|index| {
            let page = pdf.document.GetPage(index as u32).ok()?;
            let size = page.Size().ok()?;
            page_aspect(size.Width, size.Height)
        })
        .collect();
    Ok(Pages { total, aspect })
}

pub(super) fn render(
    pdf: &Pdf,
    index: usize,
    width: usize,
    limit: usize,
) -> Result<ColorImage, Error> {
    let page = pdf
        .document
        .GetPage(index as u32)
        .map_err(|_| Error::Render)?;
    let size = page.Size().map_err(|_| Error::Render)?;
    let scale = page_scale(size.Width, size.Height, width, limit)?;
    let w = (size.Width * scale).floor().max(1.0) as u32;
    let h = (size.Height * scale).floor().max(1.0) as u32;
    if u64::from(w) * u64::from(h) > MAX_PIXELS as u64 {
        return Err(Error::Render);
    }
    let options = PdfPageRenderOptions::new().map_err(|_| Error::Render)?;
    options.SetDestinationWidth(w).map_err(|_| Error::Render)?;
    options.SetDestinationHeight(h).map_err(|_| Error::Render)?;
    options
        .SetBitmapEncoderId(BitmapEncoder::PngEncoderId().map_err(|_| Error::Render)?)
        .map_err(|_| Error::Render)?;
    let stream = InMemoryRandomAccessStream::new().map_err(|_| Error::Render)?;
    page.RenderWithOptionsToStreamAsync(&stream, &options)
        .and_then(|op| op.join())
        .map_err(|_| Error::Render)?;
    let len = stream.Size().map_err(|_| Error::Render)?;
    // The output is an in-memory PNG produced by WinRT at the requested dimensions.
    if len == 0 || len > (MAX_PIXELS as u64) * 5 {
        return Err(Error::Render);
    }
    let input = stream.GetInputStreamAt(0).map_err(|_| Error::Render)?;
    let reader = DataReader::CreateDataReader(&input).map_err(|_| Error::Render)?;
    if reader
        .LoadAsync(len as u32)
        .and_then(|op| op.join())
        .map_err(|_| Error::Render)?
        != len as u32
    {
        return Err(Error::Render);
    }
    let mut bytes = vec![0; len as usize];
    reader.ReadBytes(&mut bytes).map_err(|_| Error::Render)?;
    let rgba = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
        .map_err(|_| Error::Render)?
        .into_rgba8();
    let dims = [rgba.width() as usize, rgba.height() as usize];
    if dims.contains(&0) || dims[0].max(dims[1]) > limit || dims[0] * dims[1] > MAX_PIXELS as usize
    {
        return Err(Error::Render);
    }
    Ok(ColorImage::from_rgba_unmultiplied(dims, rgba.as_raw()))
}
