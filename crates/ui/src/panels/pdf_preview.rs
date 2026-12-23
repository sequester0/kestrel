//! Pure-Rust PDF rasterization for in-app previews.
//!
//! PDFs are decoded and rendered by the `hayro` rasterizer on a blocking worker thread, then
//! handed back to the UI as PNG bytes. This keeps previews working without any platform PDF
//! viewer or external native libraries.

use std::sync::Arc;

use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::{LoadPdfError, Pdf};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};

/// Maximum media object size (16 MiB) loaded for an in-app PDF or image preview.
pub const MAX_MEDIA_PREVIEW_BYTES: u64 = 16 * 1024 * 1024;

/// Default rasterization scale for PDF pages.
pub const DEFAULT_PDF_SCALE: f32 = 1.5;

/// Largest rendered page edge in pixels, so huge vector sheets do not exhaust memory.
const MAX_PDF_RENDER_DIMENSION: f32 = 2800.0;

/// A rasterized PDF page ready to display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedPdfPage {
    /// Zero-based index of the rendered page after clamping to the document.
    pub page_index: usize,
    /// Total number of pages in the document.
    pub page_count: usize,
    /// PNG-encoded pixels of the rendered page.
    pub png_bytes: Vec<u8>,
    /// Rendered width in pixels.
    pub width: u32,
    /// Rendered height in pixels.
    pub height: u32,
}

/// Returns whether an object should be previewed as a PDF.
///
/// Detection combines the object key extension, the server-provided content type and the PDF
/// magic header so renamed or mislabeled objects still open in the PDF viewer.
pub fn is_pdf(key: &str, content_type: Option<&str>, bytes: &[u8]) -> bool {
    let key_bytes = key.as_bytes();
    let has_pdf_extension = key_bytes.len() >= b".pdf".len()
        && key_bytes[key_bytes.len() - b".pdf".len()..].eq_ignore_ascii_case(b".pdf");
    let has_pdf_content_type = content_type.is_some_and(|content_type| {
        content_type
            .as_bytes()
            .get(..b"application/pdf".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"application/pdf"))
    });

    has_pdf_extension || has_pdf_content_type || bytes.starts_with(b"%PDF-")
}

/// Rasterizes one page of `pdf_bytes` into a PNG at the default scale.
///
/// `page_index` is clamped to the last page of the document. The page is scaled down when
/// necessary so neither rendered edge exceeds 2800 pixels and is always composited onto an
/// opaque white background for legibility in dark themes.
pub fn render_pdf_page(
    pdf_bytes: Arc<Vec<u8>>,
    page_index: usize,
) -> Result<RenderedPdfPage, String> {
    render_pdf_page_scaled(pdf_bytes, page_index, DEFAULT_PDF_SCALE)
}

/// Rasterizes one page of `pdf_bytes` into a PNG using `scale_factor` as the raster scale.
///
/// Zoomed previews pass a multiple of [`DEFAULT_PDF_SCALE`] so text stays crisp when displayed
/// larger. The scale is clamped so neither rendered edge exceeds 2800 pixels.
pub fn render_pdf_page_scaled(
    pdf_bytes: Arc<Vec<u8>>,
    page_index: usize,
    scale_factor: f32,
) -> Result<RenderedPdfPage, String> {
    let pdf = Pdf::new(pdf_bytes).map_err(|err| match err {
        LoadPdfError::Decryption(reason) => format!("Encrypted PDFs cannot be previewed: {reason}"),
        LoadPdfError::Invalid => "Could not parse the PDF document".to_string(),
    })?;

    let pages = pdf.pages();
    let page_count = pages.len();
    if page_count == 0 {
        return Err("The PDF document has no pages".to_string());
    }

    let page_index = page_index.min(page_count - 1);
    let page = &pages[page_index];
    let (width, height) = page.render_dimensions();
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Err(format!(
            "PDF page {} has invalid dimensions ({width} x {height})",
            page_index + 1
        ));
    }

    let requested_scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        DEFAULT_PDF_SCALE
    };
    let max_dimension = width.max(height);
    let scale = if max_dimension * requested_scale > MAX_PDF_RENDER_DIMENSION {
        MAX_PDF_RENDER_DIMENSION / max_dimension
    } else {
        requested_scale
    };

    let cache = RenderCache::new();
    let interpreter_settings = InterpreterSettings::default();
    let render_settings = RenderSettings::default();
    let pixmap = render(
        page,
        &cache,
        &interpreter_settings,
        &render_settings,
        &PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        },
    );

    let width = u32::from(pixmap.width());
    let height = u32::from(pixmap.height());
    let png_bytes = pixmap
        .into_png()
        .map_err(|err| format!("Could not encode PDF page {} as PNG: {err}", page_index + 1))?;

    Ok(RenderedPdfPage {
        page_index,
        page_count,
        png_bytes,
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{is_pdf, render_pdf_page, render_pdf_page_scaled};

    /// Builds a small valid one-page PDF with a painted rectangle.
    fn minimal_pdf() -> Vec<u8> {
        let content = b"0.1 0.2 0.8 rg 0 0 200 200 re f\n";
        let objects: [Vec<u8>; 4] = [
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_vec(),
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_vec(),
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << >> /Contents 4 0 R >>\nendobj\n"
                .to_vec(),
            [
                format!("4 0 obj\n<< /Length {} >>\nstream\n", content.len()).into_bytes(),
                content.to_vec(),
                b"endstream\nendobj\n".to_vec(),
            ]
            .concat(),
        ];

        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::with_capacity(objects.len());
        for object in &objects {
            offsets.push(pdf.len());
            pdf.extend_from_slice(object);
        }
        let xref_offset = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
        pdf.extend_from_slice(b"0000000000 65535 f \n");
        for offset in offsets {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
                objects.len() + 1,
                xref_offset
            )
            .as_bytes(),
        );
        pdf
    }

    #[test]
    fn is_pdf_recognizes_extension_mime_and_magic_header() {
        assert!(is_pdf("docs/Report.PDF", None, b""));
        assert!(is_pdf("report.pdf", None, b""));
        assert!(is_pdf("renamed", Some("application/pdf"), b""));
        assert!(is_pdf(
            "renamed",
            Some("Application/PDF; charset=binary"),
            b""
        ));
        assert!(is_pdf("renamed", None, b"%PDF-1.7\n"));
        assert!(!is_pdf("report.pdf.txt", None, b"plain text"));
        assert!(!is_pdf("report.pdfx", None, b""));
        assert!(!is_pdf(
            "image.png",
            Some("image/png"),
            b"\x89PNG\r\n\x1a\n"
        ));
        assert!(!is_pdf("notes.txt", None, b"%PDF"));
    }

    #[test]
    fn render_pdf_page_rasterizes_a_minimal_document() {
        let rendered = render_pdf_page(Arc::new(minimal_pdf()), 0).expect("minimal PDF renders");
        assert_eq!(rendered.page_index, 0);
        assert_eq!(rendered.page_count, 1);
        assert!(rendered.width > 0);
        assert!(rendered.height > 0);
        assert!(rendered.png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        let clamped =
            render_pdf_page(Arc::new(minimal_pdf()), 99).expect("out-of-range page is clamped");
        assert_eq!(clamped.page_index, 0);
        assert_eq!(clamped.page_count, 1);
    }

    #[test]
    fn render_pdf_page_scaled_uses_the_requested_scale_and_clamps_the_max_dimension() {
        let default_page = render_pdf_page(Arc::new(minimal_pdf()), 0).expect("default renders");
        let scaled =
            render_pdf_page_scaled(Arc::new(minimal_pdf()), 0, 3.0).expect("scaled renders");
        assert!(scaled.width > default_page.width);
        assert!(scaled.height > default_page.height);
        assert!(scaled.width <= 2800);
        assert!(scaled.height <= 2800);

        let huge = render_pdf_page_scaled(Arc::new(minimal_pdf()), 0, 100.0)
            .expect("clamped render succeeds");
        assert!(huge.width <= 2800);
        assert!(huge.height <= 2800);
    }

    #[test]
    fn render_pdf_page_rejects_corrupt_bytes() {
        let error = render_pdf_page(Arc::new(b"not a pdf".to_vec()), 0)
            .expect_err("corrupt PDF bytes must not render");
        assert!(!error.is_empty());

        let error =
            render_pdf_page(Arc::new(Vec::new()), 0).expect_err("empty input must not render");
        assert!(!error.is_empty());
    }
}
